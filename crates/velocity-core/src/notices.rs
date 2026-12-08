//! What the desktop notifications say (#29, V1's notifications): found by comparing two
//! snapshots of the downloads, so the shell needs no events of its own from the manager.

use crate::app_settings::NotificationSettings;
use crate::domain::{DownloadRecord, DownloadStatus, DownloadsSnapshot, EngineHealth};

/// What happened, for a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Completed,
    /// A torrent waits for its files to be chosen.
    ChooseFiles,
    Failed,
    Started,
    /// The transfer engine stopped and won't start again on its own.
    EngineFailed,
    /// The torrent helper stopped and won't start again on its own.
    TorrentHelperFailed,
}

/// One desktop notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub title: String,
    pub body: String,
}

/// The notifications for what changed from `before` to `after`, as `settings` allow.
pub fn notices(
    before: &DownloadsSnapshot,
    after: &DownloadsSnapshot,
    settings: &NotificationSettings,
) -> Vec<Notice> {
    use DownloadStatus::*;
    let mut out = Vec::new();
    for record in &after.downloads {
        let was = before
            .downloads
            .iter()
            .find(|r| r.id == record.id)
            .map(|r| r.status);
        if was == Some(record.status) {
            continue;
        }
        let finished = |s: Option<DownloadStatus>| matches!(s, Some(Completed | Seeding));
        let notice = match record.status {
            Completed | Seeding if settings.on_complete && !finished(was) => {
                Some((NoticeKind::Completed, "Download complete", name(record)))
            }
            ChoosingFiles if settings.on_complete => Some((
                NoticeKind::ChooseFiles,
                "Choose files to download",
                name(record),
            )),
            Failed if settings.on_failure => {
                let mut body = name(record);
                if let Some(error) = &record.error {
                    body = format!(
                        "{body}
{}",
                        error.message
                    );
                }
                Some((NoticeKind::Failed, "Download failed", body))
            }
            // Leaving the queue, or a pause; a retry or a stall recovering isn't a start.
            Connecting | Downloading
                if settings.on_start && matches!(was, None | Some(Queued | Paused)) =>
            {
                Some((NoticeKind::Started, "Download started", name(record)))
            }
            _ => None,
        };
        out.extend(notice.map(|(kind, title, body)| Notice {
            kind,
            title: title.to_owned(),
            body,
        }));
    }
    if settings.on_engine_failure {
        let engines = [
            (
                &before.engine,
                &after.engine,
                NoticeKind::EngineFailed,
                "Transfer engine stopped",
            ),
            (
                &before.torrent_engine,
                &after.torrent_engine,
                NoticeKind::TorrentHelperFailed,
                "Torrent helper stopped",
            ),
        ];
        for (was, now, kind, title) in engines {
            if let (false, EngineHealth::Unavailable { code }) = (unavailable(was), now) {
                out.push(Notice {
                    kind,
                    title: title.to_owned(),
                    body: code.user_message().to_owned(),
                });
            }
        }
    }
    out
}

/// How many downloads a grouped notice names before it says how many more there are.
const NAMED_IN_GROUP: usize = 3;

/// One notice per kind (#541): several of a kind become one that counts them and names the first
/// few, so a burst of downloads finishing shows one desktop notification, not hundreds. A kind
/// with one notice keeps its own words; kinds keep the order they first came in.
pub fn group(notices: Vec<Notice>) -> Vec<Notice> {
    let mut kinds: Vec<(NoticeKind, Vec<Notice>)> = Vec::new();
    for notice in notices {
        match kinds.iter_mut().find(|(kind, _)| *kind == notice.kind) {
            Some((_, same)) => same.push(notice),
            None => kinds.push((notice.kind, vec![notice])),
        }
    }
    kinds
        .into_iter()
        .filter_map(|(kind, mut same)| {
            if same.len() == 1 {
                return same.pop();
            }
            let n = same.len();
            let title = match kind {
                NoticeKind::Completed => format!("{n} downloads complete"),
                NoticeKind::Failed => format!("{n} downloads failed"),
                NoticeKind::Started => format!("{n} downloads started"),
                NoticeKind::ChooseFiles => format!("Choose files for {n} torrents"),
                // Once each per change of the engine's health: never more than one in practice.
                NoticeKind::EngineFailed | NoticeKind::TorrentHelperFailed => {
                    return same.into_iter().next();
                }
            };
            // A failure's body is its name, then its reason: the names alone fit a group.
            let mut lines: Vec<&str> = same
                .iter()
                .take(NAMED_IN_GROUP)
                .map(|n| n.body.lines().next().unwrap_or_default())
                .collect();
            let more = n.saturating_sub(NAMED_IN_GROUP);
            let more_line = format!("and {more} more");
            if more > 0 {
                lines.push(&more_line);
            }
            Some(Notice {
                kind,
                title,
                body: lines.join("\n"),
            })
        })
        .collect()
}

/// Notices waiting to be shown together (#541). The shell shows a batch a short while after its
/// first notice, so the downloads that finish meanwhile join it.
#[derive(Debug, Default)]
pub struct NoticeBatch {
    waiting: Vec<Notice>,
    flush_due: bool,
}

impl NoticeBatch {
    /// Adds `notices`; true when they start a batch, so the caller schedules one `take`.
    pub fn push(&mut self, notices: Vec<Notice>) -> bool {
        if notices.is_empty() {
            return false;
        }
        self.waiting.extend(notices);
        !std::mem::replace(&mut self.flush_due, true)
    }

    /// The batch's notices, grouped, and the batch emptied: the next `push` starts another.
    pub fn take(&mut self) -> Vec<Notice> {
        self.flush_due = false;
        group(std::mem::take(&mut self.waiting))
    }
}

fn unavailable(health: &EngineHealth) -> bool {
    matches!(health, EngineHealth::Unavailable { .. })
}

/// The download's file name, or its link while the server hasn't named it yet.
fn name(record: &DownloadRecord) -> String {
    record
        .file_name
        .clone()
        .unwrap_or_else(|| record.source_url.clone())
}

/// How many downloads are moving data or about to: what quitting would interrupt.
pub fn active_downloads(snapshot: &DownloadsSnapshot) -> usize {
    use DownloadStatus::*;
    snapshot
        .downloads
        .iter()
        .filter(|r| {
            matches!(
                r.status,
                Connecting | Downloading | Verifying | Retrying | Stalled | FetchingMetadata
            )
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ErrorCode;

    fn record(id: &str, status: DownloadStatus) -> DownloadRecord {
        DownloadRecord {
            id: id.to_owned(),
            status,
            error: None,
            ..DownloadRecord::sample()
        }
    }

    fn snapshot(downloads: Vec<DownloadRecord>) -> DownloadsSnapshot {
        DownloadsSnapshot {
            downloads,
            unavailable: Vec::new(),
            needs_login: Vec::new(),
            engine: EngineHealth::Running,
            torrent_engine: EngineHealth::Running,
            storage_error: None,
            schedule: None,
        }
    }

    fn all_on() -> NotificationSettings {
        NotificationSettings {
            on_complete: true,
            on_failure: true,
            on_start: true,
            on_engine_failure: true,
        }
    }

    fn kinds(notices: &[Notice]) -> Vec<NoticeKind> {
        notices.iter().map(|n| n.kind).collect()
    }

    #[test]
    fn a_download_that_completes_is_notified_once_with_its_name() {
        let before = snapshot(vec![record("a", DownloadStatus::Downloading)]);
        let after = snapshot(vec![record("a", DownloadStatus::Completed)]);
        let n = notices(&before, &after, &all_on());
        assert_eq!(kinds(&n), [NoticeKind::Completed]);
        assert_eq!(n[0].title, "Download complete");
        assert_eq!(n[0].body, "archive.zip");
        assert!(
            notices(&after, &after, &all_on()).is_empty(),
            "only when it changes"
        );
    }

    #[test]
    fn a_torrent_that_finishes_downloading_and_seeds_counts_as_complete() {
        let before = snapshot(vec![record("t", DownloadStatus::Downloading)]);
        let after = snapshot(vec![record("t", DownloadStatus::Seeding)]);
        assert_eq!(
            kinds(&notices(&before, &after, &all_on())),
            [NoticeKind::Completed]
        );
        let completed = snapshot(vec![record("t", DownloadStatus::Completed)]);
        assert!(
            notices(&after, &completed, &all_on()).is_empty(),
            "seeding, then stopping: already notified"
        );
    }

    #[test]
    fn a_failure_says_why() {
        let before = snapshot(vec![record("a", DownloadStatus::Retrying)]);
        let mut failed = DownloadRecord::sample();
        failed.id = "a".to_owned();
        failed.status = DownloadStatus::Failed;
        let after = snapshot(vec![failed]);
        let n = notices(&before, &after, &all_on());
        assert_eq!(kinds(&n), [NoticeKind::Failed]);
        assert_eq!(n[0].title, "Download failed");
        assert_eq!(n[0].body, "archive.zip\nService unavailable");
    }

    #[test]
    fn leaving_the_queue_is_a_start_and_recovering_isnt() {
        let n = |from: Option<DownloadStatus>, to: DownloadStatus| {
            let before = snapshot(from.map(|s| record("a", s)).into_iter().collect());
            kinds(&notices(
                &before,
                &snapshot(vec![record("a", to)]),
                &all_on(),
            ))
        };
        use DownloadStatus::*;
        for (from, to) in [
            (Some(Queued), Connecting),
            (Some(Queued), Downloading),
            (Some(Paused), Connecting),
            (None, Downloading),
        ] {
            assert_eq!(n(from, to), [NoticeKind::Started], "{from:?} to {to:?}");
        }
        for (from, to) in [
            (Some(Connecting), Downloading),
            (Some(Retrying), Connecting),
            (Some(Stalled), Downloading),
            (None, Queued),
        ] {
            assert!(n(from, to).is_empty(), "{from:?} to {to:?}");
        }
    }

    #[test]
    fn a_torrent_waiting_for_its_files_to_be_chosen_is_notified() {
        let before = snapshot(vec![record("t", DownloadStatus::FetchingMetadata)]);
        let after = snapshot(vec![record("t", DownloadStatus::ChoosingFiles)]);
        let n = notices(&before, &after, &all_on());
        assert_eq!(kinds(&n), [NoticeKind::ChooseFiles]);
        assert_eq!(n[0].title, "Choose files to download");
    }

    #[test]
    fn an_engine_that_becomes_unavailable_is_notified_with_the_reason() {
        let before = snapshot(Vec::new());
        let mut after = snapshot(Vec::new());
        after.engine = EngineHealth::Unavailable {
            code: ErrorCode::EngineMissing,
        };
        after.torrent_engine = EngineHealth::Unavailable {
            code: ErrorCode::EngineStartFailed,
        };
        let n = notices(&before, &after, &all_on());
        assert_eq!(
            kinds(&n),
            [NoticeKind::EngineFailed, NoticeKind::TorrentHelperFailed]
        );
        assert_eq!(n[0].title, "Transfer engine stopped");
        assert_eq!(n[0].body, ErrorCode::EngineMissing.user_message());
        assert_eq!(n[1].title, "Torrent helper stopped");
        assert!(notices(&after, &after, &all_on()).is_empty(), "only once");
        let mut restarting = snapshot(Vec::new());
        restarting.engine = EngineHealth::Restarting { attempt: 1 };
        assert!(
            notices(&before, &restarting, &all_on()).is_empty(),
            "a restart on its own isn't a failure"
        );
    }

    #[test]
    fn each_kind_follows_its_setting() {
        let before = snapshot(vec![
            record("done", DownloadStatus::Downloading),
            record("bad", DownloadStatus::Downloading),
            record("new", DownloadStatus::Queued),
            record("pick", DownloadStatus::FetchingMetadata),
        ]);
        let mut after = snapshot(vec![
            record("done", DownloadStatus::Completed),
            record("bad", DownloadStatus::Failed),
            record("new", DownloadStatus::Downloading),
            record("pick", DownloadStatus::ChoosingFiles),
        ]);
        after.engine = EngineHealth::Unavailable {
            code: ErrorCode::EngineMissing,
        };
        let off = NotificationSettings {
            on_complete: false,
            on_failure: false,
            on_start: false,
            on_engine_failure: false,
        };
        assert!(notices(&before, &after, &off).is_empty());
        let defaults = notices(&before, &after, &NotificationSettings::default());
        assert_eq!(
            kinds(&defaults),
            [
                NoticeKind::Completed,
                NoticeKind::Failed,
                NoticeKind::ChooseFiles,
                NoticeKind::EngineFailed
            ],
            "V1's defaults: no start"
        );
    }

    #[test]
    fn a_download_without_a_name_yet_is_named_by_its_link() {
        let before = snapshot(vec![record("a", DownloadStatus::Downloading)]);
        let mut done = record("a", DownloadStatus::Completed);
        done.file_name = None;
        let n = notices(&before, &snapshot(vec![done]), &all_on());
        assert_eq!(n[0].body, "https://example.com/files/archive.zip");
    }

    fn notice(kind: NoticeKind, body: &str) -> Notice {
        Notice {
            kind,
            title: "one".to_owned(),
            body: body.to_owned(),
        }
    }

    #[test]
    fn one_notice_of_a_kind_is_shown_as_it_is() {
        let one = vec![notice(NoticeKind::Completed, "a.iso")];
        assert_eq!(group(one.clone()), one);
    }

    #[test]
    fn notices_of_one_kind_become_one_that_counts_them_and_names_the_first_few() {
        let many: Vec<Notice> = (1..=5)
            .map(|i| notice(NoticeKind::Completed, &format!("{i}.iso")))
            .collect();
        let grouped = group(many);
        assert_eq!(kinds(&grouped), [NoticeKind::Completed]);
        assert_eq!(grouped[0].title, "5 downloads complete");
        assert_eq!(grouped[0].body, "1.iso\n2.iso\n3.iso\nand 2 more");
        let three: Vec<Notice> = (1..=3)
            .map(|i| notice(NoticeKind::Completed, &format!("{i}.iso")))
            .collect();
        assert_eq!(group(three)[0].body, "1.iso\n2.iso\n3.iso");
    }

    #[test]
    fn grouped_failures_name_the_downloads_without_their_reasons() {
        let grouped = group(vec![
            notice(NoticeKind::Failed, "a.iso\nService unavailable"),
            notice(NoticeKind::Failed, "b.iso\nNot found"),
        ]);
        assert_eq!(grouped[0].title, "2 downloads failed");
        assert_eq!(grouped[0].body, "a.iso\nb.iso");
    }

    #[test]
    fn each_kind_is_grouped_on_its_own_in_the_order_it_first_came() {
        let grouped = group(vec![
            notice(NoticeKind::Failed, "x"),
            notice(NoticeKind::Completed, "a"),
            notice(NoticeKind::Started, "s"),
            notice(NoticeKind::Completed, "b"),
            notice(NoticeKind::Started, "t"),
            notice(NoticeKind::ChooseFiles, "c"),
            notice(NoticeKind::ChooseFiles, "d"),
            notice(NoticeKind::EngineFailed, "e"),
        ]);
        assert_eq!(
            kinds(&grouped),
            [
                NoticeKind::Failed,
                NoticeKind::Completed,
                NoticeKind::Started,
                NoticeKind::ChooseFiles,
                NoticeKind::EngineFailed
            ]
        );
        assert_eq!(
            grouped[0].title, "one",
            "a single failure keeps its own words"
        );
        assert_eq!(grouped[1].title, "2 downloads complete");
        assert_eq!(grouped[2].title, "2 downloads started");
        assert_eq!(grouped[3].title, "Choose files for 2 torrents");
    }

    #[test]
    fn a_batch_asks_for_one_flush_until_it_is_taken() {
        let mut batch = NoticeBatch::default();
        assert!(
            !batch.push(Vec::new()),
            "nothing to show, nothing to wait for"
        );
        assert!(batch.push(vec![notice(NoticeKind::Completed, "a")]));
        assert!(
            !batch.push(vec![notice(NoticeKind::Completed, "b")]),
            "already waiting"
        );
        let shown = batch.take();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].title, "2 downloads complete");
        assert!(batch.take().is_empty());
        assert!(
            batch.push(vec![notice(NoticeKind::Failed, "c")]),
            "a new batch waits again"
        );
    }

    #[test]
    fn active_downloads_are_those_moving_data_or_about_to() {
        use DownloadStatus::*;
        let s = snapshot(
            [
                Queued,
                Connecting,
                Downloading,
                Paused,
                Verifying,
                Retrying,
                Stalled,
                Completed,
                Failed,
                FetchingMetadata,
                ChoosingFiles,
                Seeding,
            ]
            .iter()
            .enumerate()
            .map(|(i, s)| record(&i.to_string(), *s))
            .collect(),
        );
        // Connecting, downloading, verifying, retrying, stalled and fetching metadata.
        assert_eq!(active_downloads(&s), 6);
    }
}
