/**
 * What in the download list asks for a tip (#460, #546): a pure function of the downloads and of when the app
 * opened, so each moment is tested on its own. Counted on this computer only, and never saved or sent.
 */
import type { DownloadRecord, TipId } from '../../contract';
import { canHaveMirrors, canUseNewLink } from '../../downloads/list';

export interface TriggerContext {
  /** When this window opened: what happened before belongs to an earlier session. */
  startedAtMs: number;
  /** The downloads already finished when the list first arrived. */
  completedAtStart: ReadonlySet<string>;
  /** The window has been open a few minutes, so a tip about the window itself doesn't take the session's tip at start-up. */
  settled: boolean;
  /** The window is wide, and the list hides some of its columns. */
  columnsHidden?: boolean;
}

/** A link that stopped working: forbidden, gone or not found, as an expired link answers; GitHub says 618 (#574). */
const DEAD_LINK = new Set([403, 404, 410, 618]);
/** Disk images and installers: the files a publisher usually gives a checksum for. */
const CHECKSUMMED = /\.(iso|img|exe|msi|deb|appimage)$/i;
const GIB = 1024 ** 3;
const LONG_SECONDS = 30 * 60;

/** The tips `downloads` asks for now, most useful first; the caller shows the first one that may show. */
export function tipsFor(downloads: readonly DownloadRecord[], c: TriggerContext): TipId[] {
  const wanted: TipId[] = [];
  const running = downloads.filter((d) => d.status === 'downloading');
  if (downloads.some((d) => d.status === 'failed' && d.error?.noNetwork === true)) wanted.push('restartOnNetwork');
  if (downloads.some((d) => d.status === 'failed' && canUseNewLink(d) && d.error?.httpStatus != null && DEAD_LINK.has(d.error.httpStatus))) wanted.push('freshLink');
  if (
    downloads.some(
      (d) =>
        d.status === 'completed' &&
        !c.completedAtStart.has(d.id) &&
        (d.completedAtMs ?? 0) >= c.startedAtMs &&
        d.verification !== 'verified' &&
        d.kind !== 'torrent' &&
        d.kind !== 'magnet' &&
        CHECKSUMMED.test(d.fileName ?? ''),
    )
  ) {
    wanted.push('checksum');
  }
  if (downloads.some((d) => d.createdAtMs >= c.startedAtMs && canHaveMirrors(d) && (d.progress.totalBytes ?? 0) > GIB)) wanted.push('mirrors');
  if (running.length >= 3) wanted.push('whenFinished');
  if (running.length >= 2 && running.every((d) => d.speedLimitBps === null)) wanted.push('speedLimit');
  if (running.some((d) => (d.secondsLeft ?? 0) > LONG_SECONDS)) wanted.push('keepAwake');
  if (downloads.some((d) => d.status === 'queued' && d.createdAtMs < c.startedAtMs)) wanted.push('startAtLogin');
  if (c.settled && c.columnsHidden === true) wanted.push('chooseColumns');
  return wanted;
}
