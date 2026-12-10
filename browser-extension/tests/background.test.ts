import { beforeEach, describe, expect, it } from 'vitest';
import { createBackground, isContentMessage, isPageMessage, type ExtApi, type PendingPrompt } from '../src/background-core';
import { DEFAULT_SETTINGS } from '../src/shared/settings';

type Reply = (msg: Record<string, unknown>) => unknown;

function fakeApi(reply: Reply, settings: unknown = DEFAULT_SETTINGS) {
  const log: string[] = [];
  const sent: Record<string, unknown>[] = [];
  const session = new Map<string, PendingPrompt>();
  const stored: { recent: unknown } = { recent: undefined };
  let nextWindow = 100;
  const api: ExtApi = {
    selfId: 'self',
    pausesWhileDeciding: true,
    sendNativeMessage: (_app, msg) => {
      sent.push(msg as Record<string, unknown>);
      return Promise.resolve(reply(msg as Record<string, unknown>));
    },
    getSettings: () => Promise.resolve(settings),
    pauseDownload: (id) => (log.push(`pause:${String(id)}`), Promise.resolve()),
    resumeDownload: (id) => (log.push(`resume:${String(id)}`), Promise.resolve()),
    cancelDownload: (id) => (log.push(`cancel:${String(id)}`), Promise.resolve()),
    eraseDownload: (id) => (log.push(`erase:${String(id)}`), Promise.resolve()),
    startBrowserDownload: (url) => (log.push(`browser:${url}`), Promise.resolve()),
    openPromptWindow: () => Promise.resolve(nextWindow++),
    closeWindow: (id) => (log.push(`close:${String(id)}`), Promise.resolve()),
    setBadge: (text) => (log.push(`badge:${text}`), Promise.resolve()),
    sessionGet: (k) => Promise.resolve(session.get(k)),
    sessionSet: (k, v) => (session.set(k, v), Promise.resolve()),
    sessionRemove: (k) => (session.delete(k), Promise.resolve()),
    sessionAll: () => Promise.resolve(Object.fromEntries(session)),
    getRecent: () => Promise.resolve(stored.recent),
    setRecent: (v) => ((stored.recent = v), Promise.resolve()),
    now: () => 1234,
  };
  return { api, log, sent, session, stored };
}

const ok: Reply = (m) => ({ v: 1, id: m.id, ok: true, result: { action: 'prompted' } });
const notRunning: Reply = (m) => ({ v: 1, id: m.id, ok: false, error: { code: 'DESKTOP_NOT_RUNNING', message: 'Apollo Download Manager is not running.' } });
const item = (over: Record<string, unknown> = {}) => ({ id: 7, url: 'https://cdn.test/big.iso', referrer: 'https://site.test/', filename: '', mime: 'application/octet-stream', fileSize: 1 << 30, incognito: false, state: 'in_progress', ...over });

describe('background interception', () => {
  let f: ReturnType<typeof fakeApi>;
  beforeEach(() => {
    f = fakeApi(ok);
  });

  it('hands matching downloads to Apollo Download Manager and removes the browser copy', async () => {
    const bg = createBackground(f.api);
    expect(await bg.onDownloadCreated(item())).toBe('handed-off');
    expect(f.log).toEqual(['pause:7', 'badge:', 'cancel:7', 'erase:7']);
    expect(f.sent[0]).toMatchObject({ v: 1, type: 'download.add', payload: { url: 'https://cdn.test/big.iso', referrer: 'https://site.test/', source: 'intercept', fileSize: 1 << 30 } });
  });

  // #586 (PO decision): the link the user clicked, not the signed address it redirected to, which expires.
  it('sends the link the user clicked, not the address it redirected to', async () => {
    const bg = createBackground(f.api);
    const redirected = item({ url: 'https://www.7-zip.org/a/7z2409-x64.exe', finalUrl: 'https://release-assets.githubusercontent.com/asset/1?sig=x', fileSize: 1_600_000 });
    expect(await bg.onDownloadCreated(redirected)).toBe('handed-off');
    expect(f.sent[0]).toMatchObject({ payload: { url: 'https://www.7-zip.org/a/7z2409-x64.exe' } });
  });

  it('lets the browser continue when the desktop app is unavailable', async () => {
    f = fakeApi(notRunning);
    const bg = createBackground(f.api);
    expect(await bg.onDownloadCreated(item())).toBe('fallback');
    expect(f.log).toEqual(['pause:7', 'badge:!', 'resume:7']);
  });

  it('falls back when the native host throws', async () => {
    f.api.sendNativeMessage = () => Promise.reject(new Error('Specified native messaging host not found.'));
    const bg = createBackground(f.api);
    expect(await bg.onDownloadCreated(item())).toBe('fallback');
    expect(f.log).toContain('resume:7');
  });

  it('ignores downloads that do not match the rules', async () => {
    const bg = createBackground(f.api);
    expect(await bg.onDownloadCreated(item({ url: 'https://cdn.test/pic.png', fileSize: 1000 }))).toBe('ignored');
    expect(await bg.onDownloadCreated(item({ url: 'blob:https://cdn.test/1' }))).toBe('ignored');
    expect(await bg.onDownloadCreated(item({ state: 'complete' }))).toBe('ignored');
    expect(f.log).toEqual([]);
    expect(f.sent).toEqual([]);
  });

  it('cancels an immediate duplicate of a link already handed off', async () => {
    const bg = createBackground(f.api);
    await bg.onDownloadCreated(item({ id: 1 }));
    expect(await bg.onDownloadCreated(item({ id: 2 }))).toBe('duplicate');
    expect(f.sent).toHaveLength(1);
    expect(f.log.slice(-3)).toEqual(['pause:2', 'cancel:2', 'erase:2']);
  });

  it('asks first in ask mode and resumes the browser download if the prompt is closed', async () => {
    f = fakeApi(ok, { ...DEFAULT_SETTINGS, mode: 'ask' });
    const bg = createBackground(f.api);
    expect(await bg.onDownloadCreated(item())).toBe('prompted');
    expect(f.sent).toHaveLength(0);
    const [key, pending] = [...f.session.entries()][0] ?? [];
    expect(key).toMatch(/^prompt:/);
    expect(pending?.windowId).toBe(100);
    await bg.onWindowRemoved(100);
    expect(f.log).toEqual(['pause:7', 'resume:7']);
    expect(f.session.size).toBe(0);
  });

  it('completes an ask-mode prompt with Apollo Download Manager', async () => {
    f = fakeApi(ok, { ...DEFAULT_SETTINGS, mode: 'ask' });
    const bg = createBackground(f.api);
    await bg.onDownloadCreated(item());
    const id = ([...f.session.keys()][0] ?? '').slice('prompt:'.length);
    expect(await bg.onPageMessage({ type: 'prompt.get', id })).toMatchObject({ downloadId: 7 });
    expect(await bg.onPageMessage({ type: 'prompt.decide', id, choice: 'velocity' })).toMatchObject({ ok: true });
    expect(f.log).toEqual(['pause:7', 'badge:', 'cancel:7', 'erase:7', 'close:100']);
    expect(await bg.onPageMessage({ type: 'prompt.decide', id, choice: 'velocity' })).toMatchObject({ ok: false, error: { code: 'EXPIRED' } });
  });

  it('keeps the prompt open on failure so the user can choose the browser', async () => {
    f = fakeApi(notRunning, { ...DEFAULT_SETTINGS, mode: 'ask' });
    const bg = createBackground(f.api);
    await bg.onDownloadCreated(item());
    const id = ([...f.session.keys()][0] ?? '').slice('prompt:'.length);
    expect(await bg.onPageMessage({ type: 'prompt.decide', id, choice: 'velocity' })).toMatchObject({ ok: false });
    expect(f.session.size).toBe(1);
    await bg.onPageMessage({ type: 'prompt.decide', id, choice: 'browser' });
    expect(f.log.slice(-2)).toEqual(['resume:7', 'close:100']);
  });

  // #408: Firefox cancels a download paused before any data arrived, and then refuses to resume it.
  describe('when the browser can’t resume the paused download', () => {
    const cannotResume = (api: ExtApi) => { api.resumeDownload = (id) => Promise.reject(new Error(`Download ${String(id)} cannot be resumed`)); };

    it('starts it again in the browser when the app is unavailable', async () => {
      f = fakeApi(notRunning);
      cannotResume(f.api);
      expect(await createBackground(f.api).onDownloadCreated(item())).toBe('fallback');
      expect(f.log.slice(-2)).toEqual(['erase:7', 'browser:https://cdn.test/big.iso']);
    });

    it('starts it again in the browser when the prompt is closed', async () => {
      f = fakeApi(ok, { ...DEFAULT_SETTINGS, mode: 'ask' });
      cannotResume(f.api);
      const bg = createBackground(f.api);
      await bg.onDownloadCreated(item());
      await bg.onWindowRemoved(100);
      expect(f.log).toEqual(['pause:7', 'erase:7', 'browser:https://cdn.test/big.iso']);
    });

    it('starts it again in the browser when the user chooses the browser', async () => {
      f = fakeApi(ok, { ...DEFAULT_SETTINGS, mode: 'ask' });
      cannotResume(f.api);
      const bg = createBackground(f.api);
      await bg.onDownloadCreated(item());
      const id = ([...f.session.keys()][0] ?? '').slice('prompt:'.length);
      await bg.onPageMessage({ type: 'prompt.decide', id, choice: 'browser' });
      expect(f.log).toEqual(['pause:7', 'erase:7', 'browser:https://cdn.test/big.iso', 'close:100']);
    });

    it('starts it again in the browser when the prompt window can’t open', async () => {
      f = fakeApi(ok, { ...DEFAULT_SETTINGS, mode: 'ask' });
      cannotResume(f.api);
      f.api.openPromptWindow = () => Promise.reject(new Error('no window'));
      expect(await createBackground(f.api).onDownloadCreated(item())).toBe('fallback');
      expect(f.log).toEqual(['pause:7', 'erase:7', 'browser:https://cdn.test/big.iso']);
    });

    it('doesn’t take the restarted download again', async () => {
      expect(await createBackground(f.api).onDownloadCreated(item({ byExtensionId: 'self' }))).toBe('ignored');
    });
  });

  // #585 (PO decision): in Firefox, the fallback above left an empty file and a .part file, and saved the real file as
  // "(1)". Firefox's download now runs on while the app decides, and is cancelled only once the app takes it.
  describe('in a browser that isn’t paused while the app decides (Firefox)', () => {
    const firefox = (reply: Reply, settings: unknown = DEFAULT_SETTINGS) => {
      const g = fakeApi(reply, settings);
      g.api.pausesWhileDeciding = false;
      return g;
    };

    it('cancels the browser’s download only once the app takes it', async () => {
      f = firefox(ok);
      expect(await createBackground(f.api).onDownloadCreated(item())).toBe('handed-off');
      expect(f.log).toEqual(['badge:', 'cancel:7', 'erase:7']);
    });

    it('leaves the browser’s download alone when the app is unavailable', async () => {
      f = firefox(notRunning);
      expect(await createBackground(f.api).onDownloadCreated(item())).toBe('fallback');
      expect(f.log).toEqual(['badge:!']);
    });

    it('leaves it alone when the prompt is closed, the user chooses the browser, or the prompt can’t open', async () => {
      const ask = { ...DEFAULT_SETTINGS, mode: 'ask' };
      f = firefox(ok, ask);
      let bg = createBackground(f.api);
      await bg.onDownloadCreated(item());
      await bg.onWindowRemoved(100);
      expect(f.log).toEqual([]);

      f = firefox(ok, ask);
      bg = createBackground(f.api);
      await bg.onDownloadCreated(item());
      const id = ([...f.session.keys()][0] ?? '').slice('prompt:'.length);
      await bg.onPageMessage({ type: 'prompt.decide', id, choice: 'browser' });
      expect(f.log).toEqual(['close:100']);

      f = firefox(ok, ask);
      f.api.openPromptWindow = () => Promise.reject(new Error('no window'));
      expect(await createBackground(f.api).onDownloadCreated(item())).toBe('fallback');
      expect(f.log).toEqual([]);
    });

    it('cancels a duplicate without pausing it', async () => {
      f = firefox(ok);
      const bg = createBackground(f.api);
      await bg.onDownloadCreated(item({ id: 1 }));
      expect(await bg.onDownloadCreated(item({ id: 2 }))).toBe('duplicate');
      expect(f.log.slice(-2)).toEqual(['cancel:2', 'erase:2']);
      expect(f.log).not.toContain('pause:2');
    });
  });

  it('context menu sends the link and falls back to a browser download on failure', async () => {
    let bg = createBackground(f.api);
    expect(await bg.onContextMenu({ linkUrl: 'https://cdn.test/a.zip', pageUrl: 'https://site.test/p' })).toMatchObject({ ok: true });
    expect(f.sent[0]).toMatchObject({ payload: { url: 'https://cdn.test/a.zip', referrer: 'https://site.test/p', source: 'contextMenu' } });
    f = fakeApi(notRunning);
    bg = createBackground(f.api);
    await bg.onContextMenu({ linkUrl: 'https://cdn.test/a.zip' });
    expect(f.log).toContain('browser:https://cdn.test/a.zip');
  });

  it('refuses to send non-http links from the popup', async () => {
    const bg = createBackground(f.api);
    expect(await bg.onPageMessage({ type: 'add', url: 'file:///etc/shadow' })).toMatchObject({ ok: false });
    expect(f.sent).toHaveLength(0);
  });

  it('validates page messages', () => {
    expect(isPageMessage({ type: 'status' })).toBe(true);
    expect(isPageMessage({ type: 'add', url: 1 })).toBe(false);
    expect(isPageMessage({ type: 'prompt.decide', id: 'a', choice: 'delete' })).toBe(false);
    expect(isPageMessage({ type: 'exec' })).toBe(false);
    expect(isPageMessage(null)).toBe(false);
  });
});

describe('magnet links', () => {
  const magnet = 'magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=album';

  it('sends magnet links from the context menu without a browser fallback', async () => {
    const f = fakeApi(notRunning);
    const bg = createBackground(f.api);
    const r = await bg.onContextMenu({ linkUrl: magnet, pageUrl: 'https://site.test/page' });
    expect(r.ok).toBe(false);
    expect(f.sent[0]).toMatchObject({ type: 'download.add', payload: { url: magnet, source: 'contextMenu', referrer: 'https://site.test/page' } });
    // Browsers cannot download magnet links themselves.
    expect(f.log.some((l) => l.startsWith('browser:'))).toBe(false);
  });

  it('ignores captured magnet clicks unless torrent capture is on', async () => {
    const off = fakeApi(ok);
    expect(await createBackground(off.api).onCapturedMagnet(magnet, 'https://site.test/')).toBe('ignored');
    expect(off.sent).toHaveLength(0);
    const on = fakeApi(ok, { ...DEFAULT_SETTINGS, captureTorrents: true });
    const bg = createBackground(on.api);
    expect(await bg.onCapturedMagnet(magnet, 'https://site.test/')).toBe('handed-off');
    expect(on.sent[0]).toMatchObject({ type: 'download.add', payload: { url: magnet, source: 'intercept', referrer: 'https://site.test/' } });
    expect(await bg.onCapturedMagnet(magnet, 'https://site.test/')).toBe('duplicate');
    expect(await bg.onCapturedMagnet('magnet:?dn=nohash', 'https://site.test/')).toBe('ignored');
    expect(await createBackground(fakeApi(ok, { ...DEFAULT_SETTINGS, captureTorrents: true, mode: 'off' }).api).onCapturedMagnet(magnet, 'https://site.test/')).toBe('ignored');
  });

  it('accepts only well-formed messages from the magnet content script', () => {
    expect(isContentMessage({ type: 'magnet', url: magnet })).toBe(true);
    expect(isContentMessage({ type: 'magnet', url: 'https://x.test/a.zip' })).toBe(false);
    expect(isContentMessage({ type: 'magnet', url: magnet + 'a'.repeat(9000) })).toBe(false);
    expect(isContentMessage({ type: 'add', url: magnet })).toBe(false);
    expect(isContentMessage(null)).toBe(false);
  });
});

describe('recent sends (#356)', () => {
  it('records each send with its host and file name only', async () => {
    const f = fakeApi(ok);
    const bg = createBackground(f.api);
    await bg.onPageMessage({ type: 'add', url: 'https://cdn.test/dir/a.iso?token=secret' });
    await bg.onDownloadCreated(item({ id: 3, url: 'https://cdn.test/big.iso' }));
    expect(f.stored.recent).toEqual([
      { name: 'big.iso', host: 'cdn.test', ok: true, at: 1234 },
      { name: 'a.iso', host: 'cdn.test', ok: true, at: 1234 },
    ]);
    expect(JSON.stringify(f.stored.recent)).not.toContain('secret');
  });

  it('records a failed send with its error code', async () => {
    const f = fakeApi(notRunning);
    const bg = createBackground(f.api);
    await bg.onContextMenu({ linkUrl: 'https://cdn.test/b.zip' });
    expect(f.stored.recent).toEqual([{ name: 'b.zip', host: 'cdn.test', ok: false, code: 'DESKTOP_NOT_RUNNING', at: 1234 }]);
  });

  it('does not record a link it refused to send', async () => {
    const f = fakeApi(ok);
    const bg = createBackground(f.api);
    await bg.onPageMessage({ type: 'add', url: 'file:///etc/passwd' });
    expect(f.stored.recent).toBeUndefined();
  });

  it('still hands off when the list cannot be saved', async () => {
    const f = fakeApi(ok);
    f.api.setRecent = () => Promise.reject(new Error('quota'));
    const bg = createBackground(f.api);
    expect(await bg.onDownloadCreated(item())).toBe('handed-off');
  });
});

describe('files chosen on a page (#426)', () => {
  const links = (n: number) => Array.from({ length: n }, (_, i) => ({ url: `https://cdn.test/${String(i)}.iso`, filename: `${String(i)}.iso` }));

  it('sends them in as few messages as the app allows, with the page as referrer, and adds up the answers', async () => {
    const f = fakeApi((m) => ({ v: 1, id: m.id, ok: true, result: { action: 'sent', added: (m.payload as { links: unknown[] }).links.length, prompted: 0, failed: [] } }));
    const o = await createBackground(f.api).onPageFiles(links(150), 'https://site.test/files/');
    expect(f.sent.map((m) => m.type)).toEqual(['download.addMany', 'download.addMany']);
    expect(f.sent[0]).toMatchObject({ payload: { referrer: 'https://site.test/files/' } });
    expect(o).toEqual({ added: 150, prompted: 0, failed: [], error: null, notSent: 0 });
    expect(f.log).toEqual(['badge:']);
  });

  it('stops after the app refuses one message, and counts the rest as not sent', async () => {
    const f = fakeApi(notRunning);
    const o = await createBackground(f.api).onPageFiles(links(150), 'https://site.test/files/');
    expect(f.sent).toHaveLength(1);
    expect(o).toMatchObject({ added: 0, notSent: 150, error: { code: 'DESKTOP_NOT_RUNNING' } });
    expect(f.log).toEqual(['badge:!']);
  });
});
