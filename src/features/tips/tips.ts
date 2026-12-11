/**
 * The tips (#460): one sentence about a feature the user may not know, shown at the moment it helps, in a card
 * in the corner (PO decisions on #460, 2026-11-17). None repeats what the guide after Get started shows (#463), and none
 * shows before the guide was finished or skipped.
 *
 * Two kinds (#546, PO decision 2026-12-08: "Build all 9"): a setting tip turns its feature on; a "Show me" tip, for a
 * feature without a switch, lights the control on the window or opens the guide where the feature is, and changes
 * nothing by itself.
 */
import { useQueryClient } from '@tanstack/react-query';
import { useCallback } from 'react';
import { toast } from 'sonner';
import { create } from 'zustand';
import type { GuideState, Settings, ShellSettings, TipId, TipsSettings } from '../../contract';
import { api } from '../../lib/api';
import { toApiError } from '../../lib/errors';
import { keys } from '../../lib/queries';
import { useUiStore, type SpotlightId } from '../../stores/ui';

interface TipBase {
  id: TipId;
  /** Where the Tips page lists it. */
  title: string;
  text: string;
  /** Only where the desktop has a tray. */
  needsTray: boolean;
}

/** A tip whose button turns its feature on. */
export interface SettingTip extends TipBase {
  kind: 'setting';
  /** The button that turns the feature on. */
  action: string;
  /** Whether the feature is still off, so the tip still helps. */
  helps: (s: Settings) => boolean;
  turnOn: (s: Settings) => Settings;
}

/** Where a "Show me" tip takes the user: a control lit on the window, or the guide's section on the feature. */
export type ShowTarget = { spotlight: SpotlightId } | { guide: string; anchor: string };

/** A tip about a feature without a switch: its button shows where the feature is (#546). */
export interface ShowTip extends TipBase {
  kind: 'show';
  action: 'Show me';
  helps: (s: Settings) => boolean;
  show: ShowTarget;
}

export type TipDef = SettingTip | ShowTip;

const always = () => true;

export const TIPS: readonly TipDef[] = [
  {
    kind: 'setting',
    id: 'restartOnNetwork',
    title: 'When the connection drops',
    text: 'A download stopped because the connection dropped. Apollo DM can wait, and restart downloads by itself when the network is back.',
    action: 'Restart them by themselves',
    helps: (s) => !s.queue.restartOnNetwork,
    turnOn: (s) => ({ ...s, queue: { ...s.queue, restartOnNetwork: true } }),
    needsTray: false,
  },
  {
    kind: 'setting',
    id: 'closeToTray',
    title: 'Downloading with the window closed',
    text: 'Closing the window can keep Apollo DM running in the tray, so your downloads carry on.',
    action: 'Close to the tray',
    helps: (s) => !s.general.closeToTray,
    turnOn: (s) => ({ ...s, general: { ...s.general, closeToTray: true } }),
    needsTray: true,
  },
  {
    kind: 'setting',
    id: 'chooseMagnetFiles',
    title: 'Choosing a torrent’s files',
    text: 'Apollo DM can show a magnet link’s files before it downloads them, so you take only the ones you want.',
    action: 'Show me the files first',
    helps: (s) => !s.newTorrents.chooseFilesForMagnets,
    turnOn: (s) => ({ ...s, newTorrents: { ...s.newTorrents, chooseFilesForMagnets: true } }),
    needsTray: false,
  },
  // #546
  {
    kind: 'setting',
    id: 'skipAddDialog',
    title: 'Links from the browser, at once',
    text: 'Links from your browser can start downloading at once, without the Add dialog. Torrents still ask first.',
    action: 'Start them at once',
    helps: (s) => s.browser.acceptRequests && s.browser.confirmBeforeAdding,
    turnOn: (s) => ({ ...s, browser: { ...s.browser, confirmBeforeAdding: false } }),
    needsTray: false,
  },
  {
    kind: 'setting',
    id: 'keepAwake',
    title: 'Long downloads and sleep',
    text: 'A download has more than half an hour to go. Apollo DM can keep the computer from going to sleep until it’s done.',
    action: 'Keep it awake',
    helps: (s) => !s.general.keepAwake,
    turnOn: (s) => ({ ...s, general: { ...s.general, keepAwake: true } }),
    needsTray: false,
  },
  {
    kind: 'setting',
    id: 'startAtLogin',
    title: 'Carrying on after a restart',
    text: 'Downloads were still waiting from last time. Apollo DM can start with your computer, so they carry on by themselves.',
    action: 'Start with the computer',
    helps: (s) => !s.general.startAtLogin,
    turnOn: (s) => ({ ...s, general: { ...s.general, startAtLogin: true } }),
    needsTray: false,
  },
  {
    kind: 'show',
    id: 'whenFinished',
    title: 'When downloads finish',
    text: 'When downloads finish, Apollo DM can put the computer to sleep, shut it down, or close. The button at the bottom of the window chooses it.',
    action: 'Show me',
    helps: always,
    show: { spotlight: 'whenFinished' },
    needsTray: false,
  },
  {
    kind: 'show',
    id: 'freshLink',
    title: 'A link that stopped working',
    text: 'A download’s link stopped working. Get a fresh link from the website, and Apollo DM continues the download from where it stopped.',
    action: 'Show me',
    helps: always,
    show: { guide: 'resume', anchor: 'when-the-link-expired' },
    needsTray: false,
  },
  {
    kind: 'show',
    id: 'speedLimit',
    title: 'A speed limit for one download',
    text: 'One download can have a speed limit of its own, so the others get more of your connection.',
    action: 'Show me',
    helps: always,
    show: { guide: 'add-a-download', anchor: 'before-you-add' },
    needsTray: false,
  },
  {
    kind: 'show',
    id: 'checksum',
    title: 'Checking a file',
    text: 'When a website gives a checksum for a file, add it with the link, and Apollo DM checks the finished file against it.',
    action: 'Show me',
    helps: always,
    show: { guide: 'add-a-download', anchor: 'before-you-add' },
    needsTray: false,
  },
  {
    kind: 'show',
    id: 'mirrors',
    title: 'Mirrors for large files',
    text: 'A large file can come from several mirrors at once, when the website offers more than one link for it.',
    action: 'Show me',
    helps: always,
    show: { guide: 'add-a-download', anchor: 'mirrors' },
    needsTray: false,
  },
  {
    kind: 'show',
    id: 'chooseColumns',
    title: 'Choosing the columns',
    text: 'The list can show more columns, such as the folder, the average speed or when a download finished.',
    action: 'Show me',
    helps: always,
    show: { spotlight: 'columns' },
    needsTray: false,
  },
];

export const tipOf = (id: TipId): TipDef => TIPS.find((t) => t.id === id) ?? (TIPS[0] as TipDef);

export interface TipContext {
  guide: GuideState;
  tips: TipsSettings;
  settings: Settings | undefined;
  tray: boolean;
  /** A tip was shown in this session already: at most one per session. */
  sessionUsed: boolean;
}

/** Whether the tip `id` may show now: after the guide, with tips on, once per session, never dismissed, still useful. */
export function mayShow(id: TipId, c: TipContext): boolean {
  const tip = tipOf(id);
  return (
    c.guide !== 'unseen' &&
    c.tips.enabled &&
    !c.sessionUsed &&
    !c.tips.dismissed.includes(id) &&
    c.settings !== undefined &&
    tip.helps(c.settings) &&
    (!tip.needsTray || c.tray)
  );
}

/** The tip after `current` that may show, going round and skipping `current` (#608); `null` when none is left. */
export function nextTip(current: TipId, c: TipContext): TipId | null {
  const from = TIPS.findIndex((t) => t.id === current);
  for (let step = 1; step < TIPS.length; step++) {
    const id = (TIPS[(from + step) % TIPS.length] as TipDef).id;
    // The once-a-session rule is for tips that show by themselves; this one was asked for.
    if (mayShow(id, { ...c, sessionUsed: false })) return id;
  }
  return null;
}

interface TipStore {
  /** Asked for by what just happened, waiting until nothing else is in the way. */
  pending: TipId | null;
  /** On screen. */
  current: TipId | null;
  sessionUsed: boolean;
  /** The Tips page under Help. */
  pageOpen: boolean;
  request: (id: TipId) => void;
  show: (id: TipId) => void;
  drop: () => void;
  close: () => void;
  /** Links from the browser confirmed in the Add dialog this session: the 3rd asks for its tip (#546). */
  browserLinks: number;
  browserLinkAdded: () => void;
  openPage: () => void;
  closePage: () => void;
}

export const useTipStore = create<TipStore>((set) => ({
  pending: null,
  current: null,
  sessionUsed: false,
  pageOpen: false,
  request: (id) => { set((s) => (s.sessionUsed || s.current !== null ? s : { pending: id })); },
  show: (id) => { set({ current: id, pending: null, sessionUsed: true }); },
  drop: () => { set({ pending: null }); },
  close: () => { set({ current: null }); },
  browserLinks: 0,
  browserLinkAdded: () => {
    set((s) => {
      const browserLinks = s.browserLinks + 1;
      const ask = browserLinks === 3 && !s.sessionUsed && s.current === null;
      return ask ? { browserLinks, pending: 'skipAddDialog' } : { browserLinks };
    });
  },
  openPage: () => { set({ pageOpen: true }); },
  closePage: () => { set({ pageOpen: false }); },
}));

/** The tip on screen, if any: the notifications move above it, so the two never overlap. */
export const useTipVisible = () => useTipStore((s) => s.current !== null);

/** What to save in the tips' state, as a function of what is saved now. */
export const withShown = (t: TipsSettings, id: TipId): TipsSettings => (t.shown.includes(id) ? t : { ...t, shown: [...t.shown, id] });
export const withDismissed = (t: TipsSettings, id: TipId): TipsSettings => (t.dismissed.includes(id) ? t : { ...t, dismissed: [...t.dismissed, id] });

/** Saves the tips' state and turns features on, through their own commands; a failure is said, never hidden. */
export function useTipActions() {
  const qc = useQueryClient();
  const save = useCallback(
    (change: (t: TipsSettings) => TipsSettings) => {
      const now = qc.getQueryData<ShellSettings>(keys.shellSettings);
      if (!now) return Promise.resolve();
      return api.setTips(change(now.tips)).then(
        (settings) => { qc.setQueryData(keys.shellSettings, settings); },
        (e: unknown) => { toast.error(`The tips couldn’t be saved: ${toApiError(e).message}`); },
      );
    },
    [qc],
  );
  const turnOn = useCallback(
    async (id: TipId) => {
      const tip = tipOf(id);
      if (tip.kind === 'show') {
        // Shows where the feature is, and changes nothing: the tip has done its job (#546).
        if ('spotlight' in tip.show) useUiStore.getState().openSpotlight(tip.show.spotlight);
        else useUiStore.getState().openGuide(tip.show.guide, tip.show.anchor);
        await save((t) => withDismissed(t, id));
        return;
      }
      try {
        const settings = qc.getQueryData<Settings>(keys.settings) ?? (await api.settings());
        qc.setQueryData(keys.settings, await api.setSettings(tip.turnOn(settings)));
        toast.success('Turned on. You can change it in Settings.');
        await save((t) => withDismissed(t, id));
      } catch (e) {
        toast.error(`The setting couldn’t be changed: ${toApiError(e).message}`);
      }
    },
    [qc, save],
  );
  return {
    markShown: (id: TipId) => save((t) => withShown(t, id)),
    dismiss: (id: TipId) => save((t) => withDismissed(t, id)),
    setEnabled: (enabled: boolean) => save((t) => ({ ...t, enabled })),
    turnOn,
  };
}
