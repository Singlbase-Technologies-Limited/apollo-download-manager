//! The window around the downloads (#29): its settings, the first-run setup, the folder chooser,
//! closing to the tray, quitting with downloads active, and desktop notifications. Commands stay
//! thin: the manager checks every value.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
#[cfg(not(windows))]
use tauri_plugin_notification::NotificationExt;
use velocity_core::app_settings::{
    AppearanceSettings, GeneralSettings, NotificationSettings, ShellSettings,
};
use velocity_core::destination::check_folder;
use velocity_core::domain::{DownloadsSnapshot, ErrorCode};
use velocity_core::manager::now_ms;
use velocity_core::notices::{active_downloads, notices, NoticeBatch};
use velocity_core::power::{wants_awake, FinishAction, Power, SystemPower};
use velocity_core::settings::Settings;
use velocity_core::torrent_engine::NetworkStatus;

use crate::downloads::{on_manager, Downloads};
use crate::tray;

/// The event the window is sent when quitting would stop active downloads: it asks the user,
/// then calls `quit_app`.
pub const QUIT_REQUESTED_EVENT: &str = "quit-requested";

/// How long notifications wait for others to join them (#541): downloads finishing within it share
/// one desktop notification. Windows keeps a few handles for every notification shown, and never
/// gives them back.
const NOTICE_WINDOW: Duration = Duration::from_secs(3);

/// What `quit-requested` carries.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuitRequest {
    /// The downloads quitting would stop.
    pub active: usize,
}

/// What the shell keeps between snapshots and window events.
#[derive(Default)]
pub struct ShellState {
    /// Read when the app starts, and changed by the Settings screen (#30).
    pub general: Mutex<GeneralSettings>,
    pub notifications: Mutex<NotificationSettings>,
    /// Downloads moving data now, from the last snapshot.
    active: AtomicUsize,
    /// Whether the tray icon exists: without one, closing quits and the app never starts hidden.
    pub tray: AtomicBool,
    /// The computer's power (#467): kept awake while downloads are active.
    power: Mutex<SystemPower>,
    /// The keep-awake request failed: logged once, not at every snapshot.
    power_failed: AtomicBool,
    /// Notifications waiting to be shown together (#541).
    notice_batch: Mutex<NoticeBatch>,
}

impl ShellState {
    pub fn general(&self) -> GeneralSettings {
        self.general.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn notifications(&self) -> NotificationSettings {
        self.notifications
            .lock()
            .map(|n| n.clone())
            .unwrap_or_default()
    }

    pub fn has_tray(&self) -> bool {
        self.tray.load(Ordering::Relaxed)
    }

    /// Takes in a new snapshot of the downloads: the active count, the tray's tooltip, and the
    /// notifications for the changes since `before`, shown together a few seconds after the first
    /// (none for the first snapshot, which is what was already there).
    pub fn observe(
        &self,
        app: &AppHandle,
        before: Option<&DownloadsSnapshot>,
        after: &DownloadsSnapshot,
    ) {
        let active = active_downloads(after);
        self.active.store(active, Ordering::Relaxed);
        self.keep_awake(wants_awake(self.general().keep_awake, active));
        if self.has_tray() {
            tray::show_activity(app, after);
        }
        let Some(before) = before else { return };
        let new = notices(before, after, &self.notifications());
        let starts_batch = self
            .notice_batch
            .lock()
            .map(|mut batch| batch.push(new))
            .unwrap_or(false);
        if starts_batch {
            let app = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(NOTICE_WINDOW);
                app.state::<ShellState>().show_notices(&app);
            });
        }
    }

    /// Shows the waiting notifications, grouped, and starts a new batch.
    fn show_notices(&self, app: &AppHandle) {
        let Ok(waiting) = self.notice_batch.lock().map(|mut batch| batch.take()) else {
            return;
        };
        for notice in waiting {
            show_notice(app, &notice.title, &notice.body);
        }
    }
}

/// Shows one desktop notification. A desktop without a notification service still runs every
/// download, so a failure is only logged.
#[cfg(not(windows))]
fn show_notice(app: &AppHandle, title: &str, body: &str) {
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        tracing::debug!("a notification wasn't shown: {e}");
    }
}

/// Shows one Windows notification as tauri-plugin-notification 2.7.0 does (through notify-rust
/// 4.18.2: silent, short, the body on the second line, the app's identifier once installed), but
/// without the Activated and Dismissed handlers notify-rust always adds: each of those keeps about
/// 3 handles in the app for good, and the app never listens to them (#541).
#[cfg(windows)]
fn show_notice(app: &AppHandle, title: &str, body: &str) {
    use tauri_winrt_notification::{Duration, Toast};
    let toast = Toast::new(&windows_app_id(app))
        .title(title)
        .text1("")
        .text2(body)
        .sound(None)
        .duration(Duration::Short);
    if let Err(e) = toast.show() {
        tracing::debug!("a notification wasn't shown: {e:?}");
    }
}

/// The plugin's choice: the app's identifier once installed, PowerShell's in a build run from
/// `target`, where the identifier isn't registered with Windows.
#[cfg(windows)]
fn windows_app_id(app: &AppHandle) -> String {
    let from_target = tauri::utils::platform::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.to_path_buf()))
        .is_some_and(|dir| dir.ends_with("target/debug") || dir.ends_with("target/release"));
    if from_target {
        tauri_winrt_notification::Toast::POWERSHELL_APP_ID.to_owned()
    } else {
        app.config().identifier.clone()
    }
}

impl ShellState {
    /// Holds or releases the request that keeps the computer awake (#467). A failure (no logind,
    /// say) is logged once; downloads run on either way.
    fn keep_awake(&self, on: bool) {
        let Ok(mut power) = self.power.lock() else {
            return;
        };
        match power.keep_awake(on) {
            Ok(()) => self.power_failed.store(false, Ordering::Relaxed),
            Err(code) => {
                if !self.power_failed.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "the computer can't be kept awake while downloading: {}",
                        code.user_message()
                    );
                }
            }
        }
    }
}

/// Sleeps or shuts down the computer once the downloads finished, after the window's countdown
/// (#467). The keep-awake request is released first, so it can't hold the system up.
#[tauri::command]
pub async fn finish_downloads(
    shell: State<'_, ShellState>,
    action: FinishAction,
) -> Result<(), ErrorCode> {
    let mut power = shell.power.lock().map_err(|_| ErrorCode::Internal)?;
    power.keep_awake(false)?;
    tracing::info!("downloads finished: {action:?}, as the user chose");
    power.finish(action)
}

/// Shows the window, from the tray or a second launch.
pub fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Quits, or, when downloads are active and the user wants to be asked, shows the window and
/// asks it to confirm (V1's confirm exit).
pub fn request_quit(app: &AppHandle) {
    let shell = app.state::<ShellState>();
    let active = shell.active.load(Ordering::Relaxed);
    if active == 0 || !shell.general().confirm_exit_with_active {
        app.exit(0);
        return;
    }
    show_main_window(app);
    if app
        .emit(QUIT_REQUESTED_EVENT, QuitRequest { active })
        .is_err()
    {
        // No window to ask: quitting can't be confirmed, so it goes ahead as asked.
        app.exit(0);
    }
}

/// What closing the window does: hide it in the tray, or quit.
pub fn on_close_requested(app: &AppHandle) {
    let shell = app.state::<ShellState>();
    if shell.has_tray() && shell.general().close_to_tray {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.hide();
        }
    } else {
        request_quit(app);
    }
}

#[tauri::command]
pub async fn get_shell_settings(
    downloads: State<'_, Downloads>,
) -> Result<ShellSettings, ErrorCode> {
    on_manager(&downloads, |m| m.shell_settings()).await?
}

#[tauri::command]
pub async fn set_appearance(
    downloads: State<'_, Downloads>,
    appearance: AppearanceSettings,
) -> Result<AppearanceSettings, ErrorCode> {
    on_manager(&downloads, move |m| m.set_appearance(&appearance, now_ms())).await?
}

/// Every setting the Settings screen edits (#30).
#[tauri::command]
pub async fn get_settings(downloads: State<'_, Downloads>) -> Result<Settings, ErrorCode> {
    on_manager(&downloads, |m| m.settings()).await?
}

/// Checks, saves and applies the settings (#30); closing and notifications follow at once.
#[tauri::command]
pub async fn set_settings(
    app: AppHandle,
    downloads: State<'_, Downloads>,
    settings: Settings,
) -> Result<Settings, ErrorCode> {
    let saved = on_manager(&downloads, move |m| m.set_settings(&settings, now_ms())).await??;
    follow(&app, &saved);
    Ok(saved)
}

/// Whether the proxy has a password, typed this session or remembered (#192). The password itself
/// never goes to the window.
#[tauri::command]
pub async fn get_proxy_password_set(downloads: State<'_, Downloads>) -> Result<bool, ErrorCode> {
    on_manager(&downloads, |m| m.proxy_password_set()).await
}

/// Sets the proxy's password, or clears it with `null` (#192): checked in the core, held in
/// memory, and kept in the system keychain when the Proxy settings ask to remember it.
#[tauri::command]
pub async fn set_proxy_password(
    downloads: State<'_, Downloads>,
    password: Option<String>,
) -> Result<(), ErrorCode> {
    on_manager(&downloads, move |m| m.set_proxy_password(password)).await?
}

/// Back to the defaults, keeping the download folder (#30, V1's `reset_settings`).
#[tauri::command]
pub async fn reset_settings(
    app: AppHandle,
    downloads: State<'_, Downloads>,
) -> Result<Settings, ErrorCode> {
    let saved = on_manager(&downloads, |m| m.reset_settings(now_ms())).await??;
    follow(&app, &saved);
    Ok(saved)
}

/// Forgets what the engine learned about servers (#325).
#[tauri::command]
pub async fn forget_learned_servers(downloads: State<'_, Downloads>) -> Result<(), ErrorCode> {
    on_manager(&downloads, |m| m.forget_learned_servers()).await?
}

/// The torrent helper's listening port and port mapping (#30).
#[tauri::command]
pub async fn get_torrent_network(
    downloads: State<'_, Downloads>,
) -> Result<NetworkStatus, ErrorCode> {
    on_manager(&downloads, |m| m.torrent_network()).await?
}

/// This computer's network adapters, to bind torrents to one (#471): read from the system on a
/// blocking thread, nothing else.
#[tauri::command]
pub async fn list_network_adapters(
) -> Result<Vec<velocity_core::adapters::NetworkAdapter>, ErrorCode> {
    tauri::async_runtime::spawn_blocking(velocity_core::adapters::network_adapters)
        .await
        .map_err(|_| ErrorCode::Internal)?
}

/// What closing and notifications do, from the settings just saved.
fn follow(app: &AppHandle, settings: &Settings) {
    let shell = app.state::<ShellState>();
    if let Ok(mut general) = shell.general.lock() {
        *general = settings.general.clone();
    }
    if let Ok(mut notifications) = shell.notifications.lock() {
        *notifications = settings.notifications.clone();
    };
}

/// Finishes the first-run setup with the folder the user chose for downloads.
#[tauri::command]
pub async fn complete_onboarding(
    downloads: State<'_, Downloads>,
    directory: String,
) -> Result<ShellSettings, ErrorCode> {
    on_manager(&downloads, move |m| {
        m.complete_onboarding(&directory, now_ms())
    })
    .await?
}

/// Saves the tips' state (#460).
#[tauri::command]
pub async fn set_tips(
    downloads: State<'_, Downloads>,
    tips: velocity_core::app_settings::TipsSettings,
) -> Result<ShellSettings, ErrorCode> {
    on_manager(&downloads, move |m| m.set_tips(&tips, now_ms())).await?
}

/// Whether this desktop has a tray icon the window can close to (#460: the close-to-tray tip).
#[tauri::command]
pub fn has_tray(shell: State<'_, ShellState>) -> bool {
    shell.has_tray()
}

/// Saves that the guide after Get started was gone through or skipped (#463).
#[tauri::command]
pub async fn set_guide_state(
    downloads: State<'_, Downloads>,
    state: velocity_core::app_settings::GuideState,
) -> Result<ShellSettings, ErrorCode> {
    on_manager(&downloads, move |m| m.set_guide_state(state, now_ms())).await?
}

/// Asks the user for a folder with the system's chooser, starting in `initial` when it is a
/// valid folder. `null` when they cancel.
#[tauri::command]
pub async fn choose_directory(
    app: AppHandle,
    initial: Option<String>,
) -> Result<Option<String>, ErrorCode> {
    let mut dialog = app.dialog().file().set_title("Choose a download folder");
    if let Some(start) = initial.as_deref().and_then(|i| check_folder(i.trim()).ok()) {
        dialog = dialog.set_directory(start);
    }
    // The chooser waits for the user: off the command runtime's threads.
    let picked = tauri::async_runtime::spawn_blocking(move || dialog.blocking_pick_folder())
        .await
        .map_err(|_| ErrorCode::Internal)?;
    picked
        .map(|p| {
            p.into_path()
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|_| ErrorCode::InvalidPath)
        })
        .transpose()
}

/// Quits after the user confirmed it in the window.
#[tauri::command]
pub fn quit_app(app: AppHandle) {
    app.exit(0);
}
