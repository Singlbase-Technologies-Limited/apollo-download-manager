import { create } from 'zustand';
import { DEFAULT_LAYOUT, type LayoutPrefs } from '../layout/layoutLogic';
import type { ListView } from '../downloads/views';

/** What the main area shows: a list of downloads, or a screen. */
export type View = ListView | 'categories' | 'history';

/** The Settings screen's sections (#30). */
export type SettingsSection = 'general' | 'downloads' | 'performance' | 'bittorrent' | 'browser' | 'proxy' | 'notifications' | 'appearance' | 'storage' | 'advanced' | 'about';

/** What the Add dialog opens with (#60): pasted or dropped input, or what the browser sent (#64, #65). */
/** The controls a "Show me" tip can light, by their `data-tour` mark (#546). */
export type SpotlightId = 'whenFinished' | 'columns';

export interface AddPrefill {
  links?: string;
  fileName?: string;
  referrer?: string;
  torrentFiles?: string[];
  /** Sent from the browser: shown above the form. */
  fromBrowser?: { referrer: string | null; fileSize: number | null; mime: string | null };
}

/** Which download needs its login again, and whether it is then resumed or retried. */
export interface LoginRequest {
  id: string;
  then: 'resume' | 'retry';
}

// Presentation state only (V1's ui store); what the native side owns comes through queries and events.
interface UiState {
  view: View;
  /** The category the list is filtered by, if any. */
  categoryFilter: string | null;
  /** Panel sizes and visibility, loaded from and saved to the `appearance` settings. */
  layout: LayoutPrefs;
  /** The download the details panel was opened for; while open, the panel follows the focused row instead (#61). */
  detailsId: string | null;
  /** The Add dialog, and what it opened with. */
  addDialog: { open: boolean; prefill: AddPrefill | null };
  /** A download that came back without its login, and what to do once it is given again (#59). */
  loginRequest: LoginRequest | null;
  /** The user name last typed for each download, in the Add dialog or the login window, so the login window opens with it
   *  (#592). In memory only, as the PO decided: never saved, sent or shown in the list; empty again after a restart. */
  userNames: Record<string, string>;
  /** The torrent whose files are being chosen (#63). */
  chooseFilesId: string | null;
  /** The download whose own start time is being chosen (#350). */
  startAtId: string | null;
  /** The download being given a new link for the same file (#466). */
  newLinkId: string | null;
  /** The download whose mirrors are open (#324). */
  mirrorsId: string | null;
  /** The Settings screen's section shown (#30). */
  settingsSection: SettingsSection;
  /** Settings is open, in a window over the app (#364). */
  settingsOpen: boolean;
  /** The user guide's page and heading, while it is open over the app (#354). */
  guide: { page: string; anchor: string | null } | null;
  setView: (view: View) => void;
  setCategoryFilter: (id: string | null) => void;
  setLayout: (patch: Partial<LayoutPrefs>) => void;
  /** Opens the details panel for a download, or closes it (`null`); whether it is open is saved with the layout. */
  showDetails: (id: string | null) => void;
  /** Opens the Add dialog; what it opened with replaces an open one's. */
  openAdd: (prefill?: AddPrefill) => void;
  closeAdd: () => void;
  askLogin: (request: LoginRequest) => void;
  closeLogin: () => void;
  keepUserName: (id: string, userName: string) => void;
  openChooseFiles: (id: string) => void;
  openStartAt: (id: string) => void;
  closeStartAt: () => void;
  openNewLink: (id: string) => void;
  closeNewLink: () => void;
  openMirrors: (id: string) => void;
  closeMirrors: () => void;
  setSettingsSection: (section: SettingsSection) => void;
  /** Opens Settings over the app, at `section` when given, else where it was left. */
  openSettings: (section?: SettingsSection) => void;
  closeSettings: () => void;
  /** Opens the user guide at `page` (its first page when not given), scrolled to `anchor`. */
  openGuide: (page?: string, anchor?: string) => void;
  closeGuide: () => void;
  closeChooseFiles: () => void;
  /** The step of the guide after Get started on screen (#463), from 0; `null` when it isn't running. */
  tourStep: number | null;
  /** A control a "Show me" tip lit on the window (#546), with the tour's spotlight; `null` when none is. */
  spotlight: SpotlightId | null;
  openSpotlight: (id: SpotlightId) => void;
  closeSpotlight: () => void;
  startTour: () => void;
  setTourStep: (step: number) => void;
  endTour: () => void;
}

export const useUiStore = create<UiState>((set) => ({
  view: 'all',
  categoryFilter: null,
  layout: { ...DEFAULT_LAYOUT },
  detailsId: null,
  addDialog: { open: false, prefill: null },
  loginRequest: null,
  userNames: {},
  chooseFilesId: null,
  startAtId: null,
  newLinkId: null,
  mirrorsId: null,
  settingsSection: 'general',
  settingsOpen: false,
  guide: null,
  setView: (view) => { set({ view, categoryFilter: null }); },
  setCategoryFilter: (categoryFilter) => { set({ categoryFilter, view: 'all' }); },
  setLayout: (patch) => { set((s) => ({ layout: { ...s.layout, ...patch } })); },
  showDetails: (detailsId) => {
    set((s) => ({ detailsId, layout: s.layout.detailsVisible === (detailsId !== null) ? s.layout : { ...s.layout, detailsVisible: detailsId !== null } }));
  },
  openAdd: (prefill) => { set({ addDialog: { open: true, prefill: prefill ?? null } }); },
  closeAdd: () => { set({ addDialog: { open: false, prefill: null } }); },
  askLogin: (loginRequest) => { set({ loginRequest }); },
  closeLogin: () => { set({ loginRequest: null }); },
  keepUserName: (id, userName) => { set((s) => ({ userNames: { ...s.userNames, [id]: userName } })); },
  openChooseFiles: (chooseFilesId) => { set({ chooseFilesId }); },
  openStartAt: (startAtId) => { set({ startAtId }); },
  closeStartAt: () => { set({ startAtId: null }); },
  openNewLink: (newLinkId) => { set({ newLinkId }); },
  closeNewLink: () => { set({ newLinkId: null }); },
  openMirrors: (mirrorsId) => { set({ mirrorsId }); },
  closeMirrors: () => { set({ mirrorsId: null }); },
  setSettingsSection: (settingsSection) => { set({ settingsSection }); },
  openSettings: (section) => { set((s) => ({ settingsOpen: true, settingsSection: section ?? s.settingsSection })); },
  closeSettings: () => { set({ settingsOpen: false }); },
  openGuide: (page, anchor) => { set({ guide: { page: page ?? 'index', anchor: anchor ?? null } }); },
  closeGuide: () => { set({ guide: null }); },
  closeChooseFiles: () => { set({ chooseFilesId: null }); },
  tourStep: null,
  spotlight: null,
  openSpotlight: (spotlight) => { set({ spotlight }); },
  closeSpotlight: () => { set({ spotlight: null }); },
  startTour: () => { set({ tourStep: 0 }); },
  setTourStep: (tourStep) => { set({ tourStep }); },
  endTour: () => { set({ tourStep: null }); },
}));
