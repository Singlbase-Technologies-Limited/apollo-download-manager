//! The downloads: the manager on its own thread, its commands, and its snapshots as events (#58).
//! Commands stay thin: they check what the UI sent, ask the manager, and return what it answered.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tauri::{AppHandle, Emitter, Manager as _, State};
use velocity_core::app_settings::UpkeepSettings;
use velocity_core::database::Database;
use velocity_core::domain::{
    BatchResult, ConfirmKind, DownloadsSnapshot, EngineHealth, ErrorCode, KeptFile,
};
use velocity_core::history::{HistoryPage, HistoryQuery, StorageSettings};
use velocity_core::manager::{
    Manager, ManagerService, MoveDirection, SensitiveOptions, TorrentDetails, TorrentPreview,
};
use velocity_core::paths::Paths;
use velocity_core::seeding::SeedPolicy;
use velocity_core::torrent_engine::{
    MissingTorrentEngine, PeerStatus, TorrentEngine, TorrentSettings, TrackerStatus,
};
use velocity_core::transfer::{DirectTransfer, Limits, MissingEngine};
use velocity_torrent::supervisor::SupervisedTorrentEngine;
use velocity_transfer::supervisor::{SupervisedEngine, SupervisorOptions};

use crate::shell::ShellState;

/// The event each new snapshot is sent as.
pub const SNAPSHOT_EVENT: &str = "downloads-snapshot";

/// The manager, as the commands reach it.
pub type Downloads = Arc<ManagerService>;

/// The transfer engine's and the torrent helper's programs, beside the app's.
pub const ENGINE_PROGRAM: &str = "velocity-transfer";
pub const TORRENT_PROGRAM: &str = "velocity-torrent";

/// Where the program `name` is: beside the app's own executable (PO decision on #58). In
/// development that is `target/debug`; the Windows installer puts the engine, the torrent helper
/// and the native host there (#81).
pub fn program_beside(app: &Path, name: &str) -> PathBuf {
    app.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// Runs `clear`, which clears the window's own browsing data, unless an earlier start did (#345,
/// PO decision). The window keeps nothing of its own there (no storage, no cookies), so only the
/// autofill entries versions before 0.2.0 kept, and the page cache, go. A failure is logged and
/// not recorded, so the next start tries again.
fn clear_window_data_once(database: &Database, clear: impl FnOnce() -> Result<(), String>) {
    let upkeep: UpkeepSettings = database.section().unwrap_or_default();
    if upkeep.window_data_cleared {
        return;
    }
    if let Err(e) = clear() {
        tracing::warn!("the window's old browsing data couldn't be cleared: {e}");
        return;
    }
    let done = UpkeepSettings {
        window_data_cleared: true,
    };
    match database.save_section(&done, velocity_core::manager::now_ms()) {
        Ok(_) => tracing::info!("the window's old browsing data was cleared"),
        Err(e) => {
            tracing::warn!("clearing the window's old browsing data couldn't be recorded: {e}")
        }
    }
}

/// Starts watching the system's network (#318) for as long as the app runs, and returns the
/// signal it raises. Without a watcher the downloads waiting for the network start again when
/// the app starts, or by hand; the failure is logged.
fn watch_network(app: &AppHandle) -> Arc<std::sync::atomic::AtomicBool> {
    let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    match velocity_core::network_watch::NetworkWatch::start(Arc::clone(&signal)) {
        Ok(watch) => {
            app.manage(watch);
        }
        Err(code) => tracing::warn!("the network isn't watched: {code:?}"),
    }
    signal
}

/// Opens the database, starts the transfer engine, the torrent helper and the manager. An engine
/// that can't start leaves the app running without it, saying why ([`MissingEngine`],
/// [`MissingTorrentEngine`]); a database that can't open stops it.
pub fn start(app: &AppHandle, paths: &Paths) -> Result<Downloads, String> {
    let database = Database::open(&paths.database()).map_err(|e| e.to_string())?;
    // What closing and notifications do (#29). A saved section this build can't read is left as
    // it was, and the defaults apply until it is fixed.
    let shell = app.state::<ShellState>();
    if let Ok(mut general) = shell.general.lock() {
        *general = database.section().unwrap_or_default();
    }
    if let Ok(mut notifications) = shell.notifications.lock() {
        *notifications = database.section().unwrap_or_default();
    }
    // The autofill entries earlier versions' window kept are cleared once (#345).
    clear_window_data_once(&database, || {
        let window = app
            .get_webview_window("main")
            .ok_or_else(|| "no main window".to_owned())?;
        window.clear_all_browsing_data().map_err(|e| e.to_string())
    });
    let exe = std::env::current_exe()
        .map_err(|e| format!("{} ({e})", ErrorCode::EngineMissing.user_message()))?;
    let program = program_beside(&exe, ENGINE_PROGRAM);
    let engine: Box<dyn DirectTransfer> =
        match SupervisedEngine::start(program.clone(), SupervisorOptions::default()) {
            Ok(engine) => Box::new(engine),
            Err(code) => {
                tracing::warn!("the transfer engine couldn't start: {code:?}");
                Box::new(MissingEngine::new(code, program))
            }
        };
    // The torrent helper starts with the saved settings (#30); a section that can't be read
    // leaves its defaults, which are V1's, and the Settings screen says why.
    let torrent_settings: TorrentSettings = database.section().unwrap_or_default();
    // Logins the user asked to remember are kept in the system keychain (#70), and so is the
    // proxy's password (#192), which the torrent helper gets before anything else.
    let keychain = velocity_core::keychain::SystemKeychain::new();
    let proxy =
        velocity_core::manager::saved_proxy(&database.section().unwrap_or_default(), &keychain);
    let torrents: Box<dyn TorrentEngine> = match SupervisedTorrentEngine::start_with_proxy(
        program_beside(&exe, TORRENT_PROGRAM),
        SupervisorOptions::default(),
        torrent_settings,
        proxy,
    ) {
        Ok(torrents) => Box::new(torrents),
        Err(code) => {
            tracing::warn!("the torrent helper couldn't start: {code:?}");
            Box::new(MissingTorrentEngine::new(code))
        }
    };
    let mut manager = Manager::open_with_keychain(engine, Arc::new(database), Box::new(keychain))
        .map_err(|e| e.to_string())?
        .with_torrents(torrents)
        // Downloads waiting for the network start again when it changes (#318).
        .with_network_signal(watch_network(app))
        // `.torrent` links are fetched into the app's own folder (#60).
        .with_torrent_links(paths.torrent_links_dir())
        .map_err(|code| {
            format!(
                "{} ({})",
                code.user_message(),
                paths.torrent_links_dir().display()
            )
        })?;
    // Starting at sign-in (#321): this build's own entry in the user's start-up list.
    if let (Some(list), Ok(program)) = (
        velocity_core::autostart::StartupList::user(),
        std::env::current_exe(),
    ) {
        let branding = velocity_core::branding::branding();
        manager = manager.with_startup(
            list,
            velocity_core::autostart::Entry {
                identifier: branding.app_identifier().to_owned(),
                name: branding.app_product_name().to_owned(),
                program,
            },
        );
    }
    // The history's retention (#32, V1's), when the app starts. A failure is the snapshot's
    // storage error, which the window shows; the app runs on.
    let _ = manager.apply_retention(velocity_core::manager::now_ms());
    // The saved settings (#30): the queue, the engine, the limits and the switches.
    if let Err(code) = manager.apply_saved_settings(velocity_core::manager::now_ms()) {
        tracing::warn!("the saved settings couldn't be applied: {code:?}");
    }
    let app = app.clone();
    let mut last: Option<DownloadsSnapshot> = None;
    Ok(Arc::new(ManagerService::start(manager, move |snapshot| {
        // Emitting fails only once the app is closing, when no window is left to show it.
        let _ = app.emit(SNAPSHOT_EVENT, snapshot);
        if let Some(before) = &last {
            // In words, never a type's debug text (#274).
            if before.engine != snapshot.engine {
                tracing::info!("transfer engine: {}", snapshot.engine);
            }
            if before.torrent_engine != snapshot.torrent_engine {
                tracing::info!("torrent helper: {}", snapshot.torrent_engine);
            }
            if before.storage_error != snapshot.storage_error {
                match snapshot.storage_error {
                    Some(code) => {
                        tracing::warn!("saving downloads failed: {}", code.user_message())
                    }
                    None => tracing::info!("saving downloads works again"),
                }
            }
        }
        app.state::<ShellState>()
            .observe(&app, last.as_ref(), snapshot);
        last = Some(snapshot.clone());
    })))
}

/// Runs `f` on the manager's thread, off the window's thread.
pub(crate) async fn on_manager<R: Send + 'static>(
    downloads: &Downloads,
    f: impl FnOnce(&mut Manager) -> R + Send + 'static,
) -> Result<R, ErrorCode> {
    let service = Arc::clone(downloads);
    tauri::async_runtime::spawn_blocking(move || service.call(f))
        .await
        .map_err(|_| ErrorCode::Internal)?
}

#[tauri::command]
pub async fn get_snapshot(downloads: State<'_, Downloads>) -> Result<DownloadsSnapshot, ErrorCode> {
    on_manager(&downloads, |m| m.snapshot()).await
}

#[tauri::command]
pub async fn pause_downloads(
    downloads: State<'_, Downloads>,
    ids: Vec<String>,
) -> Result<BatchResult, ErrorCode> {
    on_manager(&downloads, move |m| m.batch(&ids, Manager::pause)).await?
}

#[tauri::command]
pub async fn resume_downloads(
    downloads: State<'_, Downloads>,
    ids: Vec<String>,
) -> Result<BatchResult, ErrorCode> {
    on_manager(&downloads, move |m| m.batch(&ids, Manager::resume)).await?
}

#[tauri::command]
pub async fn cancel_downloads(
    downloads: State<'_, Downloads>,
    ids: Vec<String>,
) -> Result<BatchResult, ErrorCode> {
    on_manager(&downloads, move |m| m.batch(&ids, Manager::cancel)).await?
}

#[tauri::command]
pub async fn retry_downloads(
    downloads: State<'_, Downloads>,
    ids: Vec<String>,
) -> Result<BatchResult, ErrorCode> {
    on_manager(&downloads, move |m| m.batch(&ids, Manager::retry)).await?
}

#[tauri::command]
pub async fn retry_failed(downloads: State<'_, Downloads>) -> Result<(), ErrorCode> {
    on_manager(&downloads, Manager::retry_failed).await?
}

#[tauri::command]
pub async fn remove_downloads(
    downloads: State<'_, Downloads>,
    ids: Vec<String>,
    delete_files: bool,
) -> Result<BatchResult, ErrorCode> {
    on_manager(&downloads, move |m| m.remove_many(&ids, delete_files)).await?
}

#[tauri::command]
pub async fn pause_all(downloads: State<'_, Downloads>) -> Result<(), ErrorCode> {
    on_manager(&downloads, Manager::pause_all).await?
}

#[tauri::command]
pub async fn resume_all(downloads: State<'_, Downloads>) -> Result<(), ErrorCode> {
    on_manager(&downloads, Manager::resume_all).await?
}

#[tauri::command]
pub async fn clear_completed(downloads: State<'_, Downloads>) -> Result<usize, ErrorCode> {
    on_manager(&downloads, Manager::clear_completed).await?
}

/// Gives a download that came back after a restart without its login, custom headers or SSH key
/// those again (#59). The core checks them as when the download was added; the window then
/// resumes or retries it.
#[tauri::command]
pub async fn set_download_login(
    downloads: State<'_, Downloads>,
    id: String,
    login: SensitiveOptions,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| m.set_login(&id, login)).await?
}

#[tauri::command]
pub async fn move_download(
    downloads: State<'_, Downloads>,
    id: String,
    direction: MoveDirection,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| m.move_download(&id, direction)).await?
}

/// Gives a waiting download its own start time, local `YYYY-MM-DDTHH:MM`, or takes it away with
/// `null` (#350). The time is parsed here, at the boundary: any other form is refused.
#[tauri::command]
pub async fn set_start_at(
    downloads: State<'_, Downloads>,
    id: String,
    start_at: Option<velocity_core::queue::LocalTime>,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| {
        m.set_start_at(&id, start_at.map(|t| t.0))
    })
    .await?
}

#[tauri::command]
pub async fn set_download_connections(
    downloads: State<'_, Downloads>,
    id: String,
    connections: u32,
) -> Result<u32, ErrorCode> {
    on_manager(&downloads, move |m| {
        m.set_download_connections(&id, connections)
    })
    .await?
}

#[tauri::command]
pub async fn set_download_speed_limit(
    downloads: State<'_, Downloads>,
    id: String,
    kib: u64,
) -> Result<(), ErrorCode> {
    let limits = Limits::from_kib(kib)?;
    on_manager(&downloads, move |m| m.set_download_limits(&id, limits)).await?
}

/// "Restart transfer engine": returns the health after asking.
#[tauri::command]
pub async fn restart_engine(downloads: State<'_, Downloads>) -> Result<EngineHealth, ErrorCode> {
    on_manager(&downloads, |m| {
        m.restart_engine()?;
        Ok(m.engine_health())
    })
    .await?
}

/// Downloads exactly `files` of a torrent, by index (V1's `start_torrent_files` and
/// `change_torrent_files`); with `delete_dropped`, deletes the torrent's own files no longer
/// chosen (#63). Returns the files kept, with why.
#[tauri::command]
pub async fn choose_torrent_files(
    downloads: State<'_, Downloads>,
    id: String,
    files: Vec<u32>,
    delete_dropped: bool,
) -> Result<Vec<KeptFile>, ErrorCode> {
    if files.len() > velocity_core::manager::MAX_BATCH {
        return Err(ErrorCode::InvalidInput);
    }
    on_manager(&downloads, move |m| {
        m.change_files(&id, files, delete_dropped)
    })
    .await?
}

/// A torrent's seeding policy, upload limit, files and the files chosen (#63).
#[tauri::command]
pub async fn get_torrent_details(
    downloads: State<'_, Downloads>,
    id: String,
) -> Result<TorrentDetails, ErrorCode> {
    on_manager(&downloads, move |m| m.torrent_details(&id)).await?
}

/// What adding the `.torrent` file at `path` would add (V1's `inspect_torrent_file`, #63).
#[tauri::command]
pub async fn preview_torrent_file(
    downloads: State<'_, Downloads>,
    path: String,
) -> Result<TorrentPreview, ErrorCode> {
    on_manager(&downloads, move |m| m.preview_torrent(Path::new(&path))).await?
}

/// A torrent's trackers, with passkeys redacted (#63).
#[tauri::command]
pub async fn get_torrent_trackers(
    downloads: State<'_, Downloads>,
    id: String,
) -> Result<Vec<TrackerStatus>, ErrorCode> {
    on_manager(&downloads, move |m| m.torrent_trackers(&id)).await?
}

/// A torrent's connected peers (#63).
#[tauri::command]
pub async fn get_torrent_peers(
    downloads: State<'_, Downloads>,
    id: String,
) -> Result<Vec<PeerStatus>, ErrorCode> {
    on_manager(&downloads, move |m| m.torrent_peers(&id)).await?
}

/// Announces a torrent to its trackers now (V1's `reannounce`, #63).
#[tauri::command]
pub async fn reannounce_torrent(
    downloads: State<'_, Downloads>,
    id: String,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| m.reannounce(&id)).await?
}

/// Sets a torrent's upload limit in KiB/s; 0 for none (V1's `set_upload_limit`, #63).
#[tauri::command]
pub async fn set_torrent_upload_limit(
    downloads: State<'_, Downloads>,
    id: String,
    kib: u64,
) -> Result<(), ErrorCode> {
    let bps = kib.checked_mul(1024).ok_or(ErrorCode::InvalidInput)?;
    on_manager(&downloads, move |m| m.set_upload_limit(&id, bps)).await?
}

/// Downloads a torrent's pieces in order, or not, and its files' first and last pieces first, or
/// not (#470), while it runs and after a restart.
#[tauri::command]
pub async fn set_torrent_order(
    downloads: State<'_, Downloads>,
    id: String,
    in_order: bool,
    ends_first: bool,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| {
        m.set_torrent_order(&id, in_order, ends_first)
    })
    .await?
}

/// Sets when a torrent stops seeding; `{"mode":"never"}` stops it now (V1's `stop_seeding`).
#[tauri::command]
pub async fn set_torrent_seeding(
    downloads: State<'_, Downloads>,
    id: String,
    seeding: SeedPolicy,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| m.set_seeding(&id, seeding)).await?
}

/// Starts a new torrent helper in place of the running one; returns its health after asking.
#[tauri::command]
pub async fn restart_torrent_helper(
    downloads: State<'_, Downloads>,
) -> Result<EngineHealth, ErrorCode> {
    on_manager(&downloads, |m| {
        m.restart_torrent_helper()?;
        Ok(m.torrent_helper_health())
    })
    .await?
}

/// A page of the history, newest first (V1's `get_history`, #32).
#[tauri::command]
pub async fn get_history(
    downloads: State<'_, Downloads>,
    query: HistoryQuery,
) -> Result<HistoryPage, ErrorCode> {
    on_manager(&downloads, move |m| m.history(&query)).await?
}

/// The ids of every history entry `query` matches, whatever its page; at most 10,000 (#600).
#[tauri::command]
pub async fn history_ids(
    downloads: State<'_, Downloads>,
    query: HistoryQuery,
) -> Result<Vec<String>, ErrorCode> {
    on_manager(&downloads, move |m| m.history_ids(&query)).await?
}

/// Clears the history; returns how many entries left it. Files are never touched (#32).
#[tauri::command]
pub async fn clear_history(downloads: State<'_, Downloads>) -> Result<usize, ErrorCode> {
    on_manager(&downloads, |m| m.clear_history()).await?
}

/// Takes finished downloads out of the history (V1's `delete_history_entries`, #32).
#[tauri::command]
pub async fn delete_history_entries(
    downloads: State<'_, Downloads>,
    ids: Vec<String>,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| m.delete_history(&ids)).await?
}

/// How long the history keeps entries (#32); #30's Settings screen shows them.
#[tauri::command]
pub async fn get_storage_settings(
    downloads: State<'_, Downloads>,
) -> Result<StorageSettings, ErrorCode> {
    on_manager(&downloads, |m| m.settings_section::<StorageSettings>()).await?
}

/// Saves the history's retention, as checked, and applies it at once (#32).
#[tauri::command]
pub async fn set_storage_settings(
    downloads: State<'_, Downloads>,
    settings: StorageSettings,
) -> Result<StorageSettings, ErrorCode> {
    on_manager(&downloads, move |m| {
        m.set_storage_settings(&settings, velocity_core::manager::now_ms())
    })
    .await?
}

/// Saves a download's login, custom headers and SSH key in the system keychain, at the user's
/// request (#70): after a restart they come back from there instead of being asked for again.
#[tauri::command]
pub async fn remember_login(downloads: State<'_, Downloads>, id: String) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| m.remember_login(&id)).await?
}

/// Gives a failed or paused download a new link for the same file (#466): the manager checks it
/// as an added link, and the download continues from where it stopped.
#[tauri::command]
pub async fn use_new_link(
    downloads: State<'_, Downloads>,
    id: String,
    link: String,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| {
        m.use_new_link(&id, &link, velocity_core::manager::now_ms())
    })
    .await?
}

/// The mirrors a link's project lists (#324): fetched now, only because the user asked (PO
/// decision on #324), waiting at most `MIRROR_LIST_WAIT` off the manager's thread.
#[tauri::command]
pub async fn find_mirrors(
    downloads: State<'_, Downloads>,
    link: String,
) -> Result<Vec<velocity_core::mirrors::MirrorCandidate>, ErrorCode> {
    let service = Arc::clone(&downloads);
    tauri::async_runtime::spawn_blocking(move || {
        service.find_mirrors(link, velocity_core::manager::MIRROR_LIST_WAIT)
    })
    .await
    .map_err(|_| ErrorCode::Internal)?
}

/// A download's mirrors: the chosen ones, the announced ones, and whether a project lists more
/// (#324).
#[tauri::command]
pub async fn download_mirrors(
    downloads: State<'_, Downloads>,
    id: String,
) -> Result<velocity_core::manager::DownloadMirrors, ErrorCode> {
    on_manager(&downloads, move |m| m.mirrors(&id)).await?
}

/// Makes the user's choice a download's mirrors (#324); the manager checks each.
#[tauri::command]
pub async fn set_mirrors(
    downloads: State<'_, Downloads>,
    id: String,
    mirrors: Vec<String>,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| m.set_mirrors(&id, &mirrors)).await?
}

/// Saves a torrent's trackers in the system keychain, at the user's request (#472, ADR-0021):
/// after a restart a private torrent gets its passkey trackers back.
#[tauri::command]
pub async fn remember_trackers(
    downloads: State<'_, Downloads>,
    id: String,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| m.remember_trackers(&id)).await?
}

/// Deletes a torrent's remembered trackers from the keychain (#472).
#[tauri::command]
pub async fn forget_trackers(downloads: State<'_, Downloads>, id: String) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| m.forget_trackers(&id)).await?
}

/// Trusts the SFTP host key the user confirmed (#53); the UI then retries the download.
#[tauri::command]
pub async fn trust_host_key(
    downloads: State<'_, Downloads>,
    host: String,
    port: u16,
    fingerprint: String,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| {
        m.trust_host_key(&host, port, &fingerprint)
    })
    .await?
}

/// Allows what a download stopped at for the user's confirmation, and retries it (#67): a
/// redirect from https to http, or a link from the browser to a local address (ADR-0006).
#[tauri::command]
pub async fn allow_download(
    downloads: State<'_, Downloads>,
    id: String,
    kind: ConfirmKind,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| m.allow_download(&id, kind)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #345 (PO decision): the window's old autofill entries are cleared on the first start of
    /// this version, once. A clear that fails is tried again on the next start.
    #[test]
    fn the_windows_old_data_is_cleared_once() {
        let db = Database::open_in_memory().unwrap();
        let mut clears = 0;
        clear_window_data_once(&db, || {
            clears += 1;
            Err("the window isn't there".to_owned())
        });
        assert_eq!(clears, 1);
        clear_window_data_once(&db, || {
            clears += 1;
            Ok(())
        });
        assert_eq!(clears, 2, "the failed clear was tried again");
        clear_window_data_once(&db, || {
            clears += 1;
            Ok(())
        });
        assert_eq!(clears, 2, "once it worked, never again");
        let upkeep: UpkeepSettings = db.section().unwrap();
        assert!(upkeep.window_data_cleared);
    }

    #[test]
    fn the_engines_are_looked_for_beside_the_app() {
        let app = Path::new("/apps/velocity/velocity-download-manager-v2");
        for name in ["velocity-transfer", "velocity-torrent"] {
            let expected = format!("/apps/velocity/{name}{}", std::env::consts::EXE_SUFFIX);
            assert_eq!(program_beside(app, name), PathBuf::from(expected));
        }
    }
}
