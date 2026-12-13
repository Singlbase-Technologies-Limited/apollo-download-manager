import { describe, expect, it } from 'vitest';
import { DownloadStatusSchema } from '../contract';
import { makeRecord } from '../test/records';
import { STATUS_LABEL, STATUS_TONE, actionsFor, actionsForSelection, averageSpeedOf, displayName, etaSeconds, matchesSearch, nextTry, percentOf, sortDownloads, statusHelp, statusLabel, visibleDownloads } from './list';
import { countByView, matchesView } from './views';

const progress = makeRecord().progress;

// V1's tests/unit/logic.test.ts, on V2's records. Opening files and the connection summary are the details panel's
// (#61), and choosing a torrent's files is `Torrents.test.tsx`'s (#63).
describe('download list logic', () => {
  const a = makeRecord({ id: 'a', fileName: 'Alpha.zip', status: 'downloading', createdAtMs: 1, progress: { ...progress, totalBytes: 10, downloadSpeedBps: 5 } });
  const b = makeRecord({ id: 'b', fileName: 'beta.iso', status: 'paused', categoryId: 'video', createdAtMs: 2, progress: { ...progress, totalBytes: 30, downloadSpeedBps: 0 } });
  const c = makeRecord({ id: 'c', fileName: 'gamma.mp4', status: 'completed', createdAtMs: 3, progress: { ...progress, totalBytes: null } });
  const d = makeRecord({ id: 'd', fileName: 'delta.bin', status: 'failed', sourceUrl: 'https://mirror.test/delta.bin', createdAtMs: 4 });
  const all = [a, b, c, d];

  it('counts downloads per view', () => {
    expect(countByView(all)).toEqual({ all: 4, downloading: 1, queued: 1, completed: 1, seeding: 0, failed: 1 });
  });

  it('filters by view, search and category', () => {
    const sort = { key: 'added', dir: 'asc' } as const;
    expect(visibleDownloads(all, { view: 'queued', search: '', category: null, sort }).map((x) => x.id)).toEqual(['b']);
    expect(visibleDownloads(all, { view: 'all', search: 'MIRROR', category: null, sort }).map((x) => x.id)).toEqual(['d']);
    expect(visibleDownloads(all, { view: 'all', search: '', category: 'video', sort }).map((x) => x.id)).toEqual(['b']);
    expect(matchesSearch(a, '   ')).toBe(true);
  });

  it('sorts by name, size and added date in both directions', () => {
    expect(sortDownloads(all, { key: 'name', dir: 'asc' }).map((x) => x.id)).toEqual(['a', 'b', 'd', 'c']);
    expect(sortDownloads(all, { key: 'size', dir: 'desc' }).map((x) => x.id)).toEqual(['d', 'b', 'a', 'c']);
    expect(sortDownloads(all, { key: 'added', dir: 'desc' }).map((x) => x.id)).toEqual(['d', 'c', 'b', 'a']);
  });

  it('sorts by queue position: the snapshot’s order, finished ones last', () => {
    const queue = [b, a, c, d];
    expect(sortDownloads(queue, { key: 'queue', dir: 'asc' }).map((x) => x.id)).toEqual(['b', 'a', 'c', 'd']);
  });

  it('offers only actions valid for each status', () => {
    expect(actionsFor(a)).toMatchObject({ pause: true, resume: false, retry: false });
    expect(actionsFor(b)).toMatchObject({ pause: false, resume: true, move: true });
    expect(actionsFor(c)).toMatchObject({ pause: false, cancel: false });
    expect(actionsFor(d)).toMatchObject({ retry: true, resume: false, cancel: false });
  });

  it('combines actions for multi-selection and restricts single-item actions', () => {
    const sel = actionsForSelection([a, d]);
    expect(sel.pause).toBe(true);
    expect(sel.retry).toBe(true);
    expect(sel.move).toBe(false);
    expect(actionsForSelection([b]).move).toBe(true);
    expect(actionsForSelection([]).remove).toBe(false);
  });

  it('offers nothing but removal for a download this build can’t act on', () => {
    expect(actionsFor(makeRecord({ status: 'unknown' }))).toEqual({
      pause: false, resume: false, cancel: false, retry: false, move: false, remove: true, deleteFiles: false, stopSeeding: false,
    });
  });

  describe('torrents', () => {
    const fetching = makeRecord({ id: 'm', kind: 'magnet', status: 'fetchingMetadata' });
    const stalled = makeRecord({ id: 's', kind: 'torrent', status: 'stalled' });
    const choosing = makeRecord({ id: 'f', kind: 'magnet', status: 'choosingFiles' });
    const seeding = makeRecord({ id: 'z', kind: 'torrent', status: 'seeding' });

    it('places torrent states in the right views', () => {
      expect(countByView([fetching, stalled, choosing, seeding])).toEqual({ all: 4, downloading: 2, queued: 1, completed: 1, seeding: 1, failed: 0 });
    });

    it('offers torrent actions for each state', () => {
      expect(actionsFor(fetching)).toMatchObject({ pause: true, cancel: true, stopSeeding: false });
      expect(actionsFor(stalled)).toMatchObject({ pause: true, cancel: true, retry: false });
      expect(actionsFor(choosing)).toMatchObject({ cancel: true, pause: false, resume: false });
      expect(actionsFor(seeding)).toMatchObject({ stopSeeding: true, pause: true, cancel: false, retry: false });
      expect(actionsForSelection([choosing, seeding]).stopSeeding).toBe(true);
    });

    it('labels every torrent state', () => {
      expect(STATUS_LABEL.fetchingMetadata).toBe('Getting metadata');
      expect(STATUS_LABEL.choosingFiles).toBe('Choose files');
      expect(STATUS_LABEL.stalled).toBe('Waiting for peers');
      expect(STATUS_LABEL.seeding).toBe('Seeding');
    });
  });

  it('says when a waiting download starts, by its own time or the schedule (#350)', () => {
    const now = new Date(2026, 9, 19, 15, 0).getTime();
    const own = makeRecord({ status: 'queued', waitsUntil: { reason: 'chosenTime', at: '2026-10-19T18:30', clockMoved: null } });
    const scheduled = makeRecord({ status: 'queued', waitsUntil: { reason: 'schedule', at: '2026-10-20T02:00', clockMoved: null } });
    expect(statusLabel(own, now)).toBe('Starts today 18:30');
    expect(statusLabel(scheduled, now)).toBe('Scheduled: tomorrow 02:00');
    expect(statusLabel(makeRecord({ status: 'queued', waitsUntil: null }), now)).toBe('Queued');
  });

  it('no longer promises a start time that has passed while it waits for a free place (#598)', () => {
    const now = new Date(2026, 11, 9, 23, 26).getTime();
    const passed = makeRecord({ status: 'queued', waitsUntil: { reason: 'chosenTime', at: '2026-12-09T23:24', clockMoved: null } });
    expect(statusLabel(passed, now)).toBe('Queued');
    const help = statusHelp(passed, { maxConcurrent: 2, now });
    expect(help).toContain('start time you chose has passed');
    expect(help).toContain('2 downloads');
  });

  it('says a start time was set before the clock moved to another time zone (#606)', () => {
    const now = new Date(2026, 9, 19, 15, 0).getTime();
    const moved = makeRecord({
      status: 'queued',
      waitsUntil: { reason: 'chosenTime', at: '2026-10-19T18:30', clockMoved: { from: 'UTC+01:00', to: 'UTC+09:00' } },
    });
    expect(statusLabel(moved, now)).toBe('Starts today 18:30 (clock moved)');
    const help = statusHelp(moved, { maxConcurrent: 2, now });
    expect(help).toContain('UTC+01:00 to UTC+09:00');
    expect(help).toContain("by the computer's clock now");
  });

  it('says a download waits for a schedule that never opens, and where to change it (#593)', () => {
    const never = makeRecord({ status: 'queued', waitsUntil: { reason: 'scheduleNeverOpens', at: null, clockMoved: null } });
    expect(statusLabel(never, 0)).toBe('Schedule never opens');
    expect(statusHelp(never, { maxConcurrent: 2 })).toBe('Waits for the schedule, which never opens. Change it in Settings, Queue and performance. Double-click for details.');
  });

  describe('waiting for the network (#318)', () => {
    const waiting = makeRecord({ status: 'waitingForNetwork' });

    it('says so, and is listed with the waiting downloads', () => {
      expect(statusLabel(waiting, 0)).toBe('Waiting for network');
      expect(STATUS_TONE.waitingForNetwork).toBe('warning');
      expect(countByView([waiting])).toMatchObject({ queued: 1, failed: 0, downloading: 0 });
    });

    it('can still be retried, cancelled, paused or moved by hand', () => {
      expect(actionsFor(waiting)).toEqual({
        pause: true, resume: false, cancel: true, retry: true, move: true, remove: true, deleteFiles: true, stopSeeding: false,
      });
    });
  });

  it('says "waiting for peers" only for torrents', () => {
    const now = 0;
    expect(statusLabel(makeRecord({ kind: 'torrent', status: 'stalled' }), now)).toBe('Waiting for peers');
    expect(statusLabel(makeRecord({ kind: 'magnet', status: 'stalled' }), now)).toBe('Waiting for peers');
    expect(statusLabel(makeRecord({ kind: 'http', status: 'stalled' }), now)).toBe('No data received');
  });
});

describe('what the list shows (#59)', () => {
  const now = Date.parse('2026-10-29T12:00:00Z');

  it('counts down to the engine’s next attempt, and never invents one', () => {
    const retrying = (retryAtMs: number | null) => makeRecord({ status: 'retrying', retryAtMs });
    expect(statusLabel(retrying(now + 28_000), now)).toBe('Retrying in 28s');
    // The window's `now` is whole seconds, so up to a second over is still the whole second (#59's flaky row test).
    expect(statusLabel(retrying(now + 30_999), now)).toBe('Retrying in 30s');
    expect(statusLabel(retrying(now + 90_000), now)).toBe('Retrying in 1m 30s');
    expect(statusLabel(retrying(now - 500), now)).toBe('Retrying now');
    expect(statusLabel(retrying(null), now)).toBe('Waiting to retry');
  });

  it('names a verifying download and one waiting for its login', () => {
    expect(statusLabel(makeRecord({ status: 'verifying' }), now)).toBe('Verifying');
    expect(statusLabel(makeRecord({ status: 'paused' }), now, { needsLogin: true })).toBe('Needs its login');
  });

  it('shows the progress the bytes prove, and none for an unknown size', () => {
    expect(percentOf(makeRecord({ progress: { ...progress, completedBytes: 1, totalBytes: 4 } }))).toBe(25);
    expect(percentOf(makeRecord({ progress: { ...progress, completedBytes: 5, totalBytes: null } }))).toBeNull();
    expect(percentOf(makeRecord({ status: 'completed', progress: { ...progress, totalBytes: null } }))).toBe(100);
  });

  // #330 (PO decision): the core works time left out; the window shows it, and only while the download downloads.
  it('shows the time left the core works out, only while it downloads', () => {
    const at = (status: 'downloading' | 'stalled', secondsLeft: number | null) => makeRecord({ status, secondsLeft });
    expect(etaSeconds(at('downloading', 20))).toBe(20);
    expect(etaSeconds(at('downloading', null))).toBeNull();
    expect(etaSeconds(at('stalled', 20))).toBeNull();
  });

  // #245: the field test saw "Next try: 11s ago" while the status read Retrying now.
  it('gives the next try as a time to come, and now once it has passed', () => {
    const now = 1_000_000;
    const retrying = (retryAtMs: number | null) => makeRecord({ status: 'retrying', retryAtMs });
    expect(nextTry(retrying(now + 30_500), now)).toBe('in 30s');
    expect(nextTry(retrying(now + 500), now)).toBe('now');
    expect(nextTry(retrying(now - 11_000), now)).toBe('now');
    expect(nextTry(retrying(null), now)).toBeNull();
    expect(nextTry(makeRecord({ status: 'downloading', retryAtMs: now + 5_000 }), now)).toBeNull();
  });

  // #245: "Average speed: 209.5 KiB/s" beside "0 B of unknown size" while a download started over.
  it('gives no average speed while no byte has arrived', () => {
    const at = (completedBytes: number, status: 'retrying' | 'completed' = 'retrying') =>
      makeRecord({ status, averageSpeedBps: 214_528, progress: { ...progress, completedBytes } });
    expect(averageSpeedOf(at(0))).toBeNull();
    expect(averageSpeedOf(at(1))).toBe(214_528);
    expect(averageSpeedOf(at(0, 'completed'))).toBe(214_528);
  });

  // #275: until the server names it, the link's last path segment, as the add dialog does; never
  // the whole link, which was shown in the list before.
  it('names a download by its file, or by its link’s last segment until the server names it', () => {
    const unnamed = (sourceUrl: string) => displayName(makeRecord({ fileName: null, sourceUrl }));
    expect(displayName(makeRecord({ fileName: 'a.zip' }))).toBe('a.zip');
    expect(unnamed('https://host.example/path/file.iso')).toBe('file.iso');
    expect(unnamed('https://example.com/get%20it.iso?id=3')).toBe('get it.iso');
    expect(unnamed('https://example.com/get?id=3')).toBe('get');
  });

  it('names a download whose link has no last segment by its host, never the whole link', () => {
    const unnamed = (sourceUrl: string) => displayName(makeRecord({ fileName: null, sourceUrl }));
    expect(unnamed('https://example.com/')).toBe('example.com');
    expect(unnamed('https://example.com/?token=secret')).toBe('example.com');
    expect(unnamed('magnet:?xt=urn:btih:aaaa')).toBe('Unnamed download');
  });

  it('shows a finished torrent waiting for a seeding slot as waiting to seed (#63)', () => {
    const activity = { peers: 0, seeds: 0, uploadedBytes: 0, seedingSecs: 0 };
    const queued = makeRecord({ kind: 'torrent', status: 'completed', torrent: { ...activity, seedQueued: true } });
    const done = makeRecord({ kind: 'torrent', status: 'completed', torrent: { ...activity, seedQueued: false } });
    expect(statusLabel(queued, 0)).toBe('Waiting to seed');
    expect(statusLabel(done, 0)).toBe('Completed');
    expect(matchesView(queued, 'seeding')).toBe(true);
    expect(matchesView(done, 'seeding')).toBe(false);
    // Leaving the queue uses the same action as stopping seeding.
    expect(actionsFor(queued).stopSeeding).toBe(true);
    expect(actionsFor(done).stopSeeding).toBe(false);
  });
});

// What hovering a status says (#424): what it means, and what to do or what a double-click does.
describe('statusHelp', () => {
  const failure = { class: 'permanent' as const, httpStatus: 404, message: 'The file was not found on the server (HTTP 404).', retryable: false, hostKey: null, confirm: null, noNetwork: false, detail: null, loginRequired: false, signInPage: false };

  it('explains every status, so a new one can’t be added without its help', () => {
    for (const status of DownloadStatusSchema.options) {
      const help = statusHelp(makeRecord({ status }), {});
      expect(help.length, status).toBeGreaterThan(10);
      expect(help, status).toMatch(/\.$/);
    }
  });

  it('gives a failure’s plain message, and what to do next', () => {
    const help = statusHelp(makeRecord({ status: 'failed', error: failure }), {});
    expect(help).toContain('The file was not found on the server (HTTP 404).');
    expect(help).toContain('Retry');
  });

  it('says a torrent waiting for peers let the next download have its place (#595)', () => {
    const help = statusHelp(makeRecord({ kind: 'torrent', status: 'stalled' }), {});
    expect(help).toContain('5 minutes');
    expect(help).toContain('let the next download have its place');
  });

  it('says how many downloads run at once for one that waits its turn', () => {
    expect(statusHelp(makeRecord({ status: 'queued' }), { maxConcurrent: 2 })).toContain('2 downloads');
    expect(statusHelp(makeRecord({ status: 'queued', waitsUntil: { at: '2026-11-10T08:00:00', reason: 'chosenTime', clockMoved: null } }), { maxConcurrent: 2 })).toContain('start time');
  });

  it('says what a double-click does where it does more than show the details', () => {
    expect(statusHelp(makeRecord({ status: 'completed' }), {})).toContain('Double-click to open the file');
    expect(statusHelp(makeRecord({ status: 'completed', kind: 'torrent', fileCount: 3 }), {})).toContain('Double-click to open its folder');
    expect(statusHelp(makeRecord({ status: 'choosingFiles', kind: 'torrent' }), {})).toContain('Double-click to choose');
    expect(statusHelp(makeRecord({ status: 'paused' }), {})).toContain('Double-click');
  });

  it('says where a paused download carries on from', () => {
    const paused = makeRecord({ status: 'paused', progress: { ...progress, completedBytes: 448 * 1024 * 1024, totalBytes: 1024 ** 3 } });
    expect(statusHelp(paused, {})).toContain('448');
  });

  it('doesn’t promise to carry on where the server may make it start again (#598)', () => {
    const paused = makeRecord({ status: 'paused', progress: { ...progress, completedBytes: 448 * 1024 * 1024, totalBytes: 1024 ** 3 } });
    expect(statusHelp(paused, {})).toContain('if the server allows it; otherwise it starts again');
  });

  it('puts the login first when the server asks for one', () => {
    expect(statusHelp(makeRecord({ status: 'failed', error: failure }), { needsLogin: true })).toMatch(/^The server asks for a login/);
  });
});
