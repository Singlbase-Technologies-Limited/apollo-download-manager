import { createBackground, isContentMessage, isPageMessage, type ExtApi, type PendingPrompt } from './background-core';
import { ext } from './shared/ext';
import { sanitizeSettings } from './shared/settings';
import { EXTENSION_NAME } from './shared/branding';
import { RECENT_KEY } from './shared/recent';
import { syncMagnetCapture as syncMagnetCaptureWith, syncPageButton as syncPageButtonWith, type OptionalScriptApi } from './shared/magnet-capture';
import { pageSendOf } from './shared/page-store';

const MENU_ID = 'velocity-v2-download-link';

// storage.session keeps pending prompts across service worker restarts; fall back to memory.
const memory = new Map<string, PendingPrompt>();
const session = ext.storage.session as chrome.storage.StorageArea | undefined;

const api: ExtApi = {
  selfId: ext.runtime.id,
  // Only Firefox has runtime.getBrowserInfo; it isn't paused while the app decides (#585).
  pausesWhileDeciding: typeof (ext.runtime as { getBrowserInfo?: unknown }).getBrowserInfo !== 'function',
  sendNativeMessage: (app, msg) => ext.runtime.sendNativeMessage(app, msg),
  getSettings: async () => (await ext.storage.local.get('settings')).settings,
  pauseDownload: (id) => ext.downloads.pause(id),
  resumeDownload: (id) => ext.downloads.resume(id),
  cancelDownload: (id) => ext.downloads.cancel(id),
  eraseDownload: async (id) => {
    await ext.downloads.erase({ id });
  },
  startBrowserDownload: async (url) => {
    await ext.downloads.download({ url });
  },
  openPromptWindow: async (promptId) => {
    const w = await ext.windows.create({ url: ext.runtime.getURL(`prompt.html?id=${encodeURIComponent(promptId)}`), type: 'popup', width: 460, height: 340, focused: true });
    return w?.id;
  },
  closeWindow: (id) => ext.windows.remove(id),
  setBadge: async (text, title) => {
    await ext.action.setBadgeText({ text });
    await ext.action.setBadgeBackgroundColor({ color: '#dc2626' });
    await ext.action.setTitle({ title: title || EXTENSION_NAME });
  },
  sessionGet: async (key) => (session ? ((await session.get(key))[key] as PendingPrompt | undefined) : memory.get(key)),
  sessionSet: async (key, value) => {
    if (session) await session.set({ [key]: value });
    else memory.set(key, value);
  },
  sessionRemove: async (key) => {
    if (session) await session.remove(key);
    else memory.delete(key);
  },
  sessionAll: async () => (session ? await session.get<Record<string, PendingPrompt>>(null) : Object.fromEntries(memory)),
  getRecent: async () => (await ext.storage.local.get(RECENT_KEY))[RECENT_KEY],
  setRecent: (list) => ext.storage.local.set({ [RECENT_KEY]: list }),
  now: () => Date.now(),
};

const bg = createBackground(api);

async function syncContextMenu() {
  const s = sanitizeSettings((await ext.storage.local.get('settings')).settings);
  await ext.contextMenus.removeAll();
  if (s.contextMenu) {
    ext.contextMenus.create({ id: MENU_ID, title: `Download with ${EXTENSION_NAME}`, contexts: ['link', 'image', 'video', 'audio'] });
  }
}

const MAGNET_SCRIPT = 'velocity-v2-magnet-links';
const PAGES = { origins: ['<all_urls>'] };

const PAGE_SCRIPT = 'velocity-v2-page-files';

/**
 * The optional scripts' rules are in shared/magnet-capture.ts; this is the browser's side of them: the magnet click
 * script, and the page button's (#426), which starts once the page has loaded.
 */
function scriptApi(id: string, file: string, runAt: 'document_start' | 'document_idle'): OptionalScriptApi {
  return {
    getSettings: async () => sanitizeSettings((await ext.storage.local.get('settings')).settings),
    hasPageAccess: () => ext.permissions.contains(PAGES),
    isRegistered: async () => (await ext.scripting.getRegisteredContentScripts({ ids: [id] })).length > 0,
    register: () =>
      ext.scripting.registerContentScripts([{ id, js: [file], matches: ['<all_urls>'], runAt, allFrames: false, persistAcrossSessions: true }]).catch(() => undefined),
    unregister: () => ext.scripting.unregisterContentScripts({ ids: [id] }).catch(() => undefined),
    openTabs: () => ext.tabs.query({}),
    inject: async (tabId) => {
      await ext.scripting.executeScript({ target: { tabId }, files: [file] });
    },
  };
}
const magnetApi = scriptApi(MAGNET_SCRIPT, 'magnet.js', 'document_start');
const pageApi = scriptApi(PAGE_SCRIPT, 'pagefiles.js', 'document_idle');
const syncMagnetCapture = () => syncMagnetCaptureWith(magnetApi);
const syncPageButton = () => syncPageButtonWith(pageApi);
const syncScripts = () => {
  void syncMagnetCapture();
  void syncPageButton();
};

const syncAll = () => {
  void syncContextMenu();
  syncScripts();
};
ext.runtime.onInstalled.addListener(syncAll);
ext.runtime.onStartup.addListener(syncAll);
ext.storage.onChanged.addListener((changes, area) => {
  if (area === 'local' && 'settings' in changes) syncAll();
});
ext.permissions.onRemoved.addListener(syncScripts);
ext.permissions.onAdded.addListener(syncScripts);

// Alt+Shift+D (#426): the page's file panel, by keyboard.
ext.commands.onCommand.addListener((command) => {
  if (command !== 'open-page-files') return;
  void ext.tabs.query({ active: true, currentWindow: true }).then(([tab]) => {
    if (tab?.id !== undefined) void ext.tabs.sendMessage(tab.id, { type: 'page.files.open' }).catch(() => undefined);
  });
});

ext.downloads.onCreated.addListener((item) => {
  void bg.onDownloadCreated({
    id: item.id,
    url: item.url,
    finalUrl: item.finalUrl,
    referrer: item.referrer,
    filename: item.filename,
    mime: item.mime,
    fileSize: item.fileSize,
    totalBytes: item.totalBytes,
    incognito: item.incognito,
    byExtensionId: item.byExtensionId,
    state: item.state,
  });
});

ext.windows.onRemoved.addListener((id) => void bg.onWindowRemoved(id));

ext.contextMenus.onClicked.addListener((info) => {
  if (info.menuItemId === MENU_ID) {
    const i: { linkUrl?: string; srcUrl?: string; pageUrl?: string } = {};
    if (info.linkUrl) i.linkUrl = info.linkUrl;
    if (info.srcUrl) i.srcUrl = info.srcUrl;
    if (info.pageUrl) i.pageUrl = info.pageUrl;
    void bg.onContextMenu(i);
  }
});

ext.runtime.onMessage.addListener((msg: unknown, sender, sendResponse) => {
  // The magnet content script may only report a magnet link from a tab.
  if (sender.id === ext.runtime.id && sender.tab && isContentMessage(msg)) {
    void bg.onCapturedMagnet(msg.url, sender.tab.url);
    return false;
  }
  // The page button's script may only send the files the user chose on its page (#426).
  const pageLinks = sender.id === ext.runtime.id && sender.tab ? pageSendOf(msg) : null;
  if (pageLinks) {
    bg.onPageFiles(pageLinks, sender.tab?.url).then(sendResponse, (e: unknown) => {
      sendResponse({ added: 0, prompted: 0, failed: [], error: { code: 'INTERNAL', message: String(e) }, notSent: pageLinks.length });
    });
    return true;
  }
  // Otherwise only the extension's own pages may talk to the background.
  if (sender.id !== ext.runtime.id || !sender.url?.startsWith(ext.runtime.getURL('')) || !isPageMessage(msg)) return false;
  bg.onPageMessage(msg).then(sendResponse, (e: unknown) => {
    sendResponse({ ok: false, error: { code: 'INTERNAL', message: String(e) } });
  });
  return true;
});
