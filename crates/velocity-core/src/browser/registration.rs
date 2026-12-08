//! Registering the native host with each browser, for this user only (#65), ported from V1's
//! `native_registration.rs` with V2's host name (ADR-0003). Chromium browsers let only the
//! extension IDs in `allowed_origins` start the host, and Firefox only those in
//! `allowed_extensions`; both lists come from `branding.json`. The places follow each browser's
//! documentation:
//!
//! - Chrome: <https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging#native-messaging-host-location>
//! - Edge: <https://learn.microsoft.com/microsoft-edge/extensions/developer-guide/native-messaging>
//! - Firefox: <https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Native_manifests#manifest_location>
//!
//! **V1 is never touched:** every file and registry key is named after V2's host, which differs
//! from V1's, and unregistering removes a manifest only when it names V2's host.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::detect::{Finder, Found};
use crate::branding::branding;
use crate::domain::ErrorCode;
use crate::paths::Paths;

/// The browsers the host can be registered with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Browser {
    Chrome,
    Chromium,
    Edge,
    Brave,
    Firefox,
}

impl Browser {
    pub const ALL: [Browser; 5] = [
        Browser::Chrome,
        Browser::Chromium,
        Browser::Edge,
        Browser::Brave,
        Browser::Firefox,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Chromium => "chromium",
            Self::Edge => "edge",
            Self::Brave => "brave",
            Self::Firefox => "firefox",
        }
    }

    /// Where the browser looks for hosts in the registry, under `HKEY_CURRENT_USER\Software`.
    /// The Windows uninstaller removes V2's key there too (#81).
    /// The extension's store page for this browser, once published (#240): Chromium and Brave use
    /// the Chrome Web Store.
    pub fn store_url(self) -> Option<&'static str> {
        let s = &branding().extension_store_urls;
        match self {
            Self::Chrome | Self::Chromium | Self::Brave => s.chrome.as_deref(),
            Self::Edge => s.edge.as_deref(),
            Self::Firefox => s.firefox.as_deref(),
        }
    }

    pub fn registry_path(self) -> &'static str {
        match self {
            Self::Chrome => r"Google\Chrome\NativeMessagingHosts",
            Self::Chromium => r"Chromium\NativeMessagingHosts",
            Self::Edge => r"Microsoft\Edge\NativeMessagingHosts",
            Self::Brave => r"BraveSoftware\Brave-Browser\NativeMessagingHosts",
            Self::Firefox => r"Mozilla\NativeMessagingHosts",
        }
    }
}

/// Whether the host is registered with a browser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Registration {
    pub browser: Browser,
    /// V2's manifest is there (and, on Windows, the registry points to it).
    pub registered: bool,
    /// Where V2's manifest goes for this browser.
    pub manifest_path: String,
    /// The registered manifest starts this build's host; false when it names another copy, such
    /// as one moved or reinstalled since, which registering again fixes.
    pub host_matches: bool,
    /// The browser installed here, or `None` (#241). The screen lists a browser that is found or
    /// still registered.
    pub found: Option<Found>,
    /// The extension's store page for this browser, or `None` until it is published (#240).
    pub store_url: Option<String>,
}

/// What the Settings screen's Browser section shows (#65): the host, V2's names, and where the
/// host is registered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserIntegration {
    /// The native host beside the app, or `None` when it isn't there, which leaves nothing to
    /// register.
    pub host_path: Option<String>,
    pub native_host_name: String,
    pub chrome_extension_ids: Vec<String>,
    pub firefox_extension_id: String,
    pub registrations: Vec<Registration>,
}

impl BrowserIntegration {
    /// The integration as `locations` show it, with the host at `host` and the browsers `finder`
    /// finds.
    pub fn of(locations: &Locations, host: Option<&Path>, finder: &Finder) -> Self {
        let b = branding();
        Self {
            host_path: host.map(|h| h.to_string_lossy().into_owned()),
            native_host_name: b.app_native_host_name().to_owned(),
            chrome_extension_ids: b.chrome_extension_ids.clone(),
            firefox_extension_id: b.firefox_extension_id.clone(),
            registrations: locations
                .status(host)
                .into_iter()
                .map(|r| Registration {
                    found: finder.find(r.browser),
                    store_url: r.browser.store_url().map(str::to_owned),
                    ..r
                })
                .collect(),
        }
    }

    /// A fixed example for the contract fixtures: registered with Chrome only.
    pub fn sample() -> Self {
        let b = branding();
        Self {
            host_path: Some("/opt/velocity/velocity-native-host-v2".to_owned()),
            native_host_name: b.native_host_name.clone(),
            chrome_extension_ids: b.chrome_extension_ids.clone(),
            firefox_extension_id: b.firefox_extension_id.clone(),
            registrations: Browser::ALL
                .iter()
                .map(|&browser| Registration {
                    browser,
                    registered: browser == Browser::Chrome,
                    manifest_path: format!(
                        "/home/user/.config/{}/NativeMessagingHosts/{}.json",
                        browser.key(),
                        b.native_host_name
                    ),
                    host_matches: browser == Browser::Chrome,
                    found: (browser == Browser::Chrome).then(|| Found {
                        program: "/usr/bin/google-chrome-stable".to_owned(),
                        sandboxed: false,
                    }),
                    store_url: None,
                })
                .collect(),
        }
    }
}

/// The manifest that lets `browser` start the host at `host`.
pub fn manifest(browser: Browser, host: &Path) -> Value {
    let b = branding();
    let mut m = json!({
        "name": b.app_native_host_name(),
        "description": format!("{} browser integration", b.app_product_name()),
        "path": host.to_string_lossy(),
        "type": "stdio",
    });
    if browser == Browser::Firefox {
        m["allowed_extensions"] = json!([b.firefox_extension_id]);
    } else {
        m["allowed_origins"] = json!(chrome_origins());
    }
    m
}

/// The origins of V2's Chrome extension: `chrome-extension://<id>/`.
pub fn chrome_origins() -> Vec<String> {
    branding()
        .chrome_extension_ids
        .iter()
        .map(|id| format!("chrome-extension://{id}/"))
        .collect()
}

/// Where this user's browsers look for native hosts. Tests point it at a folder and a registry
/// key of their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locations {
    /// The home folder: Firefox's manifests on Linux, and the macOS ones.
    home: PathBuf,
    /// The configuration folder (`$XDG_CONFIG_HOME`): the Chromium browsers' on Linux.
    config: PathBuf,
    /// V2's data folder: the manifests on Windows, which the registry points to.
    data_dir: PathBuf,
    /// The registry key the browsers' keys are under, below `HKEY_CURRENT_USER`: `Software`.
    #[cfg_attr(not(windows), allow(dead_code))]
    registry_root: String,
}

impl Locations {
    /// This user's.
    pub fn for_user(paths: &Paths) -> Result<Self, ErrorCode> {
        let home = dirs::home_dir().ok_or(ErrorCode::Unsupported)?;
        let config = dirs::config_dir().unwrap_or_else(|| home.join(".config"));
        Ok(Self::new(
            home,
            config,
            paths.data_dir().to_owned(),
            "Software",
        ))
    }

    /// Explicit ones, for tests.
    pub fn new(home: PathBuf, config: PathBuf, data_dir: PathBuf, registry_root: &str) -> Self {
        Self {
            home,
            config,
            data_dir,
            registry_root: registry_root.to_owned(),
        }
    }

    /// The folder `browser` reads manifests from (Linux and macOS), or V2's own (Windows).
    fn manifest_dir(&self, browser: Browser) -> PathBuf {
        if cfg!(windows) {
            return self.data_dir.join("native-messaging");
        }
        if cfg!(target_os = "macos") {
            let base = self.home.join("Library/Application Support");
            return base.join(match browser {
                Browser::Chrome => "Google/Chrome/NativeMessagingHosts",
                Browser::Chromium => "Chromium/NativeMessagingHosts",
                Browser::Edge => "Microsoft Edge/NativeMessagingHosts",
                Browser::Brave => "BraveSoftware/Brave-Browser/NativeMessagingHosts",
                Browser::Firefox => "Mozilla/NativeMessagingHosts",
            });
        }
        match browser {
            Browser::Firefox => self.home.join(".mozilla/native-messaging-hosts"),
            Browser::Chrome => self.config.join("google-chrome/NativeMessagingHosts"),
            Browser::Chromium => self.config.join("chromium/NativeMessagingHosts"),
            Browser::Edge => self.config.join("microsoft-edge/NativeMessagingHosts"),
            Browser::Brave => self
                .config
                .join("BraveSoftware/Brave-Browser/NativeMessagingHosts"),
        }
    }

    /// Where V2's manifest for `browser` goes. On Windows each browser gets its own file, since
    /// they all live in V2's folder.
    pub fn manifest_path(&self, browser: Browser) -> PathBuf {
        let name = branding().app_native_host_name();
        let file = if cfg!(windows) {
            format!("{name}.{}.json", browser.key())
        } else {
            format!("{name}.json")
        };
        self.manifest_dir(browser).join(file)
    }

    /// V2's registry key for `browser`, below `HKEY_CURRENT_USER`.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn registry_key(&self, browser: Browser) -> String {
        format!(
            r"{}\{}\{}",
            self.registry_root,
            browser.registry_path(),
            branding().app_native_host_name()
        )
    }

    /// Registers the host at `host` with `browser`, for this user. `NotFound` when `host` isn't
    /// an absolute path to a file; `Io` when the manifest or the registry can't be written.
    pub fn register(&self, browser: Browser, host: &Path) -> Result<(), ErrorCode> {
        if !host.is_absolute() || !host.is_file() {
            return Err(ErrorCode::NotFound);
        }
        let path = self.manifest_path(browser);
        let dir = path.parent().ok_or(ErrorCode::InvalidPath)?;
        std::fs::create_dir_all(dir).map_err(|_| ErrorCode::Io)?;
        let body =
            serde_json::to_vec_pretty(&manifest(browser, host)).map_err(|_| ErrorCode::Internal)?;
        // Written beside it and renamed into place: a reader never sees half of it, and a link
        // already there is replaced, never followed.
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, body).map_err(|_| ErrorCode::Io)?;
        std::fs::rename(&temp, &path).map_err(|_| ErrorCode::Io)?;
        #[cfg(windows)]
        registry::set_default(&self.registry_key(browser), &path.to_string_lossy())?;
        Ok(())
    }

    /// Unregisters the host from `browser`: removes V2's registry key and V2's manifest, and
    /// nothing else. A file in the manifest's place that doesn't name V2's host, or isn't a plain
    /// file, is left alone.
    pub fn unregister(&self, browser: Browser) -> Result<(), ErrorCode> {
        #[cfg(windows)]
        registry::delete(&self.registry_key(browser))?;
        let path = self.manifest_path(browser);
        if self.manifest(browser).is_some() {
            std::fs::remove_file(&path).map_err(|_| ErrorCode::Io)?;
        }
        Ok(())
    }

    /// V2's manifest for `browser`: a plain file there that names V2's host.
    fn manifest(&self, browser: Browser) -> Option<Value> {
        let path = self.manifest_path(browser);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let value: Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
        (value["name"].as_str() == Some(branding().app_native_host_name())).then_some(value)
    }

    /// Points V2's registrations whose host no longer exists at `host`, and rewrites those of
    /// `host` that allow other extension IDs than this build's; returns the browsers it
    /// re-registered. An install that moved, such as the upgrade from 0.1.x to a new install
    /// folder (#347), would otherwise leave the browsers starting a program that's gone, and an
    /// extension ID that changed for the stores (#240) would leave the published extension
    /// refused. A registration that starts another copy still there is the user's choice and
    /// stays.
    pub fn repair_moved_host(&self, host: &Path) -> Result<Vec<Browser>, ErrorCode> {
        let mut repaired = Vec::new();
        for registration in self.status(Some(host)) {
            if !registration.registered {
                continue;
            }
            let written = self.manifest(registration.browser);
            let stale = if registration.host_matches {
                // This host, but other extension IDs than this build allows (#240).
                let wanted = manifest(registration.browser, host);
                written.is_some_and(|m| {
                    m["allowed_origins"] != wanted["allowed_origins"]
                        || m["allowed_extensions"] != wanted["allowed_extensions"]
                })
            } else {
                // A host that no longer exists, as after the upgrade from 0.1.x (#347).
                written
                    .and_then(|m| m["path"].as_str().map(PathBuf::from))
                    .is_some_and(|old| !old.is_file())
            };
            if stale {
                self.register(registration.browser, host)?;
                repaired.push(registration.browser);
            }
        }
        Ok(repaired)
    }

    /// Whether the host is registered with each browser, and whether as `host`.
    pub fn status(&self, host: Option<&Path>) -> Vec<Registration> {
        Browser::ALL
            .iter()
            .map(|&browser| {
                let path = self.manifest_path(browser);
                let manifest = self.manifest(browser);
                #[cfg(windows)]
                let registered = manifest.is_some()
                    && registry::get_default(&self.registry_key(browser)).as_deref()
                        == Some(&*path.to_string_lossy());
                #[cfg(not(windows))]
                let registered = manifest.is_some();
                let host_matches = registered
                    && host.is_some_and(|h| {
                        manifest.as_ref().and_then(|m| m["path"].as_str())
                            == Some(&*h.to_string_lossy())
                    });
                Registration {
                    browser,
                    registered,
                    manifest_path: path.to_string_lossy().into_owned(),
                    host_matches,
                    found: None,
                    store_url: None,
                }
            })
            .collect()
    }
}

/// `HKEY_CURRENT_USER` string values: a key's default value, which Windows browsers read
/// (`windows-sys`, PO decision on #65), and named values, such as the start-up list's (#321).
#[cfg(windows)]
pub(crate) mod registry {
    use std::ptr;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteKeyW, RegGetValueW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_WRITE,
        REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
    };

    use crate::domain::ErrorCode;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// `name` as a NUL-terminated UTF-16 string, or `None` for the default value.
    fn wide_name(name: Option<&str>) -> Option<Vec<u16>> {
        name.map(wide)
    }

    fn name_ptr(name: &Option<Vec<u16>>) -> *const u16 {
        name.as_ref().map_or(ptr::null(), |n| n.as_ptr())
    }

    /// Creates `key` if needed and sets its default value to `value`.
    pub(crate) fn set_default(key: &str, value: &str) -> Result<(), ErrorCode> {
        set_value(key, None, value)
    }

    /// The default value of `key`, if it exists and is a string.
    pub(crate) fn get_default(key: &str) -> Option<String> {
        get_value(key, None)
    }

    /// Creates `key` if needed and sets its value `name` (`None`: its default value) to `value`.
    pub(crate) fn set_value(key: &str, name: Option<&str>, value: &str) -> Result<(), ErrorCode> {
        let (key, name, value) = (wide(key), wide_name(name), wide(value));
        let mut handle: HKEY = ptr::null_mut();
        // SAFETY: `key` is NUL-terminated and outlives the call; `handle` receives a key that is
        // closed below; the other pointers may be null.
        let created = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                ptr::null(),
                &mut handle,
                ptr::null_mut(),
            )
        };
        if created != ERROR_SUCCESS {
            return Err(ErrorCode::Io);
        }
        let bytes = u32::try_from(value.len() * 2).map_err(|_| ErrorCode::InvalidInput)?;
        // SAFETY: `handle` is the open key from above; the name is NUL-terminated or null (the
        // default value); `value` is a NUL-terminated UTF-16 string of `bytes` bytes, read during
        // the call.
        let set = unsafe {
            RegSetValueExW(
                handle,
                name_ptr(&name),
                0,
                REG_SZ,
                value.as_ptr().cast(),
                bytes,
            )
        };
        // SAFETY: `handle` is open, and closed only here.
        unsafe { RegCloseKey(handle) };
        if set == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(ErrorCode::Io)
        }
    }

    /// The value `name` of `key` (`None`: its default value), if it exists and is a string.
    pub(crate) fn get_value(key: &str, name: Option<&str>) -> Option<String> {
        get_value_in(HKEY_CURRENT_USER, key, name)
    }

    /// The default value of `key` under `HKEY_LOCAL_MACHINE`, read only: where browsers installed
    /// for every user record their program (#241).
    pub(crate) fn get_machine_default(key: &str) -> Option<String> {
        get_value_in(HKEY_LOCAL_MACHINE, key, None)
    }

    fn get_value_in(root: HKEY, key: &str, name: Option<&str>) -> Option<String> {
        let (key, name) = (wide(key), wide_name(name));
        let mut size = 0u32;
        // SAFETY: `key` is NUL-terminated, the name NUL-terminated or null; a null buffer asks
        // for the size only.
        let sized = unsafe {
            RegGetValueW(
                root,
                key.as_ptr(),
                name_ptr(&name),
                RRF_RT_REG_SZ,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut size,
            )
        };
        if sized != ERROR_SUCCESS {
            return None;
        }
        let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
        // SAFETY: `buffer` holds `size` bytes, and RegGetValueW writes at most that many.
        let read = unsafe {
            RegGetValueW(
                root,
                key.as_ptr(),
                name_ptr(&name),
                RRF_RT_REG_SZ,
                ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if read != ERROR_SUCCESS {
            return None;
        }
        let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        String::from_utf16(&buffer[..end]).ok()
    }

    /// Deletes `key`, which has no subkeys. A key that isn't there is fine.
    pub(crate) fn delete(key: &str) -> Result<(), ErrorCode> {
        let key = wide(key);
        // SAFETY: `key` is NUL-terminated and outlives the call.
        match unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, key.as_ptr()) } {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
            _ => Err(ErrorCode::Io),
        }
    }

    /// Deletes the value `name` of `key`. A value or key that isn't there is fine.
    pub(crate) fn delete_value(key: &str, name: &str) -> Result<(), ErrorCode> {
        let (key, name) = (wide(key), wide(name));
        // SAFETY: both are NUL-terminated and outlive the call.
        match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) } {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
            _ => Err(ErrorCode::Io),
        }
    }

    /// Deletes `key` and everything under it: the tests' own keys only.
    #[cfg(test)]
    pub(crate) fn delete_tree(key: &str) {
        let key = wide(key);
        // SAFETY: `key` is NUL-terminated and outlives the call.
        unsafe {
            windows_sys::Win32::System::Registry::RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr())
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// V1's host name and Firefox ID (V1 `branding.json` at e9d717a8).
    const V1_HOST: &str = "com.velocity.download_manager";

    struct Fixture {
        dir: PathBuf,
        locations: Locations,
        host: PathBuf,
        #[cfg_attr(not(windows), allow(dead_code))]
        registry_root: String,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("v2-reg-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let host = dir.join("velocity-native-host-v2");
            std::fs::write(&host, b"host").unwrap();
            // A key of the test's own, never the browsers' real ones, directly under Software: a
            // parent shared by the tests was deleted by one while another wrote inside it (#556).
            let registry_root = format!(r"Software\VelocityV2Tests-{name}-{}", std::process::id());
            let locations = Locations::new(
                dir.join("home"),
                dir.join("config"),
                dir.join("data"),
                &registry_root,
            );
            Fixture {
                dir,
                locations,
                host,
                registry_root,
            }
        }

        /// V1's manifest for `browser` where V1 puts it, and on Windows V1's registry key.
        fn install_v1(&self, browser: Browser) -> (PathBuf, Vec<u8>) {
            let v2 = self.locations.manifest_path(browser);
            let v1 = v2.with_file_name(
                v2.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .replace(branding().app_native_host_name(), V1_HOST),
            );
            std::fs::create_dir_all(v1.parent().unwrap()).unwrap();
            let body =
                serde_json::to_vec(&json!({"name": V1_HOST, "path": "/v1/host", "type": "stdio"}))
                    .unwrap();
            std::fs::write(&v1, &body).unwrap();
            #[cfg(windows)]
            registry::set_default(&self.v1_key(browser), &v1.to_string_lossy()).unwrap();
            (v1, body)
        }

        #[cfg(windows)]
        fn v1_key(&self, browser: Browser) -> String {
            format!(
                r"{}\{}\{V1_HOST}",
                self.registry_root,
                browser.registry_path()
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
            #[cfg(windows)]
            {
                registry::delete_tree(&self.registry_root);
            }
        }
    }

    #[test]
    fn each_test_has_a_registry_key_with_no_parent_shared_with_another() {
        // Tests run in parallel: a parent key they all shared was deleted by one test's cleanup
        // while another wrote its key inside it, which failed with Io (#556, as #538).
        let (a, b) = (Fixture::new("parent-a"), Fixture::new("parent-b"));
        assert_ne!(a.registry_root, b.registry_root);
        assert_eq!(
            a.registry_root.rsplit_once('\\').map(|(parent, _)| parent),
            Some("Software"),
            "{}",
            a.registry_root
        );
    }

    #[test]
    fn manifests_let_only_v2s_extensions_start_the_host() {
        // The names this build runs as: an installed build wrote the development ones (#315).
        // `--features release-identity` runs this as an installed build does.
        let c = manifest(Browser::Chrome, Path::new("/opt/v/host"));
        assert_eq!(c["name"], branding().app_native_host_name());
        assert_eq!(
            c["description"],
            format!("{} browser integration", branding().app_product_name())
        );
        assert_eq!(c["type"], "stdio");
        assert_eq!(c["allowed_origins"], json!(chrome_origins()));
        assert_eq!(
            chrome_origins(),
            [format!(
                "chrome-extension://{}/",
                branding().chrome_extension_ids[0]
            )]
        );
        assert!(c.get("allowed_extensions").is_none());
        let f = manifest(Browser::Firefox, Path::new("/opt/v/host"));
        assert_eq!(
            f["allowed_extensions"],
            json!([branding().firefox_extension_id])
        );
        assert!(f.get("allowed_origins").is_none());
        assert_ne!(branding().app_native_host_name(), V1_HOST);
    }

    #[test]
    fn registering_needs_the_host_to_exist() {
        let f = Fixture::new("missing");
        let missing = f.dir.join("nope");
        assert_eq!(
            f.locations.register(Browser::Chrome, &missing),
            Err(ErrorCode::NotFound)
        );
        assert_eq!(
            f.locations
                .register(Browser::Chrome, Path::new("relative-host")),
            Err(ErrorCode::NotFound)
        );
        assert!(!f.locations.status(None)[0].registered);
    }

    #[test]
    fn register_and_unregister_each_browser() {
        let f = Fixture::new("each");
        for browser in Browser::ALL {
            f.locations.register(browser, &f.host).unwrap();
            let s = f.locations.status(Some(&f.host));
            let mine = s.iter().find(|r| r.browser == browser).unwrap();
            assert!(
                mine.registered && mine.host_matches,
                "{browser:?}: {mine:?}"
            );
            let written: Value =
                serde_json::from_slice(&std::fs::read(f.locations.manifest_path(browser)).unwrap())
                    .unwrap();
            assert_eq!(written, manifest(browser, &f.host), "{browser:?}");
            #[cfg(windows)]
            assert_eq!(
                registry::get_default(&f.locations.registry_key(browser)).as_deref(),
                Some(&*f.locations.manifest_path(browser).to_string_lossy())
            );
        }
        // Another copy of the host is registered, but not as this one.
        let other = f.dir.join("other-host");
        std::fs::write(&other, b"x").unwrap();
        assert!(f
            .locations
            .status(Some(&other))
            .iter()
            .all(|r| r.registered && !r.host_matches));
        for browser in Browser::ALL {
            f.locations.unregister(browser).unwrap();
            assert!(!f.locations.manifest_path(browser).exists(), "{browser:?}");
            #[cfg(windows)]
            assert_eq!(
                registry::get_default(&f.locations.registry_key(browser)),
                None
            );
        }
        assert!(f
            .locations
            .status(Some(&f.host))
            .iter()
            .all(|r| !r.registered));
        // Unregistering again is fine.
        f.locations.unregister(Browser::Chrome).unwrap();
    }

    /// The acceptance test of #65: V2 registers with V1's manifests (and registry values) in
    /// place, and unregisters, without changing any of V1's.
    #[test]
    fn v1s_registration_is_never_touched() {
        let f = Fixture::new("v1");
        let v1: Vec<_> = Browser::ALL.iter().map(|&b| (b, f.install_v1(b))).collect();
        let unchanged = |after: &str| {
            for (browser, (path, body)) in &v1 {
                assert_eq!(
                    &std::fs::read(path).unwrap(),
                    body,
                    "{browser:?}: V1's manifest {after}"
                );
                #[cfg(windows)]
                assert_eq!(
                    registry::get_default(&f.v1_key(*browser)).as_deref(),
                    Some(&*path.to_string_lossy()),
                    "{browser:?}: V1's registry value {after}"
                );
            }
        };
        for browser in Browser::ALL {
            f.locations.register(browser, &f.host).unwrap();
        }
        unchanged("after registering V2");
        for browser in Browser::ALL {
            f.locations.unregister(browser).unwrap();
        }
        unchanged("after unregistering V2");
    }

    #[test]
    fn a_file_in_v2s_place_that_isnt_v2s_manifest_is_left_alone() {
        let f = Fixture::new("foreign");
        let path = f.locations.manifest_path(Browser::Firefox);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, br#"{"name":"someone.else"}"#).unwrap();
        f.locations.unregister(Browser::Firefox).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"name":"someone.else"}"#);
        assert!(!f.locations.status(None)[4].registered);
    }

    /// Upgrading from 0.1.x moves the install folder (#347): a registration whose host no longer
    /// exists is pointed at this host, and one that starts another copy still there is left alone.
    #[test]
    fn a_registration_whose_host_is_gone_is_pointed_at_this_host() {
        let f = Fixture::new("repair");
        let old_dir = f.dir.join("old-install");
        std::fs::create_dir_all(&old_dir).unwrap();
        let old = old_dir.join("velocity-native-host-v2");
        std::fs::write(&old, b"old host").unwrap();
        f.locations.register(Browser::Chrome, &old).unwrap();
        f.locations.register(Browser::Firefox, &old).unwrap();
        std::fs::remove_dir_all(&old_dir).unwrap();
        let other = f.dir.join("other-host");
        std::fs::write(&other, b"another copy").unwrap();
        f.locations.register(Browser::Edge, &other).unwrap();

        assert_eq!(
            f.locations.repair_moved_host(&f.host),
            Ok(vec![Browser::Chrome, Browser::Firefox])
        );
        let status = f.locations.status(Some(&f.host));
        let of = |b: Browser| status.iter().find(|r| r.browser == b).unwrap().clone();
        assert!(of(Browser::Chrome).host_matches && of(Browser::Firefox).host_matches);
        assert!(of(Browser::Edge).registered && !of(Browser::Edge).host_matches);
        // Nothing is registered that wasn't before.
        assert!(!of(Browser::Chromium).registered && !of(Browser::Brave).registered);
        assert_eq!(f.locations.repair_moved_host(&f.host), Ok(vec![]));
    }

    /// The Firefox add-on's ID changed for the stores (#240): a registration of this host that
    /// allows other extension IDs than this build's is rewritten, so the published add-on reaches
    /// the app. The old placeholder ID is no longer allowed: nobody owns it on AMO.
    #[test]
    fn a_registration_allowing_old_extension_ids_is_rewritten() {
        let f = Fixture::new("repair-ids");
        f.locations.register(Browser::Firefox, &f.host).unwrap();
        f.locations.register(Browser::Chrome, &f.host).unwrap();
        let path = PathBuf::from(&f.locations.status(None)[4].manifest_path);
        let mut stale = manifest(Browser::Firefox, &f.host);
        stale["allowed_extensions"] = json!(["an-earlier-id@example.invalid"]);
        std::fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();

        assert_eq!(
            f.locations.repair_moved_host(&f.host),
            Ok(vec![Browser::Firefox])
        );
        let now: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(now, manifest(Browser::Firefox, &f.host));
        assert_eq!(f.locations.repair_moved_host(&f.host), Ok(vec![]));
    }

    #[test]
    fn repairing_never_touches_v1s_registration() {
        let f = Fixture::new("repair-v1");
        let v1: Vec<_> = Browser::ALL.iter().map(|&b| (b, f.install_v1(b))).collect();
        assert_eq!(f.locations.repair_moved_host(&f.host), Ok(vec![]));
        for (browser, (path, body)) in v1 {
            assert_eq!(std::fs::read(&path).unwrap(), body, "{browser:?}");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn manifests_go_where_each_browser_reads_them_on_linux() {
        let f = Fixture::new("places");
        let name = format!("{}.json", branding().app_native_host_name());
        let expect = [
            (Browser::Chrome, "config/google-chrome/NativeMessagingHosts"),
            (Browser::Chromium, "config/chromium/NativeMessagingHosts"),
            (Browser::Edge, "config/microsoft-edge/NativeMessagingHosts"),
            (
                Browser::Brave,
                "config/BraveSoftware/Brave-Browser/NativeMessagingHosts",
            ),
            (Browser::Firefox, "home/.mozilla/native-messaging-hosts"),
        ];
        for (browser, dir) in expect {
            assert_eq!(
                f.locations.manifest_path(browser),
                f.dir.join(dir).join(&name)
            );
        }
    }

    /// #241: each row says whether the browser is installed here, and carries its store's link
    /// once that store publishes the extension (#240): the Chrome Web Store for Chrome, Chromium
    /// and Brave since v0.2.0 (PO decision, 2026-11-10), and Firefox Add-ons for Firefox since
    /// v0.3.0. Edge waits for its store.
    #[test]
    fn the_integration_shows_which_browsers_are_installed() {
        let f = Fixture::new("found");
        let finder = crate::browser::detect::Finder::new(
            vec![f.dir.join("bin")],
            f.dir.join("snap"),
            vec![],
            &format!(r"{}\AppPaths", f.registry_root),
        );
        f.locations.register(Browser::Edge, &f.host).unwrap();
        let i = BrowserIntegration::of(&f.locations, Some(&f.host), &finder);
        for r in &i.registrations {
            assert_eq!(
                r.found, None,
                "{:?}: nothing is installed in the fixture",
                r.browser
            );
            let published = r.browser != Browser::Edge;
            assert_eq!(r.store_url.is_some(), published, "{:?}", r.browser);
            assert_eq!(
                r.store_url.as_deref(),
                r.browser.store_url(),
                "{:?}",
                r.browser
            );
        }
        let edge = i
            .registrations
            .iter()
            .find(|r| r.browser == Browser::Edge)
            .unwrap();
        assert!(
            edge.registered,
            "a registered browser is still listed, to unregister it"
        );
    }
}
