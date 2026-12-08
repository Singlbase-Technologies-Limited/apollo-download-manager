//! The app's own settings (#29), V1's `general`, `notifications` and `appearance` settings and its
//! first-run flag. Each is a section of the settings document ([`Section`]); #30 puts them on
//! the Settings screen.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::database::settings::Section;
use crate::domain::ErrorCode;

/// What closing the window and starting the app do (V1's `general` settings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct GeneralSettings {
    /// Closing the window hides it in the tray, when there is one, instead of quitting.
    pub close_to_tray: bool,
    /// Start hidden in the tray, when there is one.
    pub start_minimized: bool,
    /// Ask before quitting while downloads are active.
    pub confirm_exit_with_active: bool,
    /// Start the app when the user signs in (#321). Off until set: finishing the first-run setup
    /// turns it on in a released build (PO decision), so users from before it keep it off.
    pub start_at_login: bool,
    /// Keep the computer from sleeping on its own while downloads are active (#467). On by
    /// default; settings saved before it get it on too.
    pub keep_awake: bool,
}

impl Default for GeneralSettings {
    /// V1's defaults.
    fn default() -> Self {
        GeneralSettings {
            close_to_tray: true,
            start_minimized: false,
            confirm_exit_with_active: true,
            start_at_login: false,
            keep_awake: true,
        }
    }
}

impl Section for GeneralSettings {
    const KEY: &'static str = "general";
}

/// Which desktop notifications are shown (V1's `notifications` settings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct NotificationSettings {
    /// A download completed, or a torrent waits for its files to be chosen.
    pub on_complete: bool,
    pub on_failure: bool,
    pub on_start: bool,
    /// The transfer engine or the torrent helper stopped and won't start again on its own.
    pub on_engine_failure: bool,
}

impl Default for NotificationSettings {
    /// V1's defaults: everything but a download starting.
    fn default() -> Self {
        NotificationSettings {
            on_complete: true,
            on_failure: true,
            on_start: false,
            on_engine_failure: true,
        }
    }
}

impl Section for NotificationSettings {
    const KEY: &'static str = "notifications";
}

/// The colour theme: the system's, or always light or dark.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

impl Theme {
    /// Every theme, in the order the UI offers them.
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];
}

/// How tightly lists are laid out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Density {
    #[default]
    Compact,
    Comfortable,
}

impl Density {
    /// Every density, in the order the UI offers them.
    pub const ALL: [Self; 2] = [Self::Compact, Self::Comfortable];
}

/// How times are shown everywhere in the app (#350; PO decision: 24-hour by default, and the
/// setting applies to every time shown).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TimeFormat {
    /// 14:30.
    #[default]
    TwentyFourHour,
    /// 2:30 PM.
    TwelveHour,
}

/// Bounds for saved panel widths, in CSS pixels, V1's. Mirrored in `src/layout/layoutLogic.ts`.
pub const SIDEBAR_MIN_WIDTH: u32 = 184;
pub const SIDEBAR_MAX_WIDTH: u32 = 360;
pub const DETAILS_MIN_WIDTH: u32 = 280;
pub const DETAILS_MAX_WIDTH: u32 = 600;

/// The window's panels (V1's `appearance.layout`). Purely visual: it never affects a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct LayoutSettings {
    /// The navigation's width; `None` for the responsive default.
    pub sidebar_width: Option<u32>,
    /// The navigation shows icons only.
    pub sidebar_collapsed: bool,
    pub sidebar_visible: bool,
    /// The details panel's width; `None` for the responsive default.
    pub details_width: Option<u32>,
    pub details_visible: bool,
}

impl Default for LayoutSettings {
    fn default() -> Self {
        LayoutSettings {
            sidebar_width: None,
            sidebar_collapsed: false,
            sidebar_visible: true,
            details_width: None,
            details_visible: false,
        }
    }
}

/// A column of the download list (#59, V1's column ids).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ColumnId {
    Name,
    Size,
    Downloaded,
    Progress,
    Speed,
    AvgSpeed,
    Eta,
    Status,
    Category,
    Destination,
    Added,
    Started,
    Completed,
}

impl ColumnId {
    /// Every column, in the order the column chooser lists them.
    pub const ALL: [Self; 13] = [
        Self::Name,
        Self::Size,
        Self::Downloaded,
        Self::Progress,
        Self::Speed,
        Self::AvgSpeed,
        Self::Eta,
        Self::Status,
        Self::Category,
        Self::Destination,
        Self::Added,
        Self::Started,
        Self::Completed,
    ];

    /// The columns of a new install (V1's).
    pub const DEFAULT: [Self; 8] = [
        Self::Name,
        Self::Size,
        Self::Progress,
        Self::Speed,
        Self::Eta,
        Self::Status,
        Self::Category,
        Self::Added,
    ];
}

/// Bounds for a column width the user set, in CSS pixels (V1's). Mirrored in the UI.
pub const COLUMN_MIN_WIDTH: u32 = 48;
pub const COLUMN_MAX_WIDTH: u32 = 1200;

/// How the app looks (V1's `appearance` settings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct AppearanceSettings {
    pub theme: Theme,
    pub density: Density,
    pub layout: LayoutSettings,
    /// The download list's columns, in display order (#59).
    pub visible_columns: Vec<ColumnId>,
    /// The widths the user set, in CSS pixels; a column not listed has its default width (#59).
    pub column_widths: BTreeMap<ColumnId, u32>,
    /// 24-hour or 12-hour times (#350).
    pub time_format: TimeFormat,
}

impl Default for AppearanceSettings {
    fn default() -> Self {
        AppearanceSettings {
            theme: Theme::default(),
            density: Density::default(),
            layout: LayoutSettings::default(),
            visible_columns: ColumnId::DEFAULT.to_vec(),
            column_widths: BTreeMap::new(),
            time_format: TimeFormat::default(),
        }
    }
}

impl Section for AppearanceSettings {
    const KEY: &'static str = "appearance";

    /// `InvalidInput` for a panel or column width outside its bounds, and for a column list
    /// without the Name column or with a column twice.
    fn checked(&self) -> Result<Self, ErrorCode> {
        let within =
            |width: Option<u32>, min: u32, max: u32| width.is_none_or(|w| (min..=max).contains(&w));
        let layout = &self.layout;
        let columns = &self.visible_columns;
        let once = columns
            .iter()
            .enumerate()
            .all(|(i, c)| !columns[..i].contains(c));
        if within(layout.sidebar_width, SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
            && within(layout.details_width, DETAILS_MIN_WIDTH, DETAILS_MAX_WIDTH)
            && columns.contains(&ColumnId::Name)
            && once
            && self
                .column_widths
                .values()
                .all(|w| (COLUMN_MIN_WIDTH..=COLUMN_MAX_WIDTH).contains(w))
        {
            Ok(self.clone())
        } else {
            Err(ErrorCode::InvalidInput)
        }
    }
}

/// Whether the first-run setup was finished (V1's `onboardingCompleted`), and where the user is with
/// the guide after it (#463).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct OnboardingSettings {
    pub completed: bool,
    /// The guide on the main window: offered once, while `Unseen`.
    pub guide: GuideState,
    /// The setup was finished in a version with the guide, so its offer says "Welcome". Someone who
    /// finished it before (0.2.0 and earlier) is offered it as a new quick tour (PO decision on #463).
    pub welcome: bool,
}

/// The guide after Get started (#463): not seen yet, gone through to the end, or skipped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GuideState {
    #[default]
    Unseen,
    Finished,
    Skipped,
}

impl Section for OnboardingSettings {
    const KEY: &'static str = "onboarding";
}

/// A tip about a feature the user may not know (#460), shown once at the moment it helps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TipId {
    /// After a download failed because the connection dropped: restart downloads when it is back.
    RestartOnNetwork,
    /// After the user kept the app open instead of quitting with downloads running: close to the tray.
    CloseToTray,
    /// After a magnet link was added: choose its files before it downloads.
    ChooseMagnetFiles,
    /// After the 3rd link from the browser confirmed in the Add dialog: links can start without it (#546).
    SkipAddDialog,
    /// While a download has more than 30 minutes left: keep the computer awake (#546).
    KeepAwake,
    /// When the app opens with downloads queued from before: start it with the computer (#546).
    StartAtLogin,
    /// While 3 or more downloads run: the "When downloads finish" button, shown on the window (#546).
    WhenFinished,
    /// After a download's link stopped working: continue it from a fresh link, shown in the guide (#546).
    FreshLink,
    /// While 2 downloads run: a speed limit for one download, shown in the guide (#546).
    SpeedLimit,
    /// After a disk image or installer finished without a checksum: checking one, shown in the guide (#546).
    Checksum,
    /// After a download over 1 GiB was added from one link: mirrors, shown in the guide (#546).
    Mirrors,
    /// In a wide window with columns hidden: choosing the list's columns, shown on the window (#546).
    ChooseColumns,
    /// A tip this version doesn't know, saved by a later one; dropped when read.
    #[serde(other)]
    Unknown,
}

impl TipId {
    /// Every tip this version knows, in the order they are kept; the contract fixture `tip-ids.json` lists them.
    pub const ALL: [Self; 12] = [
        Self::RestartOnNetwork,
        Self::CloseToTray,
        Self::ChooseMagnetFiles,
        Self::SkipAddDialog,
        Self::KeepAwake,
        Self::StartAtLogin,
        Self::WhenFinished,
        Self::FreshLink,
        Self::SpeedLimit,
        Self::Checksum,
        Self::Mirrors,
        Self::ChooseColumns,
    ];
}

/// The tips (#460): whether they show at all, and which ones were shown or dismissed. Not part of the
/// Settings form: saved by its own command, so the form's save never overwrites it (PO decision on #460).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct TipsSettings {
    /// "Show tips"; on by default.
    pub enabled: bool,
    /// Shown at least once.
    pub shown: Vec<TipId>,
    /// Dismissed, or its action taken: never shown again by itself.
    pub dismissed: Vec<TipId>,
}

impl Default for TipsSettings {
    fn default() -> Self {
        TipsSettings {
            enabled: true,
            shown: Vec::new(),
            dismissed: Vec::new(),
        }
    }
}

impl Section for TipsSettings {
    const KEY: &'static str = "tips";
}

impl TipsSettings {
    /// Each known tip once, in a fixed order; tips this version doesn't know are dropped.
    pub fn checked(&self) -> Self {
        let clean = |ids: &[TipId]| -> Vec<TipId> {
            let set: std::collections::BTreeSet<TipId> = ids
                .iter()
                .copied()
                .filter(|id| *id != TipId::Unknown)
                .collect();
            set.into_iter().collect()
        };
        TipsSettings {
            enabled: self.enabled,
            shown: clean(&self.shown),
            dismissed: clean(&self.dismissed),
        }
    }
}

/// One-off upkeep this install has done, so it runs once (#345). Not a setting the user edits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct UpkeepSettings {
    /// The window's own browsing data was cleared once: the autofill entries versions before
    /// 0.2.0 kept of typed links, folders and the proxy's user name (#345).
    pub window_data_cleared: bool,
}

impl Section for UpkeepSettings {
    const KEY: &'static str = "upkeep";
}

/// The settings the window starts with (#29): how it looks, whether the first-run setup is
/// needed, and the folder downloads go to now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellSettings {
    pub appearance: AppearanceSettings,
    pub onboarding_completed: bool,
    /// Where the user is with the guide after Get started (#463).
    pub guide: GuideState,
    /// The guide's offer says "Welcome", or presents it as new to someone who set up before it.
    pub guide_welcome: bool,
    /// The tips (#460).
    pub tips: TipsSettings,
    /// The default folder as it applies now: the setting, else the system's Downloads folder;
    /// `None` when there is neither.
    pub default_directory: Option<String>,
}

impl ShellSettings {
    /// A fixed value for the contract fixture.
    pub fn sample() -> Self {
        ShellSettings {
            appearance: AppearanceSettings {
                theme: Theme::Dark,
                density: Density::Comfortable,
                layout: LayoutSettings {
                    sidebar_width: Some(240),
                    sidebar_collapsed: false,
                    sidebar_visible: true,
                    details_width: None,
                    details_visible: true,
                },
                ..AppearanceSettings::default()
            },
            onboarding_completed: true,
            guide: GuideState::Unseen,
            guide_welcome: true,
            tips: TipsSettings::default(),
            default_directory: Some("/home/user/Downloads".to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_v1s() {
        let general = GeneralSettings::default();
        assert!(general.close_to_tray);
        assert!(!general.start_minimized);
        assert!(general.confirm_exit_with_active);
        let notify = NotificationSettings::default();
        assert!(notify.on_complete && notify.on_failure && notify.on_engine_failure);
        assert!(!notify.on_start);
        let look = AppearanceSettings::default();
        assert_eq!(
            (look.theme, look.density),
            (Theme::System, Density::Compact)
        );
        assert_eq!(look.time_format, TimeFormat::TwentyFourHour, "#350");
        assert_eq!(look.layout.sidebar_width, None);
        assert!(look.layout.sidebar_visible && !look.layout.sidebar_collapsed);
        assert!(!look.layout.details_visible);
        assert!(!OnboardingSettings::default().completed);
        assert_eq!(OnboardingSettings::default().guide, GuideState::Unseen);
    }

    // #460: tips are on until turned off, settings saved before them still load, and a tip a later
    // version saved is dropped rather than failing the whole section.
    #[test]
    fn tips_default_on_and_tolerate_unknown_ones() {
        assert!(TipsSettings::default().enabled);
        let old: TipsSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(old, TipsSettings::default());
        let later: TipsSettings = serde_json::from_str(
            r#"{"enabled":false,"shown":["closeToTray","someFutureTip","closeToTray"],"dismissed":["chooseMagnetFiles"]}"#,
        )
        .unwrap();
        assert_eq!(
            later.checked(),
            TipsSettings {
                enabled: false,
                shown: vec![TipId::CloseToTray],
                dismissed: vec![TipId::ChooseMagnetFiles],
            }
        );
    }

    // #546: the tips added after 0.2.0 are saved by their names, and the tips 0.3.0 saved before them still load.
    #[test]
    fn the_tips_of_546_are_saved_by_name() {
        let saved: TipsSettings = serde_json::from_str(
            r#"{"enabled":true,"shown":["keepAwake","whenFinished","closeToTray"],"dismissed":["chooseColumns"]}"#,
        )
        .unwrap();
        assert_eq!(
            saved.checked(),
            TipsSettings {
                enabled: true,
                shown: vec![TipId::CloseToTray, TipId::KeepAwake, TipId::WhenFinished],
                dismissed: vec![TipId::ChooseColumns],
            }
        );
        assert_eq!(TipId::ALL.len(), 12);
        assert!(!TipId::ALL.contains(&TipId::Unknown));
    }

    // #463: settings saved before the guide existed still load, as someone who set up before it.
    #[test]
    fn onboarding_saved_before_the_guide_still_loads() {
        let old: OnboardingSettings = serde_json::from_str(r#"{"completed":true}"#).unwrap();
        assert_eq!(
            old,
            OnboardingSettings {
                completed: true,
                guide: GuideState::Unseen,
                welcome: false
            }
        );
        let now: OnboardingSettings =
            serde_json::from_str(r#"{"completed":true,"guide":"skipped","welcome":true}"#).unwrap();
        assert_eq!(now.guide, GuideState::Skipped);
        assert!(serde_json::from_str::<OnboardingSettings>(r#"{"guide":"later"}"#).is_err());
    }

    #[test]
    fn panel_widths_must_be_within_their_bounds() {
        let with = |sidebar: Option<u32>, details: Option<u32>| AppearanceSettings {
            layout: LayoutSettings {
                sidebar_width: sidebar,
                details_width: details,
                ..LayoutSettings::default()
            },
            ..AppearanceSettings::default()
        };
        for ok in [
            with(None, None),
            with(Some(SIDEBAR_MIN_WIDTH), Some(DETAILS_MAX_WIDTH)),
            with(Some(SIDEBAR_MAX_WIDTH), Some(DETAILS_MIN_WIDTH)),
        ] {
            assert_eq!(ok.checked(), Ok(ok));
        }
        for bad in [
            with(Some(SIDEBAR_MIN_WIDTH - 1), None),
            with(Some(SIDEBAR_MAX_WIDTH + 1), None),
            with(None, Some(DETAILS_MIN_WIDTH - 1)),
            with(None, Some(DETAILS_MAX_WIDTH + 1)),
        ] {
            assert_eq!(bad.checked(), Err(ErrorCode::InvalidInput), "{bad:?}");
        }
    }

    #[test]
    fn the_list_starts_with_v1s_columns_at_their_default_widths() {
        use ColumnId::*;
        let look = AppearanceSettings::default();
        assert_eq!(
            look.visible_columns,
            [Name, Size, Progress, Speed, Eta, Status, Category, Added]
        );
        assert!(look.column_widths.is_empty());
    }

    #[test]
    fn the_column_list_keeps_the_name_and_each_column_once() {
        use ColumnId::*;
        let with = |columns: Vec<ColumnId>| AppearanceSettings {
            visible_columns: columns,
            ..AppearanceSettings::default()
        };
        for ok in [with(vec![Name]), with(ColumnId::ALL.to_vec())] {
            assert_eq!(ok.checked(), Ok(ok.clone()));
        }
        for bad in [with(vec![]), with(vec![Size]), with(vec![Name, Size, Size])] {
            assert_eq!(bad.checked(), Err(ErrorCode::InvalidInput), "{bad:?}");
        }
    }

    #[test]
    fn column_widths_must_be_within_their_bounds() {
        let with = |width: u32| AppearanceSettings {
            column_widths: BTreeMap::from([(ColumnId::Destination, width)]),
            ..AppearanceSettings::default()
        };
        for ok in [with(COLUMN_MIN_WIDTH), with(COLUMN_MAX_WIDTH)] {
            assert_eq!(ok.checked(), Ok(ok.clone()));
        }
        for bad in [with(COLUMN_MIN_WIDTH - 1), with(COLUMN_MAX_WIDTH + 1)] {
            assert_eq!(bad.checked(), Err(ErrorCode::InvalidInput), "{bad:?}");
        }
    }

    #[test]
    fn saved_columns_are_read_by_v1s_ids_and_an_unknown_one_is_refused() {
        let look: AppearanceSettings = serde_json::from_value(serde_json::json!({
            "visibleColumns": ["name", "avgSpeed", "started"],
            "columnWidths": { "avgSpeed": 120 }
        }))
        .unwrap();
        assert_eq!(
            look.visible_columns,
            [ColumnId::Name, ColumnId::AvgSpeed, ColumnId::Started]
        );
        assert_eq!(look.column_widths[&ColumnId::AvgSpeed], 120);
        let unknown = serde_json::from_value::<AppearanceSettings>(serde_json::json!({
            "visibleColumns": ["name", "gid"]
        }));
        assert!(unknown.is_err());
    }

    #[test]
    fn keeping_the_computer_awake_is_on_and_settings_from_before_it_turn_it_on() {
        assert!(GeneralSettings::default().keep_awake, "#467: on by default");
        // 0.2.0 saved the general settings without the field.
        let saved: GeneralSettings = serde_json::from_value(serde_json::json!({
            "closeToTray": false,
            "startMinimized": false,
            "confirmExitWithActive": true,
            "startAtLogin": true
        }))
        .unwrap();
        assert!(saved.keep_awake);
        assert!(!saved.close_to_tray && saved.start_at_login);
    }

    #[test]
    fn saved_settings_are_read_in_camel_case() {
        let look: AppearanceSettings = serde_json::from_value(serde_json::json!({
            "theme": "dark",
            "layout": { "sidebarWidth": 200, "detailsVisible": true }
        }))
        .unwrap();
        assert_eq!(look.theme, Theme::Dark);
        assert_eq!(look.density, Density::Compact, "missing: the default");
        assert_eq!(look.layout.sidebar_width, Some(200));
        assert!(look.layout.details_visible && look.layout.sidebar_visible);
    }
}
