// A fake native side for the window's tests (#29): the commands of docs/CONTRACTS.md over Tauri's
// IPC mock, answering with the generated contract fixtures, and recording every call.
import { emit } from '@tauri-apps/api/event';
import { mockIPC, mockWindows } from '@tauri-apps/api/mocks';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import {
  COMMAND_API_VERSION,
  DEFAULT_COLUMNS,
  type AddRequest,
  type AddResult,
  type AppInfo,
  type BatchResult,
  type BrowserIntegration,
  type Capabilities,
  type Category,
  type CategoryMove,
  type DestinationCheck,
  type DiagnosticReport,
  type DownloadMirrors,
  type DownloadsSnapshot,
  type HistoryPage,
  type HistoryQuery,
  type MirrorCandidate,
  type ErrorCode,
  type PeerStatus,
  type NetworkAdapter,
  type NetworkStatus,
  type Settings,
  type ShellSettings,
  type TorrentDetails,
  type TorrentPreview,
  type TrackerStatus,
} from '../contract';

export const fixture = (name: string): unknown =>
  JSON.parse(readFileSync(join(__dirname, '..', '..', 'tests', 'fixtures', 'contract', name), 'utf8'));

export interface FakeState {
  appInfo: AppInfo;
  settings: ShellSettings;
  /** Whether the desktop has a tray icon (#460). */
  tray: boolean;
  snapshot: DownloadsSnapshot;
  categories: Category[];
  /** What the folder chooser returns; `null` is a cancel. */
  chosenDirectory: string | null;
  /** What the `.torrent` chooser returns; empty is a cancel. */
  chosenTorrents: string[];
  chosenMetalinks: string[];
  /** What the SSH key chooser returns; `null` is a cancel. */
  chosenKey: string | null;
  capabilities: Capabilities;
  /** What `check_destination` answers for its arguments. */
  destination: (args: { url: string; directory: string | null; fileName: string | null; categoryId: string | null }) => DestinationCheck;
  /** What `add_downloads` answers; by default, every link and file is added. */
  addResults: (request: AddRequest) => AddResult[];
  /** What a command over several downloads answers; by default, each id is done. */
  batch: (cmd: string, ids: string[]) => BatchResult;
  /** Commands that wait for this promise before they answer, to see the window while one is sent. */
  hold: Partial<Record<string, Promise<void>>>;
  /** What `find_mirrors` answers for a link, or the error code it fails with (#324). */
  foundMirrors: (link: string) => MirrorCandidate[] | ErrorCode;
  /** Each download's mirrors (#324), as `download_mirrors` answers. */
  mirrors: Record<string, DownloadMirrors>;
  /** What `get_diagnostics` answers, and where `export_diagnostics` saved (`null`: the user cancelled) (#28). */
  diagnostics: () => DiagnosticReport;
  exportedTo: string | null;
  /** What `get_history` answers for a query (#32). */
  history: (query: HistoryQuery) => HistoryPage;
  /** The Settings screen's settings, as `set_settings` saved them, and the helper's network (#30). */
  appSettings: Settings;
  /** The proxy's password, as `set_proxy_password` set it (#192). */
  proxyPassword: string | null;
  browser: BrowserIntegration;
  /** Links from the browser waiting for the window, as `take_browser_requests` hands them over (#415). */
  browserRequests: unknown[];
  network: NetworkStatus;
  /** This computer's network adapters (#471). */
  adapters: NetworkAdapter[];
  /** What `set_download_category` answers (#366); by default, nothing moved. */
  categoryMove: (args: { id: string; categoryId: string | null }) => CategoryMove;
  /** Commands that fail, with the code they fail with. */
  failures: Partial<Record<string, ErrorCode>>;
  /** Downloads whose file is a program: opening one needs `allowProgram` (#61). */
  programs: string[];
  /** What `preview_torrent_file` answers for a path (#63). */
  preview: (path: string) => TorrentPreview;
  /** What `get_torrent_details`, `get_torrent_trackers` and `get_torrent_peers` answer for an id (#63). */
  torrentDetails: (id: string) => TorrentDetails;
  trackers: (id: string) => TrackerStatus[];
  peers: (id: string) => PeerStatus[];
  calls: { cmd: string; args: Record<string, unknown> }[];
}

/** A first-run settings document: nothing saved yet. */
export function firstRun(): ShellSettings {
  return {
    appearance: {
      theme: 'system',
      density: 'compact',
      layout: { sidebarWidth: null, sidebarCollapsed: false, sidebarVisible: true, detailsWidth: null, detailsVisible: false },
      visibleColumns: [...DEFAULT_COLUMNS],
      columnWidths: {},
      timeFormat: 'twentyFourHour',
    },
    onboardingCompleted: false,
    guide: 'unseen',
    guideWelcome: false,
    tips: { enabled: true, shown: [], dismissed: [] },
    defaultDirectory: '/home/user/Downloads',
  };
}

/** Settings after the first-run setup and the guide (#463), with the default layout. */
export function setUp(): ShellSettings {
  return { ...firstRun(), onboardingCompleted: true, guide: 'finished', guideWelcome: true };
}

export function emptySnapshot(): DownloadsSnapshot {
  return { downloads: [], unavailable: [], needsLogin: [], engine: { state: 'running' }, torrentEngine: { state: 'running' }, storageError: null, schedule: null };
}

export function installFakeBackend(over: Partial<FakeState> = {}): FakeState {
  const state: FakeState = {
    appInfo: { name: 'Apollo Download Manager (dev)', version: '0.1.0', commandApiVersion: COMMAND_API_VERSION },
    settings: setUp(),
    tray: true,
    snapshot: emptySnapshot(),
    categories: [fixture('category.json') as Category],
    chosenDirectory: null,
    chosenTorrents: [],
    chosenMetalinks: [],
    chosenKey: null,
    capabilities: withSftp(fixture('capabilities.json') as Capabilities),
    destination: ({ directory, fileName, categoryId }) => ({
      directory: directory ?? '/home/user/Downloads',
      directoryExists: true,
      automaticDirectory: directory === null,
      categoryId,
      fileName,
      path: fileName === null ? null : `${directory ?? '/home/user/Downloads'}/${fileName}`,
      fileExists: false,
      partialDownloadExists: false,
      suggestedName: null,
    }),
    addResults: (request) =>
      [
        ...[...request.links, ...request.torrentFiles].map((source, i) => ({ source, outcome: { kind: 'added' as const, id: `d-${String(100 + i)}` } })),
        ...request.metalinkFiles.map((source, i) => ({ source, outcome: { kind: 'metalinkAdded' as const, ids: [`d-${String(200 + 2 * i)}`, `d-${String(201 + 2 * i)}`] } })),
      ],
    batch: (_cmd, ids) => ({ done: ids, failed: [], kept: [] }),
    hold: {},
    foundMirrors: () => 'NOT_FOUND',
    mirrors: {},
    diagnostics: () => fixture('diagnostics.json') as DiagnosticReport,
    exportedTo: null,
    history: () => ({ entries: [], total: 0 }),
    appSettings: fixture('settings.json') as Settings,
    proxyPassword: null,
    browser: fixture('browser-integration.json') as BrowserIntegration,
    browserRequests: [],
    network: { listenPort: 6890, listenError: null, portMapping: { state: 'off' }, adapterMissing: null },
    adapters: [],
    categoryMove: () => ({ kind: 'unchanged' }),
    failures: {},
    programs: [],
    preview: () => {
      const sample = fixture('torrent.json') as { preview: TorrentPreview };
      return { ...sample.preview, duplicate: null };
    },
    torrentDetails: () => (fixture('torrent.json') as { details: TorrentDetails }).details,
    trackers: () => [],
    peers: () => [],
    calls: [],
    ...over,
  };
  let next = 0;
  mockIPC(
    async (cmd, payload) => {
      const args = (payload ?? {}) as Record<string, unknown>;
      if (!cmd.startsWith('plugin:') || cmd.startsWith('plugin:window|')) state.calls.push({ cmd, args });
      await state.hold[cmd];
      const failure = state.failures[cmd];
      // Tauri rejects a failed command with its serialised error: the code, a string.
      // eslint-disable-next-line @typescript-eslint/only-throw-error
      if (failure) throw failure;
      switch (cmd) {
        case 'app_info':
          return state.appInfo;
        case 'get_shell_settings':
          return state.settings;
        case 'set_appearance':
          state.settings = { ...state.settings, appearance: args.appearance as ShellSettings['appearance'] };
          return state.settings.appearance;
        case 'complete_onboarding':
          state.settings = { ...state.settings, onboardingCompleted: true, guideWelcome: true, defaultDirectory: (args.directory as string).trim() };
          return state.settings;
        case 'set_tips':
          state.settings = { ...state.settings, tips: args.tips as ShellSettings['tips'] };
          return state.settings;
        case 'has_tray':
          return state.tray;
        case 'set_guide_state':
          // eslint-disable-next-line @typescript-eslint/only-throw-error
          if (args.state !== 'finished' && args.state !== 'skipped') throw 'INVALID_INPUT';
          state.settings = { ...state.settings, guide: args.state };
          return state.settings;
        case 'choose_directory':
          return state.chosenDirectory;
        case 'get_snapshot':
          return state.snapshot;
        case 'list_categories':
          return state.categories;
        case 'create_category': {
          next += 1;
          const created = { ...(args.input as Omit<Category, 'id' | 'builtin'>), id: `user-${String(next)}`, builtin: false };
          state.categories = [...state.categories, created];
          return created;
        }
        case 'update_category': {
          const updated = { ...(args.input as Omit<Category, 'id' | 'builtin'>), id: args.id as string, builtin: state.categories.find((c) => c.id === args.id)?.builtin ?? false };
          state.categories = state.categories.map((c) => (c.id === args.id ? updated : c));
          return updated;
        }
        case 'delete_category':
          state.categories = state.categories.filter((c) => c.id !== args.id);
          return null;
        case 'quit_app':
        case 'finish_downloads':
          return null;
        case 'check_destination':
          return state.destination(args as Parameters<FakeState['destination']>[0]);
        case 'add_downloads':
          return state.addResults(args.request as AddRequest);
        case 'get_capabilities':
          return state.capabilities;
        case 'choose_torrents':
          return state.chosenTorrents;
        case 'choose_metalinks':
          return state.chosenMetalinks;
        case 'choose_ssh_key':
          return state.chosenKey;
        case 'trust_host_key':
        case 'allow_download':
        case 'remember_login':
        case 'use_new_link':
        case 'remember_trackers':
        case 'forget_trackers':
          return null;
        case 'find_mirrors': {
          const found = state.foundMirrors(args.link as string);
          // Rejected as Tauri rejects a failed command: with its code, a string.
          // eslint-disable-next-line @typescript-eslint/only-throw-error
          if (typeof found === 'string') throw found;
          return found;
        }
        case 'download_mirrors':
          return state.mirrors[args.id as string] ?? { chosen: [], announced: [], official: null, changeable: true };
        case 'set_mirrors': {
          const id = args.id as string;
          const was = state.mirrors[id] ?? { chosen: [], announced: [], official: null, changeable: true };
          state.mirrors[id] = { ...was, chosen: args.mirrors as string[] };
          return null;
        }
        case 'get_browser_integration':
          return state.browser;
        case 'open_extension_page':
          return null;
        case 'take_browser_requests': {
          const waiting = state.browserRequests;
          state.browserRequests = [];
          return waiting;
        }
        case 'register_browser':
        case 'unregister_browser':
          state.browser = {
            ...state.browser,
            registrations: state.browser.registrations.map((r) =>
              r.browser === args.browser ? { ...r, registered: cmd === 'register_browser', hostMatches: cmd === 'register_browser' } : r,
            ),
          };
          return state.browser;
        case 'pause_downloads':
        case 'resume_downloads':
        case 'cancel_downloads':
        case 'retry_downloads':
        case 'remove_downloads':
          return state.batch(cmd, args.ids as string[]);
        case 'retry_failed':
        case 'pause_all':
        case 'resume_all':
        case 'set_start_at':
        case 'move_download':
        case 'set_torrent_seeding':
        case 'set_download_login':
        case 'set_download_speed_limit':
        case 'open_download_folder':
        case 'open_feedback_page':
        case 'open_discussions_page':
          return null;
        case 'set_download_category':
          return state.categoryMove(args as { id: string; categoryId: string | null });
        case 'set_download_connections':
          return args.connections;
        case 'preview_torrent_file':
          return state.preview(args.path as string);
        case 'get_torrent_details':
          return state.torrentDetails(args.id as string);
        case 'get_torrent_trackers':
          return state.trackers(args.id as string);
        case 'get_torrent_peers':
          return state.peers(args.id as string);
        case 'choose_torrent_files':
          return [];
        case 'reannounce_torrent':
        case 'set_torrent_upload_limit':
        case 'set_torrent_order':
          return null;
        case 'open_download_file':
          // eslint-disable-next-line @typescript-eslint/only-throw-error
          if (state.programs.includes(args.id as string) && args.allowProgram !== true) throw 'CONFIRMATION_REQUIRED';
          return null;
        case 'clear_completed':
          return 0;
        case 'get_settings':
          return state.appSettings;
        case 'set_settings':
          state.appSettings = args.settings as Settings;
          return state.appSettings;
        case 'forget_learned_servers':
          return null;
        case 'reset_settings':
          state.appSettings = { ...(fixture('settings.json') as Settings), downloads: state.appSettings.downloads };
          return state.appSettings;
        case 'get_proxy_password_set':
          return state.proxyPassword !== null;
        case 'set_proxy_password':
          state.proxyPassword = args.password as string | null;
          return null;
        case 'get_torrent_network':
          return state.network;
        case 'list_network_adapters':
          return state.adapters;
        case 'get_diagnostics':
          return state.diagnostics();
        case 'export_diagnostics':
          return state.exportedTo;
        case 'restart_engine':
        case 'restart_torrent_helper':
          return { state: 'running' };
        case 'get_history':
          return state.history(args.query as HistoryQuery);
        case 'clear_history':
          return 2;
        case 'history_ids':
          return state.history({ ...(args.query as HistoryQuery), limit: 10_000, offset: 0 }).entries.map((e) => e.id);
        case 'delete_history_entries':
          return null;
        // The title bar's window buttons.
        case 'plugin:window|is_maximized':
          return false;
        case 'plugin:window|minimize':
        case 'plugin:window|toggle_maximize':
        case 'plugin:window|close':
        case 'set_maximize_button_rect':
          return null;
        default:
          throw new Error(`the fake backend has no command ${cmd}`);
      }
    },
    { shouldMockEvents: true },
  );
  mockWindows('main');
  return state;
}

/** The sample engine, which downloads over SFTP too. */
export function withSftp(capabilities: Capabilities): Capabilities {
  const http = capabilities.protocols[0];
  return http ? { ...capabilities, protocols: [...capabilities.protocols, { ...http, kind: 'sftp' }] } : capabilities;
}

/** A link from the browser, as the app hands it over (#415): it waits, and the event says so. */
export async function sendFromBrowser(state: FakeState, request: unknown): Promise<void> {
  state.browserRequests = [...state.browserRequests, request];
  await emit('browser-request', null);
}

/** The calls of one command, in order. */
export const callsOf = (state: FakeState, cmd: string) => state.calls.filter((c) => c.cmd === cmd);
