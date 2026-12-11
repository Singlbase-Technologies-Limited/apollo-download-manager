import type { DownloadRecord, DownloadStatus } from '../contract';
import { formatDuration, formatTransferredBytes, formatWhen, parseLocal } from '../lib/format';
import { fileNameFromUrl } from '../naming';
import { matchesView, type ListView } from './views';

// The download list's rules (V1's src/features/downloads/logic.ts): searching, sorting, the actions each status allows
// and how a status is named. Pure, so the table, its menus and the toolbar agree.

export type SortKey = 'name' | 'size' | 'progress' | 'speed' | 'eta' | 'status' | 'added' | 'completed' | 'category' | 'queue';
export interface SortState {
  key: SortKey;
  dir: 'asc' | 'desc';
}

/**
 * The file's name; until the server names it, the link's last path segment, as the add dialog shows it, or the
 * link's host when it has none. Never the whole link, which could be long and hold a token (#275).
 */
export function displayName(d: DownloadRecord): string {
  if (d.fileName !== null) return d.fileName;
  const fromLink = fileNameFromUrl(d.sourceUrl);
  if (fromLink !== null) return fromLink;
  try {
    const host = new URL(d.sourceUrl).hostname;
    if (host !== '') return host;
  } catch {
    // Not a link with a host, such as a magnet link.
  }
  return 'Unnamed download';
}

/** The share of the file the accepted bytes prove; `null` while the size is unknown. */
export function percentOf(d: DownloadRecord): number | null {
  if (d.status === 'completed' || d.status === 'seeding') return 100;
  const total = d.progress.totalBytes;
  return total ? (d.progress.completedBytes / total) * 100 : null;
}

/** Seconds left while it downloads, as the core works it out (#330); `null` for no figure. */
export function etaSeconds(d: DownloadRecord): number | null {
  return d.status === 'downloading' ? d.secondsLeft : null;
}

/** The average speed while it ran, but none while no byte has arrived: beside "0 B" it would read as a fault (#245). */
export function averageSpeedOf(d: DownloadRecord): number | null {
  if (d.progress.completedBytes === 0 && d.status !== 'completed' && d.status !== 'seeding') return null;
  return d.averageSpeedBps;
}

/** Whole seconds until the next try, rounded down: the window's clock ticks in whole seconds (`useNow`), so `now` can be up
 * to a second behind and rounding would show 31s with 30.5s left. */
function secondsToRetry(retryAtMs: number, now: number): number {
  return Math.floor((retryAtMs - now) / 1000);
}

/** When a retrying download tries again: a time to come, or now once it has passed (#245); `null` when it isn't waiting. */
export function nextTry(d: DownloadRecord, now: number): string | null {
  if (d.status !== 'retrying' || d.retryAtMs === null) return null;
  const left = secondsToRetry(d.retryAtMs, now);
  return left > 0 ? `in ${formatDuration(left)}` : 'now';
}

export function matchesSearch(d: DownloadRecord, query: string): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  return [displayName(d), d.sourceUrl, d.directory].some((s) => s.toLowerCase().includes(q));
}

const STATUS_ORDER: Record<DownloadStatus, number> = {
  downloading: 0,
  fetchingMetadata: 1,
  connecting: 2,
  stalled: 3,
  verifying: 4,
  retrying: 5,
  waitingForNetwork: 6,
  choosingFiles: 7,
  queued: 8,
  paused: 9,
  failed: 10,
  removed: 11,
  seeding: 12,
  completed: 13,
  unknown: 14,
};

const TERMINAL: readonly DownloadStatus[] = ['completed', 'failed', 'removed'];

function sortValue(d: DownloadRecord, key: SortKey, queue: ReadonlyMap<string, number>, categoryName: (id: string | null) => string): string | number {
  switch (key) {
    case 'name':
      return displayName(d).toLowerCase();
    case 'size':
      return d.progress.totalBytes ?? -1;
    case 'progress':
      return percentOf(d) ?? -1;
    case 'speed':
      return d.progress.downloadSpeedBps;
    case 'eta':
      return etaSeconds(d) ?? Number.MAX_SAFE_INTEGER;
    case 'status':
      return STATUS_ORDER[d.status];
    case 'added':
      return d.createdAtMs;
    case 'completed':
      return d.completedAtMs ?? -1;
    case 'category':
      return categoryName(d.categoryId).toLowerCase();
    case 'queue':
      return queue.get(d.id) ?? Number.MAX_SAFE_INTEGER;
  }
}

/** Sorted by `sort`, then by when they were added. The snapshot lists unfinished downloads in queue order, so that is the queue's order. */
export function sortDownloads(list: readonly DownloadRecord[], sort: SortState, categoryName: (id: string | null) => string = () => ''): DownloadRecord[] {
  const queue = new Map(list.filter((d) => !TERMINAL.includes(d.status)).map((d, i) => [d.id, i]));
  const dir = sort.dir === 'asc' ? 1 : -1;
  return [...list].sort((a, b) => {
    const va = sortValue(a, sort.key, queue, categoryName);
    const vb = sortValue(b, sort.key, queue, categoryName);
    if (va < vb) return -dir;
    if (va > vb) return dir;
    return a.createdAtMs - b.createdAtMs;
  });
}

export function visibleDownloads(
  all: readonly DownloadRecord[],
  opts: { view: ListView; search: string; category: string | null; sort: SortState },
  categoryName?: (id: string | null) => string,
): DownloadRecord[] {
  const filtered = all.filter((d) => matchesView(d, opts.view) && matchesSearch(d, opts.search) && (opts.category === null || d.categoryId === opts.category));
  return sortDownloads(filtered, opts.sort, categoryName);
}

/** What the user may do to a download in its status. Opening its file is `canOpenFile`; a torrent in Choose files chooses them (#63). */
export interface ActionAvailability {
  pause: boolean;
  resume: boolean;
  cancel: boolean;
  retry: boolean;
  move: boolean;
  remove: boolean;
  deleteFiles: boolean;
  stopSeeding: boolean;
}

/** The statuses in which an engine is working on a download now. */
export const RUNNING: readonly DownloadStatus[] = ['connecting', 'downloading', 'verifying', 'fetchingMetadata', 'stalled'];
/** A download that won't move again on its own: nothing to limit, connect or ask the swarm about. */
export const FINISHED: readonly DownloadStatus[] = ['completed', 'failed', 'removed', 'unknown'];

export function actionsFor(d: DownloadRecord): ActionAvailability {
  const s = d.status;
  const running = RUNNING.includes(s);
  return {
    pause: running || s === 'queued' || s === 'retrying' || s === 'seeding' || s === 'waitingForNetwork',
    resume: s === 'paused',
    cancel: running || s === 'queued' || s === 'paused' || s === 'retrying' || s === 'choosingFiles' || s === 'waitingForNetwork',
    // Waiting for the network (#318): Retry starts it again now, without waiting.
    retry: s === 'failed' || s === 'removed' || s === 'waitingForNetwork',
    move: s === 'queued' || s === 'paused' || s === 'waitingForNetwork',
    remove: true,
    deleteFiles: s !== 'unknown',
    // Leaving the seeding queue is stopping seeding too (#63).
    stopSeeding: s === 'seeding' || d.torrent?.seedQueued === true,
  };
}

/** Only a finished download has a file to open (#61); its folder can always be shown. */
export const canOpenFile = (d: DownloadRecord) => d.status === 'completed' || d.status === 'seeding';

/** A failed or paused direct download may be given a new link for the same file (#466); a torrent never. */
export const canUseNewLink = (d: DownloadRecord) => d.kind !== 'torrent' && d.kind !== 'magnet' && (d.status === 'failed' || d.status === 'paused');
/** A direct download's mirrors can be looked at until it completes (#324); they change while it isn't running. */
export const canHaveMirrors = (d: DownloadRecord) => d.kind !== 'torrent' && d.kind !== 'magnet' && d.status !== 'completed' && d.status !== 'removed';
/** A completed one's mirrors can still be looked at, without changing them (#564). */
export const canSeeMirrors = (d: DownloadRecord) => canHaveMirrors(d) || (d.kind !== 'torrent' && d.kind !== 'magnet' && d.status === 'completed');

const NONE: ActionAvailability = { pause: false, resume: false, cancel: false, retry: false, move: false, remove: false, deleteFiles: false, stopSeeding: false };

/** An action is offered when any selected download allows it; moving takes exactly one. */
export function actionsForSelection(list: readonly DownloadRecord[]): ActionAvailability {
  return list.reduce<ActionAvailability>((acc, d) => {
    const a = actionsFor(d);
    return {
      pause: acc.pause || a.pause,
      resume: acc.resume || a.resume,
      cancel: acc.cancel || a.cancel,
      retry: acc.retry || a.retry,
      move: list.length === 1 && a.move,
      remove: acc.remove || a.remove,
      deleteFiles: acc.deleteFiles || a.deleteFiles,
      stopSeeding: acc.stopSeeding || a.stopSeeding,
    };
  }, NONE);
}

export const STATUS_LABEL: Record<DownloadStatus, string> = {
  queued: 'Queued',
  connecting: 'Connecting',
  downloading: 'Downloading',
  paused: 'Paused',
  verifying: 'Verifying',
  retrying: 'Waiting to retry',
  fetchingMetadata: 'Getting metadata',
  choosingFiles: 'Choose files',
  stalled: 'Waiting for peers',
  seeding: 'Seeding',
  completed: 'Completed',
  failed: 'Failed',
  removed: 'Cancelled',
  unknown: 'Unavailable',
  waitingForNetwork: 'Waiting for network',
};

/** The status as the list says it, at `now` (ms since the Unix epoch): Retrying counts down to the engine's next attempt. */
export function statusLabel(d: DownloadRecord, now: number, opts: { needsLogin?: boolean } = {}): string {
  if (opts.needsLogin) return 'Needs its login';
  if (d.status === 'retrying' && d.retryAtMs !== null) {
    const left = secondsToRetry(d.retryAtMs, now);
    return left > 0 ? `Retrying in ${formatDuration(left)}` : 'Retrying now';
  }
  // Waiting for its own start time or for the schedule's window (#350); a time that has passed promises nothing (#598).
  if (d.status === 'queued' && d.waitsUntil && !startTimePassed(d, now)) {
    if (d.waitsUntil.reason === 'scheduleNeverOpens') return 'Schedule never opens';
    const when = formatWhen(d.waitsUntil.at, new Date(now));
    if (d.waitsUntil.reason === 'schedule') return `Scheduled: ${when}`;
    // Set before the computer's clock moved to another time zone (#606, PO decision: the row says so).
    return d.waitsUntil.clockMoved ? `Starts ${when} (clock moved)` : `Starts ${when}`;
  }
  // Completed, and waiting for a free seeding slot (#63).
  if (d.status === 'completed' && d.torrent?.seedQueued) return 'Waiting to seed';
  // Only torrents have peers; a direct download that stalls is waiting on its server.
  if (d.status === 'stalled' && d.kind !== 'torrent' && d.kind !== 'magnet') return 'No data received';
  return STATUS_LABEL[d.status];
}

/** Whether a queued download's own start time has passed, so it now waits only for a free place (#598). */
function startTimePassed(d: DownloadRecord, now: number): boolean {
  if (d.waitsUntil?.reason !== 'chosenTime') return false;
  const at = parseLocal(d.waitsUntil.at);
  return at !== null && at.getTime() <= now;
}

const DETAILS = 'Double-click for details.';

/**
 * What hovering a download's status says (#424): what the status means, and what to do or what a double-click does
 * (DownloadTable: a finished download opens, a torrent choosing files chooses them, any other shows its details).
 * `maxConcurrent` is Settings' number of simultaneous downloads, when known.
 */
export function statusHelp(d: DownloadRecord, opts: { needsLogin?: boolean; maxConcurrent?: number; now?: number }): string {
  if (opts.needsLogin) return `The server asks for a login. Sign in from its details. ${DETAILS}`;
  const isTorrent = d.kind === 'torrent' || d.kind === 'magnet';
  switch (d.status) {
    case 'queued':
    {
      const passed = opts.now !== undefined && startTimePassed(d, opts.now);
      if (d.waitsUntil?.reason === 'chosenTime' && !passed) {
        const moved = d.waitsUntil.clockMoved;
        return moved
          ? `Waits for the start time you chose, by the computer's clock now. The clock moved from ${moved.from} to ${moved.to} since you chose it; change the time if you meant the old clock. ${DETAILS}`
          : `Waits for the start time you chose. ${DETAILS}`;
      }
      // #593 (PO decision): a schedule that never opens is said, never a silent "waits for its turn".
      if (d.waitsUntil?.reason === 'scheduleNeverOpens') return `Waits for the schedule, which never opens. Change it in Settings, Queue and performance. ${DETAILS}`;
      if (d.waitsUntil?.reason === 'schedule') return `Waits for the schedule to allow downloads (Settings, Queue and performance). ${DETAILS}`;
      const since = passed ? 'The start time you chose has passed. ' : '';
      return opts.maxConcurrent
        ? `${since}Waits for its turn: ${String(opts.maxConcurrent)} downloads run at once (Settings, Queue and performance). ${DETAILS}`
        : `${since}Waits for its turn to start. ${DETAILS}`;
    }
    case 'connecting':
      return `Connecting to the server. ${DETAILS}`;
    case 'downloading':
      return `Downloading. ${DETAILS}`;
    case 'paused':
      return d.progress.completedBytes > 0
        ? `Paused. Resume carries on from ${formatTransferredBytes(d.progress.completedBytes)} if the server allows it; otherwise it starts again. ${DETAILS}`
        : `Paused. Resume starts it. ${DETAILS}`;
    case 'verifying':
      return `Checking the downloaded data. ${DETAILS}`;
    case 'retrying':
      return `${d.error?.message ? `${d.error.message} ` : ''}It tries again by itself. ${DETAILS}`;
    case 'stalled':
      return isTorrent ? `No peers and no data for 5 minutes, so it let the next download have its place. It keeps looking, and once it finds peers it carries on, or waits its turn for a free place. ${DETAILS}` : `The server has sent no data for a while; it reconnects by itself. ${DETAILS}`;
    case 'completed':
      if (d.torrent?.seedQueued) return `Finished, and waiting for a free seeding slot. ${(d.fileCount ?? 0) > 1 ? 'Double-click to open its folder.' : 'Double-click to open the file.'}`;
      return (d.fileCount ?? 0) > 1 ? 'Finished. Double-click to open its folder.' : 'Finished. Double-click to open the file.';
    case 'seeding':
      return `Finished, and sharing it with other peers. ${(d.fileCount ?? 0) > 1 ? 'Double-click to open its folder.' : 'Double-click to open the file.'}`;
    case 'failed':
      return `${d.error?.message ? `${d.error.message} ` : 'It stopped with an error. '}Retry to try again. ${DETAILS}`;
    case 'removed':
      return `Cancelled. ${DETAILS}`;
    case 'fetchingMetadata':
      return `Getting the torrent's list of files from peers. ${DETAILS}`;
    case 'choosingFiles':
      return 'Waits for you to choose its files. Double-click to choose them.';
    case 'unknown':
      return `Its state isn't available right now. ${DETAILS}`;
    case 'waitingForNetwork':
      return `Waiting for this computer's network; it starts again by itself. ${DETAILS}`;
  }
}

export type StatusTone = 'active' | 'neutral' | 'success' | 'danger' | 'warning' | 'muted';

export const STATUS_TONE: Record<DownloadStatus, StatusTone> = {
  queued: 'neutral',
  connecting: 'active',
  downloading: 'active',
  paused: 'warning',
  verifying: 'active',
  retrying: 'warning',
  fetchingMetadata: 'active',
  choosingFiles: 'warning',
  stalled: 'warning',
  seeding: 'success',
  completed: 'success',
  failed: 'danger',
  removed: 'muted',
  unknown: 'muted',
  waitingForNetwork: 'warning',
};
