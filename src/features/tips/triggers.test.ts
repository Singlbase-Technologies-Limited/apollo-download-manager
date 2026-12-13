import { describe, expect, it } from 'vitest';
import type { DownloadRecord, TransferError } from '../../contract';
import { makeRecord } from '../../test/records';
import { tipsFor, type TriggerContext } from './triggers';

// #546 (PO decision 2026-12-08: "Build all 9"): what in the download list asks for which tip, most useful first.
const START = 1_800_000_000_000;
const ctx: TriggerContext = { startedAtMs: START, completedAtStart: new Set(), settled: false };
const GIB = 1024 ** 3;

const failure = (over: Partial<TransferError> = {}): TransferError => ({
  class: 'permanent',
  httpStatus: null,
  message: 'It failed.',
  retryable: false,
  hostKey: null,
  confirm: null,
  noNetwork: false,
  detail: null,
  loginRequired: false,
  signInPage: false,
  ...over,
});
const running = (id: string, over: Partial<DownloadRecord> = {}) => makeRecord({ id, status: 'downloading', secondsLeft: 60, speedLimitBps: null, createdAtMs: START - 1000, ...over });

describe('the tips the download list asks for (#546)', () => {
  it('asks for nothing while nothing happens', () => {
    expect(tipsFor([makeRecord({ status: 'paused', createdAtMs: START - 1000 })], ctx)).toEqual([]);
  });

  it('a dropped connection: restart by itself (#460)', () => {
    expect(tipsFor([makeRecord({ status: 'failed', error: failure({ noNetwork: true }) })], ctx)).toEqual(['restartOnNetwork']);
  });

  it('a link that stopped working (403, 404, 410, or GitHub’s 618, #574): continue from a fresh link, never for a torrent', () => {
    for (const httpStatus of [403, 404, 410, 618]) expect(tipsFor([makeRecord({ status: 'failed', error: failure({ httpStatus }) })], ctx)).toEqual(['freshLink']);
    expect(tipsFor([makeRecord({ status: 'failed', error: failure({ httpStatus: 500 }) })], ctx)).toEqual([]);
    expect(tipsFor([makeRecord({ kind: 'torrent', status: 'failed', error: failure({ httpStatus: 404 }) })], ctx)).toEqual([]);
  });

  it('a disk image or installer that finished in this session without a checksum: checking one', () => {
    const done = (fileName: string, over: Partial<DownloadRecord> = {}) => makeRecord({ id: fileName, fileName, status: 'completed', completedAtMs: START + 5000, verification: 'sizeVerified', ...over });
    for (const name of ['ubuntu.iso', 'disk.img', 'setup.exe', 'tool.msi', 'app.deb', 'App.AppImage']) expect(tipsFor([done(name)], ctx)).toEqual(['checksum']);
    expect(tipsFor([done('notes.pdf')], ctx)).toEqual([]);
    expect(tipsFor([done('ubuntu.iso', { completedAtMs: START - 5000 })], ctx)).toEqual([]);
    expect(tipsFor([done('ubuntu.iso')], { ...ctx, completedAtStart: new Set(['ubuntu.iso']) })).toEqual([]);
    expect(tipsFor([done('ubuntu.iso', { verification: 'verified' })], ctx)).toEqual([]);
  });

  it('a download over 1 GiB added in this session from one link: mirrors', () => {
    const big = (over: Partial<DownloadRecord> = {}) => makeRecord({ createdAtMs: START + 1000, progress: { ...makeRecord().progress, totalBytes: 2 * GIB }, ...over });
    expect(tipsFor([big()], ctx)).toEqual(['mirrors']);
    expect(tipsFor([big({ createdAtMs: START - 1000 })], ctx)).not.toContain('mirrors');
    expect(tipsFor([big({ progress: { ...makeRecord().progress, totalBytes: GIB / 2 } })], ctx)).toEqual([]);
    expect(tipsFor([big({ kind: 'magnet' })], ctx)).toEqual([]);
  });

  it('3 downloads at once: the When downloads finish button; 2: a speed limit for one', () => {
    expect(tipsFor([running('a'), running('b'), running('c')], ctx)).toEqual(['whenFinished', 'speedLimit']);
    expect(tipsFor([running('a'), running('b')], ctx)).toEqual(['speedLimit']);
    expect(tipsFor([running('a'), running('b', { speedLimitBps: 1024 })], ctx)).toEqual([]);
  });

  it('a download with more than 30 minutes left: keep the computer awake', () => {
    expect(tipsFor([running('a', { secondsLeft: 31 * 60 })], ctx)).toEqual(['keepAwake']);
    expect(tipsFor([running('a', { secondsLeft: 29 * 60 })], ctx)).toEqual([]);
  });

  it('downloads still queued from before the app opened: start with the computer', () => {
    expect(tipsFor([makeRecord({ status: 'queued', createdAtMs: START - 1000 })], ctx)).toEqual(['startAtLogin']);
    expect(tipsFor([makeRecord({ status: 'queued', createdAtMs: START + 1000 })], ctx)).toEqual([]);
  });

  it('the columns, only once the window has been open a while, so it never takes the session’s tip at start-up', () => {
    expect(tipsFor([], { ...ctx, settled: true, columnsHidden: true })).toEqual(['chooseColumns']);
    expect(tipsFor([], { ...ctx, settled: false, columnsHidden: true })).toEqual([]);
    expect(tipsFor([], { ...ctx, settled: true, columnsHidden: false })).toEqual([]);
  });
});
