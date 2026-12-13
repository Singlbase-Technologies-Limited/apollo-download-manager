use super::*;
use crate::database::{Database, Engine, Stored, StoredDownload};
use crate::domain::{Capabilities, FailureClass, TorrentActivity, TransferError, Verification};
use crate::transfer::fake::{FakeControl, FakeTransfer};
use crate::transfer::{Limits, TransferSnapshot};
use std::path::PathBuf;
use std::sync::Arc;

const T0: u64 = 1_792_600_000_000;

fn spec() -> TransferSpec {
    TransferSpec {
        urls: vec!["https://example.com/files/a.zip".to_owned()],
        directory: PathBuf::from("downloads"),
        file_name: Some("a.zip".to_owned()),
        credentials: None,
        headers: Vec::new(),
        referrer: None,
        user_agent: None,
        checksum: None,
        pieces: None,
        limits: Limits::default(),
        max_connections: 4,
        resume: None,
        require_encryption: false,
        ssh_key: None,
        trust: Default::default(),
    }
}

/// A manager over `fake`, saving to a database in memory.
fn in_memory(fake: FakeTransfer) -> Manager {
    Manager::open(
        Box::new(fake),
        Arc::new(Database::open_in_memory().unwrap()),
    )
    .unwrap()
}

fn setup() -> (Manager, FakeControl, String) {
    let fake = FakeTransfer::new();
    let control = fake.control();
    let mut manager = in_memory(fake);
    let id = manager.add(DownloadKind::Http, spec(), T0).unwrap();
    manager.pump(T0);
    (manager, control, id)
}

fn status(m: &Manager, id: &str) -> DownloadStatus {
    m.get(id).unwrap().status
}

#[test]
fn an_added_download_is_queued_with_an_app_id_not_the_engine_id() {
    let (m, control, id) = setup();
    let r = m.get(&id).unwrap();
    assert_eq!(r.status, DownloadStatus::Queued);
    assert_eq!(r.kind, DownloadKind::Http);
    assert_eq!(r.source_url, "https://example.com/files/a.zip");
    assert_eq!(r.file_name.as_deref(), Some("a.zip"));
    assert_eq!(r.directory, "downloads");
    assert_eq!(r.created_at_ms, T0);
    assert_ne!(id, "1");
    assert_eq!(control.log(), ["add"]);
}

#[test]
fn progress_from_the_engine_reaches_the_record() {
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 1024, Some(4096));
    assert_eq!(m.pump(T0 + 1), 1);
    let r = m.get(&id).unwrap();
    assert_eq!(r.status, DownloadStatus::Downloading);
    assert_eq!(r.progress.completed_bytes, 1024);
    assert_eq!(r.progress.total_bytes, Some(4096));
    assert_eq!(r.progress.connections, 4);
}

#[test]
fn status_changes_only_when_the_engine_reports_them() {
    let (mut m, _control, id) = setup();
    m.pause(&id).unwrap();
    // No fake progress: the record waits for the engine's event.
    assert_eq!(status(&m, &id), DownloadStatus::Queued);
    m.pump(T0);
    assert_eq!(status(&m, &id), DownloadStatus::Paused);
}

#[test]
fn pause_then_resume_keeps_progress() {
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 2048, Some(4096));
    m.pause(&id).unwrap();
    m.pump(T0);
    assert_eq!(status(&m, &id), DownloadStatus::Paused);
    assert_eq!(m.get(&id).unwrap().progress.completed_bytes, 2048);
    m.resume(&id).unwrap();
    m.pump(T0);
    assert_eq!(status(&m, &id), DownloadStatus::Queued);
    assert_eq!(m.get(&id).unwrap().progress.completed_bytes, 2048);
    assert_eq!(control.log(), ["add", "pause 1", "resume 1"]);
}

#[test]
fn cancel_ends_the_download_as_removed() {
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 10, Some(100));
    m.cancel(&id).unwrap();
    m.pump(T0);
    let r = m.get(&id).unwrap();
    assert_eq!(r.status, DownloadStatus::Removed);
    assert_eq!(r.completed_at_ms, None);
}

/// Regression (#339, field session 2a): while the engine was still stopping a cancelled
/// download, the queue took its free slot for it and started it again. The engine refused, and
/// the download showed Failed, "That action isn't possible in the download's current state.",
/// until the engine's Removed came.
#[test]
fn a_cancel_the_engine_has_not_confirmed_is_never_started_again_or_failed() {
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 1024, Some(4096));
    m.pump(T0);
    control.defer_cancels();
    m.cancel(&id).unwrap();
    // The queue fills its slots while the engine is still stopping it.
    m.pump(T0);
    assert_ne!(status(&m, &id), DownloadStatus::Failed);
    assert_eq!(m.get(&id).unwrap().error, None);
    assert_eq!(control.log(), ["add", "cancel 1"]);
    control.confirm_cancel(TransferId(1));
    m.pump(T0);
    assert_eq!(status(&m, &id), DownloadStatus::Removed);
    // Once it has ended, a retry starts it again.
    m.retry(&id).unwrap();
    m.pump(T0);
    assert_eq!(control.log().iter().filter(|c| *c == "add").count(), 2);
}

/// Regression (#588, field campaign F04): paused and resumed at once, near the end. The engine
/// was still stopping the transfer and refused the resume, and the download failed for good,
/// "That action isn't possible in the download's current state.", though its file was complete.
#[test]
fn a_resume_before_the_engine_has_paused_waits_for_it_and_never_fails() {
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 4000, Some(4096));
    m.pump(T0);
    control.defer_pauses();
    m.pause(&id).unwrap();
    m.resume(&id).unwrap();
    m.pump(T0);
    assert_ne!(status(&m, &id), DownloadStatus::Failed);
    assert_eq!(m.get(&id).unwrap().error, None);
    assert_eq!(
        control.log(),
        ["add", "pause 1"],
        "no resume while it stops"
    );
    // The worker stops: the queue then resumes it from where it is.
    control.confirm_pause(TransferId(1));
    m.pump(T0);
    assert_eq!(control.log(), ["add", "pause 1", "resume 1"]);
    assert_eq!(status(&m, &id), DownloadStatus::Queued);
    assert_eq!(m.get(&id).unwrap().error, None);
}

/// #588: the worker finished the file before it saw the pause. The download completes.
#[test]
fn a_download_that_finishes_while_the_engine_pauses_it_completes() {
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 4000, Some(4096));
    m.pump(T0);
    control.defer_pauses();
    m.pause(&id).unwrap();
    m.resume(&id).unwrap();
    m.pump(T0);
    control.complete(TransferId(1));
    m.pump(T0);
    assert_eq!(status(&m, &id), DownloadStatus::Completed);
    assert_eq!(m.get(&id).unwrap().error, None);
    assert_eq!(control.log(), ["add", "pause 1"]);
}

/// The user's action wins (#59): a running status the engine sent before it stopped the
/// transfer doesn't show a paused or cancelled download running again.
#[test]
fn a_late_running_status_does_not_undo_a_pause() {
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 1024, Some(4096));
    m.pump(T0);
    m.pause(&id).unwrap();
    // The worker reports bytes once more on its way out.
    control.emit(late_progress(&control, 2048));
    m.pump(T0);
    assert_eq!(status(&m, &id), DownloadStatus::Paused);
    // The bytes are true, so they still count.
    assert_eq!(m.get(&id).unwrap().progress.completed_bytes, 2048);
    // Once resumed, the engine's running status shows again.
    m.resume(&id).unwrap();
    control.progress(TransferId(1), 3072, Some(4096));
    m.pump(T0);
    assert_eq!(status(&m, &id), DownloadStatus::Downloading);
}

#[test]
fn a_late_running_status_does_not_undo_a_cancel() {
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 1024, Some(4096));
    m.pump(T0);
    m.cancel(&id).unwrap();
    control.emit(late_progress(&control, 2048));
    m.pump(T0);
    assert_eq!(status(&m, &id), DownloadStatus::Removed);
}

#[test]
fn a_retrying_download_shows_when_the_engine_tries_again() {
    // #59: the list counts down to the engine's time; it never invents one.
    let (mut m, control, id) = setup();
    let retry_at = T0 + 30_000;
    control.emit(TransferEvent::Changed {
        snapshot: TransferSnapshot {
            status: DownloadStatus::Retrying,
            retry_at_ms: Some(retry_at),
            ..control.snapshot(TransferId(1))
        },
    });
    m.pump(T0);
    let r = m.get(&id).unwrap();
    assert_eq!(r.status, DownloadStatus::Retrying);
    assert_eq!(r.retry_at_ms, Some(retry_at));
    // Paused, a late Retrying keeps the pause, without a time.
    m.pause(&id).unwrap();
    m.pump(T0);
    control.emit(TransferEvent::Changed {
        snapshot: TransferSnapshot {
            status: DownloadStatus::Retrying,
            retry_at_ms: Some(retry_at),
            ..control.snapshot(TransferId(1))
        },
    });
    m.pump(T0);
    let r = m.get(&id).unwrap();
    assert_eq!(r.status, DownloadStatus::Paused);
    assert_eq!(r.retry_at_ms, None);
}

/// #257: a download that dropped the bytes it had says why, in its record and in the app's log,
/// once however often the engine reports it.
#[test]
fn a_start_over_reaches_the_record_and_the_app_log() {
    use tracing_subscriber::layer::SubscriberExt;
    let log = crate::logs::AppLog::new();
    let _default =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(log.layer()));
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 4096, Some(8192));
    m.pump(T0);
    assert_eq!(m.get(&id).unwrap().started_over, None);
    let why = "The file on the server changed, so the download started again.";
    for at in [T0 + 1, T0 + 2] {
        control.emit(TransferEvent::Changed {
            snapshot: TransferSnapshot {
                status: DownloadStatus::Downloading,
                started_over: Some(why.to_owned()),
                ..control.snapshot(TransferId(1))
            },
        });
        m.pump(at);
    }
    assert_eq!(m.get(&id).unwrap().started_over.as_deref(), Some(why));
    let lines: Vec<_> = log
        .lines()
        .into_iter()
        .filter(|l| l.message.contains("started over"))
        .map(|l| l.message)
        .collect();
    assert_eq!(lines, [format!("download {id} started over: {why}")]);
}

/// A Downloading snapshot of transfer 1 with `completed_bytes`, sent late: the fake engine's own
/// state stays as it is.
fn late_progress(control: &FakeControl, completed_bytes: u64) -> TransferEvent {
    let mut snapshot = control.snapshot(TransferId(1));
    snapshot.status = DownloadStatus::Downloading;
    snapshot.progress.completed_bytes = completed_bytes;
    TransferEvent::Changed { snapshot }
}

#[test]
fn a_failure_records_the_engine_neutral_error() {
    let (mut m, control, id) = setup();
    let error = TransferError::new(FailureClass::Permanent, Some(404), "Not found");
    control.fail(TransferId(1), error.clone());
    m.pump(T0);
    let r = m.get(&id).unwrap();
    assert_eq!(r.status, DownloadStatus::Failed);
    assert_eq!(r.error.as_ref(), Some(&error));
    assert!(!r.error.as_ref().unwrap().retryable);
}

#[test]
fn completion_sets_the_completion_time_once() {
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 50, Some(100));
    control.complete(TransferId(1));
    m.pump(T0 + 5);
    let r = m.get(&id).unwrap();
    assert_eq!(r.status, DownloadStatus::Completed);
    assert_eq!(r.progress.completed_bytes, 100);
    assert_eq!(r.completed_at_ms, Some(T0 + 5));
    assert_eq!(r.verification, Some(Verification::SizeVerified));
    control.complete(TransferId(1));
    m.pump(T0 + 9);
    assert_eq!(m.get(&id).unwrap().completed_at_ms, Some(T0 + 5));
}

#[test]
fn commands_that_the_status_forbids_never_reach_the_engine() {
    let (mut m, control, id) = setup();
    assert_eq!(m.resume(&id), Err(ErrorCode::InvalidState));
    control.complete(TransferId(1));
    m.pump(T0);
    assert_eq!(m.pause(&id), Err(ErrorCode::InvalidState));
    assert_eq!(m.cancel(&id), Err(ErrorCode::InvalidState));
    assert_eq!(control.log(), ["add"]);
}

#[test]
fn unknown_download_ids_are_not_found() {
    let (mut m, _control, _id) = setup();
    assert_eq!(m.pause("d-missing"), Err(ErrorCode::NotFound));
    assert_eq!(m.resume("d-missing"), Err(ErrorCode::NotFound));
    assert_eq!(m.cancel("d-missing"), Err(ErrorCode::NotFound));
}

#[test]
fn an_unavailable_engine_fails_the_command_and_changes_nothing() {
    let (mut m, control, id) = setup();
    control.set_unavailable(Some(ErrorCode::EngineUnavailable));
    assert_eq!(m.pause(&id), Err(ErrorCode::EngineUnavailable));
    assert_eq!(
        m.add(DownloadKind::Http, spec(), T0),
        Err(ErrorCode::EngineUnavailable)
    );
    m.pump(T0);
    assert_eq!(status(&m, &id), DownloadStatus::Queued);
}

#[test]
fn a_download_the_server_names_takes_the_name_the_engine_reports() {
    let fake = FakeTransfer::new();
    let control = fake.control();
    let mut m = in_memory(fake);
    let unnamed = TransferSpec {
        urls: vec!["https://example.com/download.php?id=3".to_owned()],
        file_name: None,
        ..spec()
    };
    let id = m.add(DownloadKind::Http, unnamed, T0).unwrap();
    m.pump(T0);
    assert_eq!(m.get(&id).unwrap().file_name, None);
    control.named(TransferId(1), "report (1).pdf");
    m.pump(T0);
    assert_eq!(
        m.get(&id).unwrap().file_name.as_deref(),
        Some("report (1).pdf")
    );
    // A later snapshot that doesn't repeat the name keeps it.
    control.emit(TransferEvent::Changed {
        snapshot: TransferSnapshot {
            file_name: None,
            ..control.snapshot(TransferId(1))
        },
    });
    m.pump(T0);
    assert_eq!(
        m.get(&id).unwrap().file_name.as_deref(),
        Some("report (1).pdf")
    );
}

#[test]
fn events_for_unknown_transfers_are_ignored() {
    let (mut m, control, id) = setup();
    let mut stray = TransferSnapshot {
        id: TransferId(42),
        status: DownloadStatus::Completed,
        progress: m.get(&id).unwrap().progress.clone(),
        wasted_bytes: 0,
        error: None,
        verification: None,
        file_name: None,
        content_type: None,
        retry_at_ms: None,
        started_over: None,
        announced_mirrors: Vec::new(),
        sources: Vec::new(),
    };
    stray.progress.completed_bytes = 999;
    control.emit(TransferEvent::Changed { snapshot: stray });
    assert_eq!(m.pump(T0), 0);
    assert_eq!(status(&m, &id), DownloadStatus::Queued);
}

#[test]
fn torrent_statuses_from_a_direct_engine_become_unknown() {
    let (mut m, control, id) = setup();
    for s in [
        DownloadStatus::Seeding,
        DownloadStatus::FetchingMetadata,
        DownloadStatus::ChoosingFiles,
    ] {
        control.status(TransferId(1), s);
        m.pump(T0);
        assert_eq!(status(&m, &id), DownloadStatus::Unknown, "{s:?}");
    }
}

#[test]
fn a_confirmed_host_key_goes_to_the_engine_and_a_malformed_one_never_does() {
    let fake = FakeTransfer::new();
    let control = fake.control();
    let mut m = in_memory(fake);
    assert_eq!(
        m.trust_host_key("files.example.org", 22, "SHA256:abc+/def"),
        Ok(())
    );
    assert!(control
        .log()
        .contains(&"trust_host_key files.example.org:22 SHA256:abc+/def".to_owned()));
    for bad in ["", "abc", "MD5:aa:bb", "SHA256:", "SHA256:a b"] {
        assert_eq!(
            m.trust_host_key("files.example.org", 22, bad),
            Err(ErrorCode::InvalidInput),
            "{bad}"
        );
    }
    assert_eq!(
        m.trust_host_key("", 22, "SHA256:abc"),
        Err(ErrorCode::InvalidInput)
    );
}

#[test]
fn torrent_kinds_and_protocols_the_engine_lacks_are_refused() {
    let fake = FakeTransfer::with_capabilities(Capabilities {
        protocols: Capabilities::sample()
            .protocols
            .into_iter()
            .filter(|p| p.kind == DownloadKind::Http)
            .collect(),
        ..Capabilities::sample()
    });
    let control = fake.control();
    let mut m = in_memory(fake);
    for kind in [
        DownloadKind::Torrent,
        DownloadKind::Magnet,
        DownloadKind::Sftp,
    ] {
        assert_eq!(
            m.add(kind, spec(), T0),
            Err(ErrorCode::Unsupported),
            "{kind:?}"
        );
    }
    let mut no_url = spec();
    no_url.urls.clear();
    assert_eq!(
        m.add(DownloadKind::Http, no_url, T0),
        Err(ErrorCode::InvalidUrl)
    );
    assert!(control.log().is_empty());
}

#[test]
fn a_removed_event_detaches_the_transfer_and_keeps_the_record() {
    let (mut m, control, id) = setup();
    control.complete(TransferId(1));
    control.emit(TransferEvent::Removed { id: TransferId(1) });
    m.pump(T0);
    assert_eq!(status(&m, &id), DownloadStatus::Completed);
    // Later events for the forgotten transfer don't touch the record.
    control.status(TransferId(1), DownloadStatus::Downloading);
    assert_eq!(m.pump(T0), 0);
    assert_eq!(status(&m, &id), DownloadStatus::Completed);
}

#[test]
fn progress_fields_are_copied_exactly() {
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 7, None);
    m.pump(T0);
    assert_eq!(
        m.get(&id).unwrap().progress,
        Progress {
            completed_bytes: 7,
            total_bytes: None,
            download_speed_bps: 500_000,
            upload_speed_bps: 0,
            connections: 4,
            connection_detail: None,
        }
    );
}

/// The queue (#50), against the fake engine. A download is named by its file, so a test can
/// see which ones the engine was given and in what order.
mod queue {
    use super::*;
    use crate::queue::{QueueSettings, ScheduleSettings};
    use jiff::civil::{date, DateTime};

    fn named(name: &str) -> TransferSpec {
        TransferSpec {
            file_name: Some(name.to_owned()),
            ..spec()
        }
    }

    /// A manager that runs at most `max` downloads at once.
    fn queue_of(max: u32) -> (Manager, FakeControl) {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        m.set_queue_settings(QueueSettings {
            max_concurrent_downloads: max,
            ..QueueSettings::default()
        })
        .unwrap();
        (m, control)
    }

    fn add(m: &mut Manager, name: &str) -> String {
        m.add(DownloadKind::Http, named(name), T0).unwrap()
    }

    /// The files the engine was given, in order.
    fn started(control: &FakeControl) -> Vec<String> {
        let adds = control.log().iter().filter(|c| *c == "add").count() as u64;
        (1..=adds)
            .map(|n| control.spec(TransferId(n)).file_name.unwrap())
            .collect()
    }

    /// 2026-10-19 is a Monday.
    fn local(hour: i8, minute: i8) -> DateTime {
        date(2026, 10, 19).at(hour, minute, 0, 0)
    }

    #[test]
    fn no_more_than_the_limit_run_and_the_next_starts_when_one_ends() {
        let (mut m, control) = queue_of(2);
        let ids: Vec<String> = ["a", "b", "c", "d"]
            .iter()
            .map(|n| add(&mut m, n))
            .collect();
        m.pump(T0);
        assert_eq!(started(&control), ["a", "b"]);
        assert_eq!(status(&m, &ids[2]), DownloadStatus::Queued);
        control.complete(TransferId(1));
        m.pump(T0);
        assert_eq!(
            started(&control),
            ["a", "b", "c"],
            "a finished, so c starts"
        );
        let error = TransferError::new(FailureClass::Permanent, Some(404), "Not found");
        control.fail(TransferId(2), error);
        m.pump(T0);
        assert_eq!(
            started(&control),
            ["a", "b", "c", "d"],
            "a failure frees its slot too"
        );
    }

    /// #351: with nothing saved, 2 run at once, and a cancelled one frees its slot.
    #[test]
    fn by_default_two_run_at_once_and_a_cancel_frees_a_slot() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        let a = add(&mut m, "a");
        add(&mut m, "b");
        let c = add(&mut m, "c");
        m.pump(T0);
        assert_eq!(started(&control), ["a", "b"]);
        assert_eq!(status(&m, &c), DownloadStatus::Queued);
        m.cancel(&a).unwrap();
        m.pump(T0);
        assert_eq!(started(&control), ["a", "b", "c"], "a's slot went to c");
    }

    #[test]
    fn a_retrying_or_stalled_download_keeps_its_slot() {
        let (mut m, control) = queue_of(1);
        add(&mut m, "a");
        add(&mut m, "b");
        m.pump(T0);
        control.status(TransferId(1), DownloadStatus::Retrying);
        m.pump(T0);
        control.status(TransferId(1), DownloadStatus::Stalled);
        m.pump(T0);
        assert_eq!(started(&control), ["a"]);
    }

    #[test]
    fn a_paused_download_gives_its_slot_back_and_a_resumed_one_waits_for_a_slot() {
        let (mut m, control) = queue_of(1);
        let a = add(&mut m, "a");
        let b = add(&mut m, "b");
        m.pump(T0);
        m.pause(&a).unwrap();
        m.pump(T0);
        assert_eq!(status(&m, &a), DownloadStatus::Paused);
        assert_eq!(started(&control), ["a", "b"], "b takes a's slot");
        m.resume(&a).unwrap();
        m.pump(T0);
        assert_eq!(status(&m, &a), DownloadStatus::Queued, "waiting for a slot");
        assert!(!control.log().contains(&"resume 1".to_owned()));
        control.complete(TransferId(2));
        m.pump(T0);
        assert!(
            control.log().contains(&"resume 1".to_owned()),
            "b finished, so a goes on"
        );
        let _ = b;
    }

    #[test]
    fn a_move_changes_which_download_starts_next() {
        let (mut m, control) = queue_of(1);
        add(&mut m, "a");
        let b = add(&mut m, "b");
        let c = add(&mut m, "c");
        let d = add(&mut m, "d");
        m.pump(T0);
        // Waiting: b, c, d.
        m.move_download(&d, MoveDirection::Top).unwrap(); // d, b, c
        m.move_download(&b, MoveDirection::Bottom).unwrap(); // d, c, b
        m.move_download(&c, MoveDirection::Down).unwrap(); // d, b, c
        m.move_download(&b, MoveDirection::Up).unwrap(); // b, d, c
        for n in 1..=3 {
            control.complete(TransferId(n));
            m.pump(T0);
        }
        assert_eq!(started(&control), ["a", "b", "d", "c"]);
    }

    #[test]
    fn only_a_waiting_or_paused_download_can_move() {
        let (mut m, _control) = queue_of(1);
        let a = add(&mut m, "a");
        let b = add(&mut m, "b");
        m.pump(T0);
        assert_eq!(
            m.move_download(&a, MoveDirection::Bottom),
            Err(ErrorCode::InvalidState)
        );
        assert_eq!(
            m.move_download("d-9999", MoveDirection::Top),
            Err(ErrorCode::NotFound)
        );
        assert_eq!(m.move_download(&b, MoveDirection::Top), Ok(()));
    }

    #[test]
    fn added_paused_or_with_start_immediately_off_it_waits_for_a_resume() {
        let (mut m, control) = queue_of(3);
        let paused = m
            .add_with(
                DownloadKind::Http,
                named("a"),
                AddOptions {
                    start_at: None,
                    start_paused: true,
                    scheduled: false,
                    category_id: None,
                },
                T0,
            )
            .unwrap();
        m.set_queue_settings(QueueSettings {
            start_immediately: false,
            ..QueueSettings::default()
        })
        .unwrap();
        let later = add(&mut m, "b");
        m.pump(T0);
        assert_eq!(status(&m, &paused), DownloadStatus::Paused);
        assert_eq!(status(&m, &later), DownloadStatus::Paused);
        assert!(started(&control).is_empty(), "the engine was given neither");
        m.resume(&later).unwrap();
        m.pump(T0);
        assert_eq!(started(&control), ["b"]);
    }

    #[test]
    fn a_waiting_download_can_be_cancelled_without_the_engine() {
        let (mut m, control) = queue_of(1);
        add(&mut m, "a");
        let b = add(&mut m, "b");
        m.pump(T0);
        m.cancel(&b).unwrap();
        m.pump(T0);
        assert_eq!(status(&m, &b), DownloadStatus::Removed);
        control.complete(TransferId(1));
        m.pump(T0);
        assert_eq!(
            started(&control),
            ["a"],
            "a cancelled download never starts"
        );
    }

    /// While the schedule is on, every new download waits for its window (PO decision on #340);
    /// one added before it was turned on runs on.
    #[test]
    fn scheduled_downloads_start_when_the_window_opens_and_pause_when_it_closes() {
        let (mut m, control) = queue_of(3);
        m.tick(T0, local(1, 59));
        let before = add(&mut m, "before");
        m.pump(T0);
        m.set_queue_settings(QueueSettings {
            schedule: ScheduleSettings {
                enabled: true,
                ..ScheduleSettings::default()
            },
            max_concurrent_downloads: 3,
            ..QueueSettings::default()
        })
        .unwrap();
        let night = m
            .add_with(
                DownloadKind::Http,
                named("night"),
                AddOptions {
                    start_at: None,
                    start_paused: false,
                    scheduled: true,
                    category_id: None,
                },
                T0,
            )
            .unwrap();
        // Added from the app, which never asks for the schedule itself (#340).
        let later = add(&mut m, "later");
        m.tick(T0, local(1, 59));
        assert_eq!(started(&control), ["before"], "the window is closed");
        assert_eq!(status(&m, &night), DownloadStatus::Queued);
        assert_eq!(status(&m, &later), DownloadStatus::Queued);
        m.tick(T0, local(2, 0));
        assert_eq!(
            started(&control),
            ["before", "night", "later"],
            "02:00: the window opens"
        );
        m.tick(T0, local(7, 0));
        assert!(
            control.log().contains(&"pause 2".to_owned())
                && control.log().contains(&"pause 3".to_owned()),
            "07:00: it closes"
        );
        assert!(
            !control.log().contains(&"pause 1".to_owned()),
            "one added before the schedule was on runs on"
        );
        let _ = before;
    }

    /// Regression (#340, field session 2a): with the schedule on and its window closed, a new
    /// download from the app started at once. Turning the schedule off lets it start.
    #[test]
    fn a_download_added_while_the_schedule_is_on_waits_until_it_is_turned_off() {
        let (mut m, control) = queue_of(3);
        let on = QueueSettings {
            schedule: ScheduleSettings {
                enabled: true,
                ..ScheduleSettings::default()
            },
            ..QueueSettings::default()
        };
        m.set_queue_settings(on.clone()).unwrap();
        m.tick(T0, local(14, 40));
        let id = add(&mut m, "afternoon");
        m.tick(T0, local(14, 40));
        assert!(
            started(&control).is_empty(),
            "02:00 to 07:00 is closed at 14:40"
        );
        assert_eq!(status(&m, &id), DownloadStatus::Queued);
        m.set_queue_settings(QueueSettings {
            schedule: ScheduleSettings {
                enabled: false,
                ..on.schedule
            },
            ..on
        })
        .unwrap();
        m.tick(T0, local(14, 41));
        assert_eq!(
            started(&control),
            ["afternoon"],
            "no schedule, no window to wait for"
        );
    }

    #[test]
    fn pause_all_and_resume_all_cover_running_and_waiting_downloads() {
        let (mut m, control) = queue_of(1);
        let a = add(&mut m, "a");
        let b = add(&mut m, "b");
        m.pump(T0);
        m.pause_all().unwrap();
        m.pump(T0);
        assert_eq!(status(&m, &a), DownloadStatus::Paused);
        assert_eq!(status(&m, &b), DownloadStatus::Paused);
        assert_eq!(started(&control), ["a"], "b didn't take a's slot");
        m.resume_all().unwrap();
        m.pump(T0);
        assert!(
            control.log().contains(&"resume 1".to_owned()),
            "a, first in the queue"
        );
        assert_eq!(status(&m, &b), DownloadStatus::Queued);
    }

    /// Since #58, an engine that is unavailable leaves waiting downloads waiting
    /// (`engine_loss::while_the_engine_is_unavailable_waiting_downloads_keep_waiting`); any other
    /// refusal still fails the download.
    #[test]
    fn a_waiting_download_the_engine_refuses_fails_with_the_reason_and_frees_its_turn() {
        let (mut m, control) = queue_of(1);
        add(&mut m, "a");
        let b = add(&mut m, "b");
        let c = add(&mut m, "c");
        m.pump(T0);
        control.refuse_file_name("b", ErrorCode::FileExists);
        control.complete(TransferId(1));
        m.pump(T0);
        let r = m.get(&b).unwrap();
        assert_eq!(r.status, DownloadStatus::Failed);
        let message = r.error.as_ref().map(|e| e.message.as_str());
        assert_eq!(message, Some(ErrorCode::FileExists.user_message()));
        assert_eq!(control.spec(TransferId(2)).file_name.as_deref(), Some("c"));
        assert_eq!(
            m.queue().into_iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![c]
        );
    }

    #[test]
    fn the_queue_to_save_is_its_order_with_the_scheduled_flags() {
        let (mut m, control) = queue_of(1);
        let a = add(&mut m, "a");
        let b = add(&mut m, "b");
        let c = m
            .add_with(
                DownloadKind::Http,
                named("c"),
                AddOptions {
                    start_at: None,
                    start_paused: false,
                    scheduled: true,
                    category_id: None,
                },
                T0,
            )
            .unwrap();
        m.move_download(&c, MoveDirection::Top).unwrap();
        let entry = |id: &String, scheduled| QueueEntry {
            start_at: None,
            start_at_utc_offset: None,
            id: id.clone(),
            scheduled,
        };
        // a runs, so it stays first: a move reorders only the waiting ones.
        assert_eq!(
            m.queue(),
            [entry(&a, false), entry(&c, true), entry(&b, false)]
        );
        control.complete(TransferId(1));
        m.pump(T0);
        assert_eq!(
            m.queue(),
            [entry(&c, true), entry(&b, false)],
            "a finished and left it"
        );
    }

    #[test]
    fn a_profile_sets_the_engines_limits_and_caps_new_downloads() {
        use crate::performance::{PerformanceProfile, PerformanceSettings};
        use crate::transfer::EngineLimits;
        let (mut m, control) = queue_of(3);
        let profile = |profile| PerformanceSettings {
            profile,
            ..PerformanceSettings::default()
        };
        let asking = |name: &str, connections| TransferSpec {
            max_connections: connections,
            ..named(name)
        };
        assert_eq!(m.connections_for_new_downloads(), 8, "Balanced by default");
        m.set_performance(profile(PerformanceProfile::Maximum))
            .unwrap();
        assert_eq!(control.engine_limits().max_connections_per_host, 16);
        assert_eq!(m.connections_for_new_downloads(), 16);
        m.add(DownloadKind::Http, asking("a", 16), T0).unwrap();
        assert_eq!(
            control.spec(TransferId(1)).max_connections,
            16,
            "Maximum allows it"
        );
        m.set_performance(profile(PerformanceProfile::Conservative))
            .unwrap();
        assert_eq!(
            control.engine_limits(),
            EngineLimits {
                max_connections_per_host: 2,
                min_segment_bytes: 20 << 20
            }
        );
        m.add(DownloadKind::Http, asking("b", 16), T0).unwrap();
        assert_eq!(
            control.spec(TransferId(2)).max_connections,
            2,
            "Conservative caps it"
        );
        let mut bad = profile(PerformanceProfile::Custom);
        bad.custom.max_connections_per_server = 0;
        let log = control.log().len();
        assert_eq!(m.set_performance(bad), Err(ErrorCode::InvalidInput));
        assert_eq!(control.log().len(), log, "nothing reached the engine");
    }

    #[test]
    fn a_new_limit_applies_at_once() {
        let (mut m, control) = queue_of(1);
        for n in ["a", "b", "c", "d"] {
            add(&mut m, n);
        }
        m.pump(T0);
        assert_eq!(started(&control), ["a"]);
        m.set_queue_settings(QueueSettings {
            max_concurrent_downloads: 3,
            ..QueueSettings::default()
        })
        .unwrap();
        assert_eq!(started(&control), ["a", "b", "c"], "two more at once");
        m.set_queue_settings(QueueSettings {
            max_concurrent_downloads: 1,
            ..QueueSettings::default()
        })
        .unwrap();
        assert!(
            !control.log().iter().any(|c| c.starts_with("pause")),
            "a lower limit lets the running ones finish, as aria2 did for V1"
        );
        let invalid = QueueSettings {
            max_concurrent_downloads: 0,
            ..QueueSettings::default()
        };
        assert_eq!(m.set_queue_settings(invalid), Err(ErrorCode::InvalidInput));
    }
}

/// Metalink downloads (#54).
mod metalink {
    use super::*;
    use crate::metalink::parse;

    fn document() -> Metalink {
        parse(xml().as_bytes()).unwrap()
    }

    fn xml() -> String {
        format!(
            "<metalink xmlns=\"urn:ietf:params:xml:ns:metalink\">\
             <file name=\"disc/image.iso\"><size>2048</size>\
             <hash type=\"sha-256\">{a}</hash>\
             <pieces length=\"1024\" type=\"sha-256\"><hash>{b}</hash><hash>{c}</hash></pieces>\
             <url priority=\"2\">https://b.example.com/image.iso</url>\
             <url priority=\"1\">ftp://a.example.com/image.iso</url></file>\
             <file name=\"readme.txt\"><url>ftp://example.com/readme.txt</url></file>\
             </metalink>",
            a = "a".repeat(64),
            b = "b".repeat(64),
            c = "c".repeat(64),
        )
    }

    fn with_metalink() -> Capabilities {
        Capabilities {
            metalink: true,
            ..Capabilities::sample()
        }
    }

    fn manager(capabilities: Capabilities, enabled: bool) -> (Manager, FakeControl) {
        let fake = FakeTransfer::with_capabilities(capabilities);
        let control = fake.control();
        let mut m = in_memory(fake);
        m.set_metalink_enabled(enabled);
        (m, control)
    }

    fn folder(test: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("v2-mgr-metalink-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn selection(directory: &std::path::Path, files: Option<Vec<usize>>) -> MetalinkSelection {
        MetalinkSelection {
            directory: directory.to_path_buf(),
            files,
            limits: Limits::default(),
        }
    }

    #[test]
    fn metalink_is_refused_while_it_is_turned_off() {
        let dir = folder("off");
        let (mut m, control) = manager(with_metalink(), false);
        let all = selection(&dir, None);
        assert_eq!(
            m.add_metalink(&document(), &all, AddOptions::default(), T0),
            Err(ErrorCode::ProtocolDisabled)
        );
        // The same gate for a download added as Metalink directly.
        assert_eq!(
            m.add(DownloadKind::Metalink, spec(), T0),
            Err(ErrorCode::ProtocolDisabled)
        );
        assert!(control.log().is_empty());
        assert!(!dir.join("disc").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_engine_without_metalink_refuses_it() {
        let dir = folder("unsupported");
        let (mut m, control) = manager(Capabilities::sample(), true);
        assert_eq!(
            m.add_metalink(
                &document(),
                &selection(&dir, None),
                AddOptions::default(),
                T0
            ),
            Err(ErrorCode::Unsupported)
        );
        assert!(control.log().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_file_becomes_a_download_in_its_subfolder_with_its_sources_and_hashes() {
        let dir = folder("all");
        let (mut m, control) = manager(with_metalink(), true);
        let ids = m
            .add_metalink(
                &document(),
                &selection(&dir, None),
                AddOptions::default(),
                T0,
            )
            .unwrap();
        assert_eq!(ids.len(), 2);
        let image = m.get(&ids[0]).unwrap();
        assert_eq!(image.kind, DownloadKind::Metalink);
        assert_eq!(image.source_url, "ftp://a.example.com/image.iso");
        assert_eq!(image.file_name.as_deref(), Some("image.iso"));
        assert_eq!(PathBuf::from(&image.directory), dir.join("disc"));
        assert!(dir.join("disc").is_dir());
        let spec = control.spec(TransferId(1));
        assert_eq!(
            spec.urls,
            [
                "ftp://a.example.com/image.iso",
                "https://b.example.com/image.iso"
            ]
        );
        assert_eq!(spec.directory, dir.join("disc"));
        assert_eq!(spec.file_name.as_deref(), Some("image.iso"));
        assert_eq!(spec.checksum, document().files[0].checksum);
        assert_eq!(spec.pieces, document().files[0].pieces);
        assert_eq!(spec.max_connections, m.connections_for_new_downloads());
        assert_eq!(spec.credentials, None);
        assert!(spec.headers.is_empty());
        let readme = m.get(&ids[1]).unwrap();
        assert_eq!(readme.file_name.as_deref(), Some("readme.txt"));
        assert_eq!(PathBuf::from(&readme.directory), dir);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_the_selected_files_are_added() {
        let dir = folder("selected");
        let (mut m, _control) = manager(with_metalink(), true);
        let one = selection(&dir, Some(vec![1]));
        let ids = m
            .add_metalink(&document(), &one, AddOptions::default(), T0)
            .unwrap();
        assert_eq!(ids.len(), 1);
        assert_eq!(
            m.get(&ids[0]).unwrap().file_name.as_deref(),
            Some("readme.txt")
        );
        assert!(!dir.join("disc").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_selection_that_names_no_file_or_one_twice_is_refused() {
        let dir = folder("bad-selection");
        let (mut m, control) = manager(with_metalink(), true);
        for files in [vec![], vec![2], vec![0, 0]] {
            let bad = selection(&dir, Some(files.clone()));
            assert_eq!(
                m.add_metalink(&document(), &bad, AddOptions::default(), T0),
                Err(ErrorCode::InvalidInput),
                "{files:?}"
            );
        }
        assert!(control.log().is_empty());
        assert!(m.queue().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sources_the_engine_cant_fetch_are_dropped() {
        let dir = folder("http-only");
        let mut http_only = with_metalink();
        http_only.protocols.retain(|p| p.kind == DownloadKind::Http);
        let (mut m, control) = manager(http_only, true);
        let image = selection(&dir, Some(vec![0]));
        let ids = m
            .add_metalink(&document(), &image, AddOptions::default(), T0)
            .unwrap();
        assert_eq!(
            m.get(&ids[0]).unwrap().source_url,
            "https://b.example.com/image.iso"
        );
        assert_eq!(
            control.spec(TransferId(1)).urls,
            ["https://b.example.com/image.iso"]
        );
        // readme.txt has only an FTP source.
        let readme = selection(&dir, Some(vec![1]));
        assert_eq!(
            m.add_metalink(&document(), &readme, AddOptions::default(), T0),
            Err(ErrorCode::Unsupported)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A link added as any download, which the server names `file_name`.
    fn link(m: &mut Manager, dir: &std::path::Path) -> String {
        let spec = TransferSpec {
            urls: vec!["https://example.com/get?id=1".to_owned()],
            directory: dir.to_path_buf(),
            file_name: None,
            ..spec()
        };
        m.add(DownloadKind::Http, spec, T0).unwrap()
    }

    #[test]
    fn a_finished_link_to_a_metalink_file_adds_the_files_it_lists() {
        let dir = folder("follow");
        let (mut m, control) = manager(with_metalink(), true);
        let id = link(&mut m, &dir);
        std::fs::write(dir.join("files.meta4"), xml()).unwrap();
        control.named(TransferId(1), "files.meta4");
        control.complete(TransferId(1));
        m.pump(T0 + 1);
        // The Metalink file itself stays a completed download, on disk.
        assert_eq!(status(&m, &id), DownloadStatus::Completed);
        assert!(dir.join("files.meta4").is_file());
        let queue: Vec<String> = m.queue().into_iter().map(|e| e.id).collect();
        assert_eq!(queue.len(), 2, "{queue:?}");
        let image = m.get(&queue[0]).unwrap();
        assert_eq!(image.kind, DownloadKind::Metalink);
        assert_eq!(image.file_name.as_deref(), Some("image.iso"));
        assert_eq!(PathBuf::from(&image.directory), dir.join("disc"));
        assert_eq!(
            control.spec(TransferId(2)).pieces,
            document().files[0].pieces
        );
        assert_eq!(
            m.get(&queue[1]).unwrap().file_name.as_deref(),
            Some("readme.txt")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_link_is_known_as_metalink_by_its_media_type_too() {
        for media_type in ["application/metalink4+xml", "application/metalink+xml"] {
            let dir = folder("follow-type");
            let (mut m, control) = manager(with_metalink(), true);
            link(&mut m, &dir);
            std::fs::write(dir.join("get"), xml()).unwrap();
            control.named(TransferId(1), "get");
            control.typed(TransferId(1), media_type);
            control.complete(TransferId(1));
            m.pump(T0 + 1);
            assert_eq!(m.queue().len(), 2, "{media_type}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn while_metalink_is_off_a_metalink_file_is_just_a_file() {
        let dir = folder("follow-off");
        let (mut m, control) = manager(with_metalink(), false);
        let id = link(&mut m, &dir);
        std::fs::write(dir.join("files.meta4"), xml()).unwrap();
        control.named(TransferId(1), "files.meta4");
        control.complete(TransferId(1));
        m.pump(T0 + 1);
        assert_eq!(status(&m, &id), DownloadStatus::Completed);
        assert!(m.queue().is_empty());
        assert_eq!(control.log(), ["add"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_metalink_file_that_cant_be_used_fails_with_the_reason() {
        let dir = folder("follow-bad");
        let (mut m, control) = manager(with_metalink(), true);
        let id = link(&mut m, &dir);
        std::fs::write(dir.join("files.meta4"), "<rss/>").unwrap();
        control.named(TransferId(1), "files.meta4");
        control.complete(TransferId(1));
        m.pump(T0 + 1);
        let r = m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Failed);
        let error = r.error.as_ref().unwrap();
        assert_eq!(error.class, FailureClass::Permanent);
        assert!(error.message.contains("Metalink"), "{}", error.message);
        assert_eq!(r.completed_at_ms, None);
        assert!(m.queue().is_empty());
        // The file the user downloaded is kept.
        assert!(dir.join("files.meta4").is_file());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_metalink_file_listed_in_a_metalink_is_not_followed_again() {
        let dir = folder("follow-nested");
        let (mut m, control) = manager(with_metalink(), true);
        let nested = parse(
            b"<metalink xmlns=\"urn:ietf:params:xml:ns:metalink\"><file name=\"inner.meta4\">\
              <url>https://example.com/inner.meta4</url></file></metalink>",
        )
        .unwrap();
        let ids = m
            .add_metalink(&nested, &selection(&dir, None), AddOptions::default(), T0)
            .unwrap();
        std::fs::write(dir.join("inner.meta4"), xml()).unwrap();
        control.complete(TransferId(1));
        m.pump(T0 + 1);
        assert_eq!(status(&m, &ids[0]), DownloadStatus::Completed);
        assert!(m.queue().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_refused_file_takes_back_the_files_added_before_it() {
        let dir = folder("rollback");
        let (mut m, control) = manager(with_metalink(), true);
        control.refuse_file_name("readme.txt", ErrorCode::FileExists);
        assert_eq!(
            m.add_metalink(
                &document(),
                &selection(&dir, None),
                AddOptions::default(),
                T0
            ),
            Err(ErrorCode::FileExists)
        );
        m.pump(T0);
        assert!(m.queue().is_empty());
        assert!(
            control.log().contains(&"cancel 1".to_owned()),
            "{:?}",
            control.log()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A request for the Metalink file at `path`, into `dir` (#222).
    fn local(path: &std::path::Path, dir: &std::path::Path) -> crate::manager::adding::AddRequest {
        crate::manager::adding::AddRequest {
            metalink_files: vec![path.to_string_lossy().into_owned()],
            directory: Some(dir.to_string_lossy().into_owned()),
            ..Default::default()
        }
    }

    #[test]
    fn a_metalink_file_on_this_computer_adds_every_file_it_lists() {
        use crate::manager::adding::AddOutcome;
        let dir = folder("local");
        let file = dir.join("release.meta4");
        std::fs::write(&file, xml()).unwrap();
        let (mut m, _control) = manager(with_metalink(), true);
        let results = m.add_request(&local(&file, &dir), T0).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source, file.to_string_lossy());
        let AddOutcome::MetalinkAdded { ids } = &results[0].outcome else {
            panic!("{:?}", results[0].outcome);
        };
        let names: Vec<_> = ids
            .iter()
            .map(|id| m.get(id).unwrap().file_name.clone().unwrap())
            .collect();
        assert_eq!(names, ["image.iso", "readme.txt"], "in the file's order");
        assert_eq!(
            PathBuf::from(&m.get(&ids[0]).unwrap().directory),
            dir.join("disc"),
            "in the subfolder it names, inside the chosen folder"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_metalink_file_on_this_computer_is_refused_while_metalink_is_off() {
        use crate::manager::adding::AddOutcome;
        let dir = folder("local-off");
        let file = dir.join("release.meta4");
        std::fs::write(&file, xml()).unwrap();
        let (mut m, control) = manager(with_metalink(), false);
        let results = m.add_request(&local(&file, &dir), T0).unwrap();
        assert_eq!(
            results[0].outcome,
            AddOutcome::Failed {
                code: ErrorCode::ProtocolDisabled
            }
        );
        assert!(control.log().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_metalink_or_meta4_file_is_read_as_one() {
        use crate::manager::adding::AddOutcome;
        let dir = folder("local-name");
        let file = dir.join("release.xml");
        std::fs::write(&file, xml()).unwrap();
        let (mut m, control) = manager(with_metalink(), true);
        let results = m.add_request(&local(&file, &dir), T0).unwrap();
        assert_eq!(
            results[0].outcome,
            AddOutcome::Failed {
                code: ErrorCode::InvalidInput
            }
        );
        assert!(control.log().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// The records the manager keeps in the database (#58): what a restart brings back.
mod persistence {
    use super::super::persist::PROGRESS_SAVE_MS;
    use super::*;
    use crate::transfer::{Checkpoint, Checksum, Credentials, HashAlgorithm, Header};

    fn stored(db: &Database, id: &str) -> StoredDownload {
        db.downloads()
            .unwrap()
            .into_iter()
            .find(|d| d.id == id)
            .expect("the download is stored")
    }

    fn with_database() -> (Manager, FakeControl, Arc<Database>) {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let db = Arc::new(Database::open_in_memory().unwrap());
        (
            Manager::open(Box::new(fake), Arc::clone(&db)).unwrap(),
            control,
            db,
        )
    }

    #[test]
    fn a_downloading_download_shows_its_time_left_after_three_seconds_and_none_once_paused() {
        // #330: worked out here, so the window only shows it.
        let (mut m, control, _db) = with_database();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        m.pump(T0);
        for s in 0..=10u64 {
            control.progress(TransferId(1), s * 1_000_000, Some(100_000_000));
            m.pump(T0 + 1_000 + s * 1_000);
            if s < 3 {
                assert_eq!(m.get(&id).unwrap().seconds_left, None, "after {s} s");
            }
        }
        let left = m
            .get(&id)
            .unwrap()
            .seconds_left
            .expect("a figure after 10 s");
        assert!(
            (89..=91).contains(&left),
            "{left} s left of 100 MB at 1 MB/s, 10 MB done"
        );
        m.pause(&id).unwrap();
        m.pump(T0 + 12_000);
        assert_eq!(m.get(&id).unwrap().seconds_left, None);
    }

    #[test]
    fn which_sources_served_a_download_is_kept_and_survives_a_restart() {
        // #564 (PO decision "Keep it"): the details of a finished download still say which
        // mirrors served it, after a restart too.
        use crate::domain::{SourceUse, SourceUseState};
        let (mut m, control, db) = with_database();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        m.pump(T0);
        let sources = vec![
            SourceUse {
                host: "example.com".to_owned(),
                lead: true,
                unencrypted: false,
                state: SourceUseState::Used,
                reason: None,
                bytes: 3_000,
            },
            SourceUse {
                host: "mirror.example.org".to_owned(),
                lead: false,
                unencrypted: false,
                state: SourceUseState::Unproven,
                reason: None,
                bytes: 0,
            },
        ];
        control.emit(TransferEvent::Changed {
            snapshot: TransferSnapshot {
                status: DownloadStatus::Downloading,
                sources: sources.clone(),
                ..control.snapshot(TransferId(1))
            },
        });
        m.pump(T0 + 1_000);
        assert_eq!(m.get(&id).unwrap().sources, sources);
        control.complete(TransferId(1));
        m.pump(T0 + 2_000);
        assert_eq!(m.get(&id).unwrap().sources, sources, "kept once finished");
        let again = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&db)).unwrap();
        assert_eq!(again.get(&id).unwrap().sources, sources);
    }

    #[test]
    fn when_it_started_and_its_average_speed_are_shown_and_survive_a_restart() {
        // #59, V1's "Started" and "Avg. speed" columns.
        let (mut m, control, db) = with_database();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        m.pump(T0);
        assert_eq!(
            m.get(&id).unwrap().started_at_ms,
            None,
            "queued isn't started"
        );
        control.progress(TransferId(1), 0, Some(4_000_000));
        m.pump(T0 + 1_000);
        control.progress(TransferId(1), 2_000_000, Some(4_000_000));
        m.pump(T0 + 3_000);
        let r = m.get(&id).unwrap();
        assert_eq!(r.started_at_ms, Some(T0 + 1_000));
        assert_eq!(r.average_speed_bps, Some(1_000_000));
        m.pause(&id).unwrap();
        m.pump(T0 + 3_000);

        let again = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&db)).unwrap();
        let r = again.get(&id).unwrap();
        assert_eq!(r.started_at_ms, Some(T0 + 1_000));
        assert_eq!(r.average_speed_bps, Some(1_000_000));
    }

    #[test]
    fn an_added_download_is_stored_with_what_it_needs_to_restart_and_no_secret() {
        let (mut m, _control, db) = with_database();
        let checksum = Checksum {
            algorithm: HashAlgorithm::Sha256,
            hex: "ab".repeat(32),
        };
        let mut s = spec();
        s.urls = vec![
            "https://example.com/files/a.zip?token=t1".to_owned(),
            "https://mirror.example.net/a.zip".to_owned(),
        ];
        s.credentials = Some(Credentials {
            user_name: "user-secret".to_owned(),
            password: "password-secret".into(),
        });
        s.headers = vec![Header {
            name: "Cookie".to_owned(),
            value: "cookie-secret".into(),
        }];
        s.referrer = Some("https://example.com/page?session=referrer-secret#top".to_owned());
        s.user_agent = Some("Agent/1".to_owned());
        s.checksum = Some(checksum.clone());
        s.limits.max_download_bps = Some(64 * 1024);
        let id = m.add(DownloadKind::Http, s, T0).unwrap();

        let d = stored(&db, &id);
        assert_eq!(d.engine, Stored::Known(Engine::Velocity));
        assert_eq!(d.kind, Stored::Known(DownloadKind::Http));
        assert_eq!(d.status, Stored::Known(DownloadStatus::Queued));
        assert_eq!(d.source_url, "https://example.com/files/a.zip?token=t1");
        assert_eq!(d.directory, "downloads");
        assert_eq!(d.file_name.as_deref(), Some("a.zip"));
        assert_eq!(d.created_at_ms, T0);
        assert!(d.has_sensitive_options, "it had a login and headers");
        let options = d.options.known().expect("options this build reads").clone();
        assert_eq!(
            options.urls,
            vec![
                "https://example.com/files/a.zip?token=t1".to_owned(),
                "https://mirror.example.net/a.zip".to_owned(),
            ]
        );
        assert_eq!(options.max_connections, 4);
        assert_eq!(options.max_download_bps, Some(64 * 1024));
        assert_eq!(options.user_agent.as_deref(), Some("Agent/1"));
        assert_eq!(
            options.referrer.as_deref(),
            Some("https://example.com/page"),
            "a referrer keeps no query or fragment"
        );
        assert_eq!(options.checksum, Some(checksum));
        let row = format!("{d:?}");
        for secret in [
            "user-secret",
            "password-secret",
            "cookie-secret",
            "referrer-secret",
        ] {
            assert!(!row.contains(secret), "{secret} reached the database");
        }
    }

    #[test]
    fn what_the_engine_reports_is_stored_and_completion_once() {
        let (mut m, control, db) = with_database();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        control.named(TransferId(1), "server-name.zip");
        control.progress(TransferId(1), 1024, Some(4096));
        m.pump(T0 + 1);
        let d = stored(&db, &id);
        assert_eq!(d.status, Stored::Known(DownloadStatus::Downloading));
        assert_eq!(d.file_name.as_deref(), Some("server-name.zip"));
        assert_eq!((d.completed_bytes, d.total_bytes), (1024, Some(4096)));
        assert_eq!(d.error, None);
        assert_eq!(d.verification, None);

        control.complete(TransferId(1));
        m.pump(T0 + 2);
        let d = stored(&db, &id);
        assert_eq!(d.status, Stored::Known(DownloadStatus::Completed));
        assert_eq!((d.completed_bytes, d.total_bytes), (4096, Some(4096)));
        assert_eq!(
            d.verification,
            Some(Stored::Known(Verification::SizeVerified))
        );
        assert_eq!(d.completed_at_ms, Some(T0 + 2));
    }

    #[test]
    fn a_failure_is_stored_with_its_error() {
        let (mut m, control, db) = with_database();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        let error = TransferError::new(FailureClass::Permanent, Some(404), "Not found");
        control.fail(TransferId(1), error.clone());
        m.pump(T0 + 1);
        let d = stored(&db, &id);
        assert_eq!(d.status, Stored::Known(DownloadStatus::Failed));
        assert_eq!(d.error, Some(Stored::Known(error)));
    }

    #[test]
    fn progress_alone_is_saved_at_most_every_few_seconds_and_a_status_change_at_once() {
        let (mut m, control, db) = with_database();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        control.progress(TransferId(1), 1000, Some(100_000));
        m.pump(T0 + 1);
        assert_eq!(stored(&db, &id).completed_bytes, 1000, "the status changed");
        control.progress(TransferId(1), 2000, Some(100_000));
        m.pump(T0 + 1 + PROGRESS_SAVE_MS - 1);
        assert_eq!(
            stored(&db, &id).completed_bytes,
            1000,
            "too soon to save again"
        );
        control.progress(TransferId(1), 3000, Some(100_000));
        m.pump(T0 + 1 + PROGRESS_SAVE_MS);
        assert_eq!(stored(&db, &id).completed_bytes, 3000);
        control.progress(TransferId(1), 4000, Some(100_000));
        m.pump(T0 + 2 + PROGRESS_SAVE_MS);
        control.status(TransferId(1), DownloadStatus::Stalled);
        m.pump(T0 + 3 + PROGRESS_SAVE_MS);
        let d = stored(&db, &id);
        assert_eq!(d.status, Stored::Known(DownloadStatus::Stalled));
        assert_eq!(d.completed_bytes, 4000, "saved with the status change");
    }

    #[test]
    fn what_the_manager_decides_itself_is_stored() {
        let (mut m, _control, db) = with_database();
        m.set_queue_settings(crate::queue::QueueSettings {
            max_concurrent_downloads: 1,
            ..crate::queue::QueueSettings::default()
        })
        .unwrap();
        let _running = m.add(DownloadKind::Http, spec(), T0).unwrap();
        let waiting = m
            .add(
                DownloadKind::Http,
                TransferSpec {
                    file_name: Some("b.zip".to_owned()),
                    ..spec()
                },
                T0,
            )
            .unwrap();
        let other = m
            .add(
                DownloadKind::Http,
                TransferSpec {
                    file_name: Some("c.zip".to_owned()),
                    ..spec()
                },
                T0,
            )
            .unwrap();
        m.pause(&waiting).unwrap();
        assert_eq!(
            stored(&db, &waiting).status,
            Stored::Known(DownloadStatus::Paused)
        );
        m.resume(&waiting).unwrap();
        assert_eq!(
            stored(&db, &waiting).status,
            Stored::Known(DownloadStatus::Queued)
        );
        m.cancel(&other).unwrap();
        assert_eq!(
            stored(&db, &other).status,
            Stored::Known(DownloadStatus::Removed)
        );
        m.pause_all().unwrap();
        assert_eq!(
            stored(&db, &waiting).status,
            Stored::Known(DownloadStatus::Paused)
        );
    }

    #[test]
    fn the_queue_is_stored_whenever_it_changes() {
        let (mut m, control, db) = with_database();
        m.set_queue_settings(crate::queue::QueueSettings {
            max_concurrent_downloads: 1,
            ..crate::queue::QueueSettings::default()
        })
        .unwrap();
        let a = m.add(DownloadKind::Http, spec(), T0).unwrap();
        let b = m
            .add(
                DownloadKind::Http,
                TransferSpec {
                    file_name: Some("b.zip".to_owned()),
                    ..spec()
                },
                T0,
            )
            .unwrap();
        let c = m
            .add_with(
                DownloadKind::Http,
                TransferSpec {
                    file_name: Some("c.zip".to_owned()),
                    ..spec()
                },
                AddOptions {
                    start_at: None,
                    start_paused: false,
                    scheduled: true,
                    category_id: None,
                },
                T0,
            )
            .unwrap();
        assert_eq!(db.queue().unwrap(), m.queue());
        m.move_download(&c, MoveDirection::Top).unwrap();
        assert_eq!(db.queue().unwrap(), m.queue());
        assert_eq!(db.queue().unwrap()[1].id, c);
        assert!(db.queue().unwrap()[1].scheduled);
        control.complete(TransferId(1));
        m.pump(T0 + 1);
        let ids: Vec<String> = db.queue().unwrap().into_iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![c, b], "a finished download leaves the queue");
        assert!(!ids.contains(&a));
    }

    #[test]
    fn checkpoints_are_stored_and_dropped_once_the_download_completes() {
        let (mut m, control, db) = with_database();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        let checkpoint = Checkpoint {
            format: crate::transfer::CHECKPOINT_FORMAT,
            source: "https://example.com/files/a.zip".to_owned(),
            total: 4096,
            etag: Some("\"v1\"".to_owned()),
            last_modified: None,
            content_encoding: None,
            durable: vec![(0, 1024)],
        };
        control.emit(TransferEvent::Checkpoint {
            id: TransferId(1),
            checkpoint: checkpoint.clone(),
        });
        m.pump(T0 + 1);
        assert_eq!(db.checkpoint(&id), Ok(Some(Stored::Known(checkpoint))));
        control.progress(TransferId(1), 1024, Some(4096));
        control.complete(TransferId(1));
        m.pump(T0 + 2);
        assert_eq!(db.checkpoint(&id), Ok(None));
    }

    #[test]
    fn a_failed_download_keeps_its_checkpoint_for_a_retry_and_a_cancelled_one_loses_it() {
        let (mut m, control, db) = with_database();
        let failed = m.add(DownloadKind::Http, spec(), T0).unwrap();
        let cancelled = m
            .add(
                DownloadKind::Http,
                TransferSpec {
                    file_name: Some("b.zip".to_owned()),
                    ..spec()
                },
                T0,
            )
            .unwrap();
        for n in [1, 2] {
            control.emit(TransferEvent::Checkpoint {
                id: TransferId(n),
                checkpoint: Checkpoint {
                    format: crate::transfer::CHECKPOINT_FORMAT,
                    source: "https://example.com/files/a.zip".to_owned(),
                    total: 4096,
                    etag: None,
                    last_modified: None,
                    content_encoding: None,
                    durable: vec![(0, 1024)],
                },
            });
        }
        m.pump(T0 + 1);
        control.fail(
            TransferId(1),
            TransferError::new(FailureClass::Transient, Some(503), "Unavailable"),
        );
        m.cancel(&cancelled).unwrap();
        m.pump(T0 + 2);
        assert!(db.checkpoint(&failed).unwrap().is_some());
        assert_eq!(db.checkpoint(&cancelled), Ok(None));
    }

    #[test]
    fn a_failed_save_is_reported_and_the_download_goes_on() {
        let (mut m, control, db) = with_database();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        // The record is gone from under the manager: its saves now fail.
        db.delete_download(&id).unwrap();
        control.progress(TransferId(1), 1024, Some(4096));
        m.pump(T0 + 1);
        assert_eq!(status(&m, &id), DownloadStatus::Downloading);
        assert_eq!(m.storage_error().map(|e| e.code), Some(ErrorCode::NotFound));
    }

    #[test]
    fn a_download_the_engine_refuses_is_not_stored() {
        let (mut m, control, db) = with_database();
        control.refuse_file_name("a.zip", ErrorCode::FileExists);
        assert_eq!(
            m.add(DownloadKind::Http, spec(), T0),
            Err(ErrorCode::FileExists)
        );
        assert_eq!(db.downloads().unwrap(), Vec::new());
    }
}

/// Bringing the downloads back when the app starts (#58): the records, the queue and the
/// checkpoints the database kept.
mod recovery {
    use super::*;
    use crate::database::{NewDownload, QueueEntry};
    use crate::queue::QueueSettings;
    use crate::transfer::{Checkpoint, Credentials, Header, Resume, SshKey, CHECKPOINT_FORMAT};

    fn named(name: &str) -> TransferSpec {
        TransferSpec {
            file_name: Some(name.to_owned()),
            ..spec()
        }
    }

    fn checkpoint() -> Checkpoint {
        Checkpoint {
            format: CHECKPOINT_FORMAT,
            source: "https://example.com/files/a.zip".to_owned(),
            total: 4096,
            etag: Some("\"v1\"".to_owned()),
            last_modified: None,
            content_encoding: None,
            durable: vec![(0, 1024)],
        }
    }

    /// The app starting again over `db`, with a new engine.
    fn restart(db: &Arc<Database>, max: u32) -> (Manager, FakeControl) {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = Manager::open(Box::new(fake), Arc::clone(db)).expect("opens");
        m.set_queue_settings(QueueSettings {
            max_concurrent_downloads: max,
            ..QueueSettings::default()
        })
        .unwrap();
        (m, control)
    }

    #[test]
    fn downloads_come_back_with_their_ids_statuses_and_progress_and_unfinished_ones_resume() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (done, running, paused) = {
            let (mut m, control) = restart(&db, 1);
            let done = m.add(DownloadKind::Http, named("done.zip"), T0).unwrap();
            control.progress(TransferId(1), 4096, Some(4096));
            control.complete(TransferId(1));
            m.pump(T0 + 1);
            let running = m
                .add(
                    DownloadKind::Http,
                    TransferSpec {
                        file_name: None,
                        ..spec()
                    },
                    T0 + 2,
                )
                .unwrap();
            let paused = m
                .add(DownloadKind::Http, named("paused.zip"), T0 + 3)
                .unwrap();
            m.pause(&paused).unwrap();
            control.named(TransferId(2), "server.zip");
            control.progress(TransferId(2), 1024, Some(4096));
            control.emit(TransferEvent::Checkpoint {
                id: TransferId(2),
                checkpoint: checkpoint(),
            });
            m.pump(T0 + 4);
            (done, running, paused)
        };

        let (mut m, control) = restart(&db, 1);
        let r = m.get(&done).unwrap();
        assert_eq!(r.status, DownloadStatus::Completed);
        assert_eq!(r.verification, Some(Verification::SizeVerified));
        assert_eq!(r.completed_at_ms, Some(T0 + 1));
        assert_eq!(r.progress.completed_bytes, 4096);
        assert_eq!(r.created_at_ms, T0);

        assert_eq!(
            control.log(),
            ["add"],
            "only the unfinished, unpaused download starts"
        );
        let started = control.spec(TransferId(1));
        assert_eq!(
            started.resume,
            Some(Resume::Checkpoint {
                checkpoint: checkpoint()
            })
        );
        assert_eq!(
            started.file_name.as_deref(),
            Some("server.zip"),
            "a resume gives the name it was saved as"
        );
        assert_eq!(started.urls, spec().urls);
        assert_eq!(started.max_connections, 4);
        let r = m.get(&running).unwrap();
        assert_eq!(r.progress.completed_bytes, 1024);
        assert_eq!(r.progress.total_bytes, Some(4096));

        assert_eq!(status(&m, &paused), DownloadStatus::Paused);
        m.resume(&paused).unwrap();
        assert_eq!(
            status(&m, &paused),
            DownloadStatus::Queued,
            "it waits for the slot"
        );

        let next = m.add(DownloadKind::Http, named("new.zip"), T0 + 5).unwrap();
        assert_eq!(next, "d-0004", "ids are never given twice");
    }

    #[test]
    fn the_queue_order_and_schedule_come_back() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let paused = |scheduled| AddOptions {
            start_at: None,
            start_paused: true,
            scheduled,
            category_id: None,
        };
        let order = {
            let (mut m, _control) = restart(&db, 1);
            let a = m
                .add_with(DownloadKind::Http, named("a.zip"), paused(false), T0)
                .unwrap();
            let b = m
                .add_with(DownloadKind::Http, named("b.zip"), paused(false), T0)
                .unwrap();
            let c = m
                .add_with(DownloadKind::Http, named("c.zip"), paused(true), T0)
                .unwrap();
            m.move_download(&c, MoveDirection::Top).unwrap();
            m.move_download(&a, MoveDirection::Bottom).unwrap();
            vec![c, b, a]
        };
        let (m, control) = restart(&db, 1);
        let ids: Vec<String> = m.queue().into_iter().map(|e| e.id).collect();
        assert_eq!(ids, order);
        assert!(m.queue()[0].scheduled);
        assert!(control.log().is_empty(), "paused, so nothing starts");
        for id in &order {
            assert_eq!(status(&m, id), DownloadStatus::Paused);
        }
    }

    #[test]
    fn an_unfinished_download_without_a_usable_checkpoint_starts_over() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        {
            let (mut m, control) = restart(&db, 1);
            m.add(DownloadKind::Http, spec(), T0).unwrap();
            control.progress(TransferId(1), 1024, Some(4096));
            m.pump(T0 + 1);
        }
        let (_m, control) = restart(&db, 1);
        assert_eq!(
            control.spec(TransferId(1)).resume,
            Some(Resume::DiscardPartFile {})
        );
    }

    #[test]
    fn a_failed_download_comes_back_failed_and_is_not_started() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let id = {
            let (mut m, control) = restart(&db, 1);
            let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
            control.fail(
                TransferId(1),
                TransferError::new(FailureClass::Permanent, Some(404), "Not found"),
            );
            m.pump(T0 + 1);
            id
        };
        let (m, control) = restart(&db, 1);
        let r = m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Failed);
        assert_eq!(r.error.as_ref().and_then(|e| e.http_status), Some(404));
        assert!(control.log().is_empty());
        assert!(m.queue().is_empty());
    }

    /// #459: the key an SFTP download stopped at was seen by the engine before the restart, and
    /// only a key the engine saw can be trusted. So after a restart the download no longer asks
    /// about it: its message stays, and Retry connects, sees the key again and asks then.
    #[test]
    fn a_host_key_question_is_not_asked_again_after_a_restart() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let id = {
            let (mut m, control) = restart(&db, 1);
            let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
            control.fail(
                TransferId(1),
                TransferError::new(
                    FailureClass::Permanent,
                    None,
                    "The server's host key isn't trusted yet.",
                )
                .with_host_key(crate::domain::HostKeyCheck {
                    host: "files.example".to_owned(),
                    port: 22,
                    fingerprint: "SHA256:abc123".to_owned(),
                    pinned: None,
                }),
            );
            m.pump(T0 + 1);
            assert!(m
                .get(&id)
                .unwrap()
                .error
                .as_ref()
                .unwrap()
                .host_key
                .is_some());
            id
        };
        let (m, _control) = restart(&db, 1);
        let r = m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Failed);
        let error = r.error.as_ref().unwrap();
        assert_eq!(error.message, "The server's host key isn't trusted yet.");
        assert!(error.host_key.is_none(), "{error:?}");
    }

    #[test]
    fn a_download_that_had_a_login_comes_back_paused_and_resumes_only_with_it() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let login = Credentials {
            user_name: "user".to_owned(),
            password: "secret".into(),
        };
        let id = {
            let (mut m, _control) = restart(&db, 1);
            let s = TransferSpec {
                credentials: Some(login.clone()),
                ..spec()
            };
            m.add(DownloadKind::Http, s, T0).unwrap()
        };
        let (mut m, control) = restart(&db, 1);
        let r = m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Paused);
        assert!(
            r.error
                .as_ref()
                .is_some_and(|e| e.message.contains("login")),
            "the note says why: {:?}",
            r.error
        );
        assert!(m.needs_login(&id));
        assert_eq!(m.resume(&id), Err(ErrorCode::ConfirmationRequired));
        assert_eq!(m.resume_all(), Ok(()));
        assert_eq!(
            status(&m, &id),
            DownloadStatus::Paused,
            "resume all skips it"
        );
        assert!(control.log().is_empty());

        let login_again = SensitiveOptions {
            credentials: Some(login.clone()),
            ..SensitiveOptions::default()
        };
        m.set_login(&id, login_again).unwrap();
        m.resume(&id).unwrap();
        assert_eq!(control.spec(TransferId(1)).credentials, Some(login));
        assert_eq!(m.get(&id).unwrap().error, None, "the note is gone");
        assert!(!m.needs_login(&id));
    }

    #[test]
    fn a_login_given_again_is_checked_as_when_it_was_added() {
        // #59: the window sends it, so it is untrusted, as the Add dialog's is.
        let db = Arc::new(Database::open_in_memory().unwrap());
        let id = {
            let (mut m, _control) = restart(&db, 1);
            let s = TransferSpec {
                credentials: Some(Credentials {
                    user_name: "user".to_owned(),
                    password: "secret".into(),
                }),
                ..spec()
            };
            m.add(DownloadKind::Http, s, T0).unwrap()
        };
        let (mut m, _control) = restart(&db, 1);
        let header = |name: &str| Header {
            name: name.to_owned(),
            value: "v".into(),
        };
        let refused = [
            SensitiveOptions {
                headers: vec![header("Host")],
                ..SensitiveOptions::default()
            },
            SensitiveOptions {
                headers: vec![header("Bad\r\nName")],
                ..SensitiveOptions::default()
            },
            // A key logs in to SFTP only; this is an https download.
            SensitiveOptions {
                ssh_key: Some(SshKey {
                    path: std::env::temp_dir().join("id_ed25519"),
                    passphrase: None,
                }),
                credentials: Some(Credentials {
                    user_name: "user".to_owned(),
                    password: Default::default(),
                }),
                ..SensitiveOptions::default()
            },
        ];
        for options in refused {
            assert!(m.set_login(&id, options).is_err());
            assert!(m.needs_login(&id), "it still waits for a valid login");
        }
    }

    #[test]
    fn a_record_this_build_cant_read_is_listed_as_unavailable_and_never_started() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let new = NewDownload::from_transfer("d-0007", DownloadKind::Http, &spec(), T0);
        db.insert_download(&new).unwrap();
        db.save_queue(&[QueueEntry {
            start_at: None,
            start_at_utc_offset: None,
            id: "d-0007".to_owned(),
            scheduled: false,
        }])
        .unwrap();
        db.set_raw_status_for_test("d-0007", "teleporting");
        let (mut m, control) = restart(&db, 1);
        assert!(m.get("d-0007").is_none());
        let unavailable = m.unavailable();
        assert_eq!(unavailable.len(), 1);
        assert_eq!(unavailable[0].id, "d-0007");
        assert_eq!(
            unavailable[0].status,
            Stored::Unknown("teleporting".to_owned())
        );
        assert!(control.log().is_empty());
        assert_eq!(m.pause("d-0007"), Err(ErrorCode::NotFound));
        let next = m.add(DownloadKind::Http, spec(), T0).unwrap();
        assert_eq!(next, "d-0008", "its id isn't given again either");
    }
}

/// Retrying by hand (V1's `retry_downloads` and `retry_failed`, #58). The engine retries a
/// retryable failure by itself first (#48); these are the user's retries, on top of none.
mod retry {
    use super::*;
    use crate::queue::QueueSettings;
    use crate::transfer::{Checkpoint, Credentials, Resume, CHECKPOINT_FORMAT};

    fn named(name: &str) -> TransferSpec {
        TransferSpec {
            file_name: Some(name.to_owned()),
            ..spec()
        }
    }

    fn checkpoint() -> Checkpoint {
        Checkpoint {
            format: CHECKPOINT_FORMAT,
            source: "https://example.com/files/a.zip".to_owned(),
            total: 4096,
            etag: None,
            last_modified: None,
            content_encoding: None,
            durable: vec![(0, 2048)],
        }
    }

    fn not_found() -> TransferError {
        TransferError::new(FailureClass::Permanent, Some(404), "Not found")
    }

    #[test]
    fn a_failed_download_is_queued_again_and_resumes_from_its_checkpoint() {
        let (mut m, control, id) = setup();
        control.emit(TransferEvent::Checkpoint {
            id: TransferId(1),
            checkpoint: checkpoint(),
        });
        control.progress(TransferId(1), 2048, Some(4096));
        control.fail(TransferId(1), not_found());
        m.pump(T0 + 1);

        m.retry(&id).unwrap();
        assert_eq!(control.log(), ["add", "remove 1", "add"]);
        let again = control.spec(TransferId(2));
        assert_eq!(
            again.resume,
            Some(Resume::Checkpoint {
                checkpoint: checkpoint()
            })
        );
        assert_eq!(again.file_name.as_deref(), Some("a.zip"));
        m.pump(T0 + 2);
        let r = m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Queued);
        assert_eq!(r.error, None);

        control.progress(TransferId(2), 3000, Some(4096));
        m.pump(T0 + 3);
        assert_eq!(m.get(&id).unwrap().progress.completed_bytes, 3000);
    }

    #[test]
    fn after_a_refused_login_the_download_takes_a_new_one_and_retries_with_it() {
        // #249: the window asks for a login when the server refused one, and retries with it.
        let (mut m, control, id) = setup();
        control.fail(
            TransferId(1),
            TransferError::new(FailureClass::Permanent, Some(401), "Login refused.")
                .with_login_required(),
        );
        m.pump(T0 + 1);
        assert_eq!(m.get(&id).unwrap().status, DownloadStatus::Failed);
        let login = Credentials {
            user_name: "user".to_owned(),
            password: "new-secret".into(),
        };
        m.set_login(
            &id,
            SensitiveOptions {
                credentials: Some(login.clone()),
                ..SensitiveOptions::default()
            },
        )
        .unwrap();
        m.retry(&id).unwrap();
        assert_eq!(control.spec(TransferId(2)).credentials, Some(login));
    }

    #[test]
    fn a_failure_that_is_not_a_refused_login_takes_no_new_login() {
        let (mut m, control, id) = setup();
        control.fail(TransferId(1), not_found());
        m.pump(T0 + 1);
        let given = SensitiveOptions {
            credentials: Some(Credentials {
                user_name: "user".to_owned(),
                password: "secret".into(),
            }),
            ..SensitiveOptions::default()
        };
        assert_eq!(m.set_login(&id, given), Err(ErrorCode::InvalidState));
    }

    #[test]
    fn a_cancelled_download_starts_over() {
        let (mut m, control, id) = setup();
        control.progress(TransferId(1), 2048, Some(4096));
        m.cancel(&id).unwrap();
        m.pump(T0 + 1);
        assert_eq!(status(&m, &id), DownloadStatus::Removed);

        m.retry(&id).unwrap();
        assert_eq!(
            control.spec(TransferId(2)).resume,
            Some(Resume::DiscardPartFile {})
        );
        m.pump(T0 + 2);
        let r = m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Queued);
        assert_eq!(r.progress.completed_bytes, 0);
    }

    #[test]
    fn a_retried_download_waits_for_a_slot_at_the_end_of_the_queue() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        m.set_queue_settings(QueueSettings {
            max_concurrent_downloads: 1,
            ..QueueSettings::default()
        })
        .unwrap();
        let failed = m.add(DownloadKind::Http, named("a.zip"), T0).unwrap();
        control.fail(TransferId(1), not_found());
        m.pump(T0 + 1);
        let b = m.add(DownloadKind::Http, named("b.zip"), T0).unwrap();
        let c = m.add(DownloadKind::Http, named("c.zip"), T0).unwrap();
        m.retry(&failed).unwrap();
        let ids: Vec<String> = m.queue().into_iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![b, c, failed.clone()]);
        assert_eq!(status(&m, &failed), DownloadStatus::Queued);
        assert_eq!(
            control.log().iter().filter(|c| *c == "add").count(),
            2,
            "only b runs"
        );
    }

    #[test]
    fn only_a_failed_or_removed_download_can_be_retried() {
        let (mut m, control, id) = setup();
        assert_eq!(m.retry(&id), Err(ErrorCode::InvalidState), "it's queued");
        control.progress(TransferId(1), 4096, Some(4096));
        control.complete(TransferId(1));
        m.pump(T0 + 1);
        assert_eq!(m.retry(&id), Err(ErrorCode::InvalidState), "it's complete");
        assert_eq!(m.retry("d-9999"), Err(ErrorCode::NotFound));
        assert_eq!(control.log(), ["add"]);
    }

    #[test]
    fn a_retry_works_when_the_engine_no_longer_knows_the_transfer() {
        let (mut m, control, id) = setup();
        control.fail(TransferId(1), not_found());
        m.pump(T0 + 1);
        // The engine forgot it, as a restarted engine does.
        control.emit(TransferEvent::Removed { id: TransferId(1) });
        m.pump(T0 + 2);
        m.retry(&id).unwrap();
        assert_eq!(control.log(), ["add", "add"]);
    }

    #[test]
    fn retry_failed_retries_every_failed_download_and_nothing_else() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        // Three run at once, as before the default became 2 (#351).
        m.set_queue_settings(QueueSettings {
            max_concurrent_downloads: 3,
            ..QueueSettings::default()
        })
        .unwrap();
        let a = m.add(DownloadKind::Http, named("a.zip"), T0).unwrap();
        let b = m.add(DownloadKind::Http, named("b.zip"), T0).unwrap();
        let done = m.add(DownloadKind::Http, named("done.zip"), T0).unwrap();
        let removed = m.add(DownloadKind::Http, named("removed.zip"), T0).unwrap();
        control.fail(TransferId(1), not_found());
        control.fail(
            TransferId(2),
            TransferError::new(FailureClass::Transient, None, "Connection reset"),
        );
        control.complete(TransferId(3));
        m.cancel(&removed).unwrap();
        m.pump(T0 + 1);

        m.retry_failed().unwrap();
        assert_eq!(status(&m, &a), DownloadStatus::Queued);
        assert_eq!(status(&m, &b), DownloadStatus::Queued);
        assert_eq!(status(&m, &done), DownloadStatus::Completed);
        assert_eq!(status(&m, &removed), DownloadStatus::Removed);
    }

    #[test]
    fn after_a_restart_a_download_that_had_a_login_is_retried_only_with_it() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let login = Credentials {
            user_name: "user".to_owned(),
            password: "secret".into(),
        };
        let id = {
            let fake = FakeTransfer::new();
            let control = fake.control();
            let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
            let s = TransferSpec {
                credentials: Some(login.clone()),
                ..spec()
            };
            let id = m.add(DownloadKind::Http, s, T0).unwrap();
            control.fail(TransferId(1), not_found());
            m.pump(T0 + 1);
            id
        };
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        assert_eq!(status(&m, &id), DownloadStatus::Failed);
        assert!(m.needs_login(&id));
        assert_eq!(m.retry(&id), Err(ErrorCode::ConfirmationRequired));
        assert_eq!(m.retry_failed(), Err(ErrorCode::ConfirmationRequired));
        assert!(control.log().is_empty());
        m.set_login(
            &id,
            SensitiveOptions {
                credentials: Some(login.clone()),
                ..SensitiveOptions::default()
            },
        )
        .unwrap();
        m.retry(&id).unwrap();
        assert_eq!(control.spec(TransferId(1)).credentials, Some(login));
    }

    #[test]
    fn a_retry_is_stored() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        control.fail(TransferId(1), not_found());
        m.pump(T0 + 1);
        m.retry(&id).unwrap();
        let d = db.downloads().unwrap().remove(0);
        assert_eq!(d.status, Stored::Known(DownloadStatus::Queued));
        assert_eq!(d.error, None);
        assert_eq!(db.queue().unwrap()[0].id, id);
    }
}

/// Removing downloads and clearing completed ones (V1's `remove_downloads` and `clear_completed`,
/// #58): they leave the list and stay in the history; files go only when asked, and only the
/// download's own (PO decision on #58).
mod removal {
    use super::*;
    use crate::naming::PART_FILE_SUFFIX;
    use crate::torrent_files::Kept;
    use std::fs;

    fn folder(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("v2-removal-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn in_folder(dir: &std::path::Path, name: &str) -> TransferSpec {
        TransferSpec {
            directory: dir.to_path_buf(),
            file_name: Some(name.to_owned()),
            ..spec()
        }
    }

    /// A manager with a database, and a completed 4096-byte `a.zip` in `dir`.
    fn completed_in(dir: &std::path::Path) -> (Manager, FakeControl, Arc<Database>, String) {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        let id = m
            .add(DownloadKind::Http, in_folder(dir, "a.zip"), T0)
            .unwrap();
        control.progress(TransferId(1), 4096, Some(4096));
        control.complete(TransferId(1));
        m.pump(T0 + 1);
        fs::write(dir.join("a.zip"), vec![7u8; 4096]).unwrap();
        (m, control, db, id)
    }

    #[test]
    fn a_removed_download_leaves_the_list_stays_in_the_history_and_keeps_its_file() {
        let dir = folder("keep");
        let (mut m, control, db, id) = completed_in(&dir);
        assert_eq!(m.remove(&id, false), Ok(Vec::new()));
        assert!(m.get(&id).is_none());
        assert!(
            control.log().contains(&"remove 1".to_owned()),
            "the engine forgets it"
        );
        let d = db.downloads().unwrap().remove(0);
        assert!(!d.in_list);
        assert!(d.in_history);
        assert_eq!(d.status, Stored::Known(DownloadStatus::Completed));
        assert!(dir.join("a.zip").exists());
        assert_eq!(m.remove(&id, false), Err(ErrorCode::NotFound));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_with_files_deletes_the_finished_file_and_its_part_file() {
        let dir = folder("delete");
        let (mut m, _control, _db, id) = completed_in(&dir);
        fs::write(dir.join(format!("a.zip{PART_FILE_SUFFIX}")), b"left over").unwrap();
        fs::write(dir.join("other.txt"), b"not the download's").unwrap();
        assert_eq!(m.remove(&id, true), Ok(Vec::new()));
        assert!(!dir.join("a.zip").exists());
        assert!(!dir.join(format!("a.zip{PART_FILE_SUFFIX}")).exists());
        assert!(dir.join("other.txt").exists());
        assert!(dir.exists(), "the folder is never removed");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_larger_than_the_download_is_kept_and_reported() {
        let dir = folder("larger");
        let (mut m, _control, _db, id) = completed_in(&dir);
        // Something else now has the name: it isn't the download's file.
        fs::write(dir.join("a.zip"), vec![7u8; 5000]).unwrap();
        assert_eq!(
            m.remove(&id, true),
            Ok(vec![(dir.join("a.zip"), Kept::TooLarge)])
        );
        assert!(dir.join("a.zip").exists());
        assert!(m.get(&id).is_none(), "the download is removed all the same");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// #72: a link where the download's file was is never deleted through; what it leads to is
    /// untouched. On Windows a file link needs Developer Mode or an administrator, else NOT RUN.
    #[test]
    fn a_link_at_the_downloads_name_is_never_deleted_through() {
        let dir = folder("file-link");
        let outside = folder("file-link-outside");
        let (mut m, _control, _db, id) = completed_in(&dir);
        fs::write(outside.join("theirs.zip"), vec![7u8; 4096]).unwrap();
        fs::remove_file(dir.join("a.zip")).unwrap();
        if crate::fs_safety::test_links::file_link(&outside.join("theirs.zip"), &dir.join("a.zip"))
        {
            assert_eq!(
                m.remove(&id, true),
                Ok(vec![(dir.join("a.zip"), Kept::NotPlain)])
            );
            assert_eq!(
                fs::read(outside.join("theirs.zip")).unwrap(),
                vec![7u8; 4096]
            );
        }
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    /// #72: when the download's folder has become a link (a junction on Windows), nothing is
    /// deleted through it, even a file of the right name and size.
    #[test]
    fn a_folder_turned_into_a_link_is_never_deleted_through() {
        let base = folder("folder-link");
        let dir = base.join("downloads");
        let outside = base.join("outside");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let (mut m, _control, _db, id) = completed_in(&dir);
        fs::remove_dir_all(&dir).unwrap();
        fs::write(outside.join("a.zip"), vec![7u8; 4096]).unwrap();
        crate::fs_safety::test_links::folder_link(&outside, &dir);
        assert_eq!(m.remove(&id, true), Ok(vec![(dir.clone(), Kept::NotPlain)]));
        assert!(outside.join("a.zip").exists(), "untouched");
        // The link itself, not what it leads to.
        if cfg!(windows) {
            fs::remove_dir(&dir).unwrap();
        } else {
            fs::remove_file(&dir).unwrap();
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_removed_unfinished_download_is_cancelled_and_never_comes_back() {
        let dir = folder("unfinished");
        let fake = FakeTransfer::new();
        let control = fake.control();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        let id = m
            .add(DownloadKind::Http, in_folder(&dir, "a.zip"), T0)
            .unwrap();
        control.progress(TransferId(1), 1024, Some(4096));
        m.pump(T0 + 1);
        assert_eq!(m.remove(&id, false), Ok(Vec::new()));
        assert!(control.log().contains(&"cancel 1".to_owned()));
        m.pump(T0 + 2);
        assert!(m.get(&id).is_none());
        let d = db.downloads().unwrap().remove(0);
        assert_eq!(d.status, Stored::Known(DownloadStatus::Removed));
        assert_eq!(db.queue(), Ok(Vec::new()));
        assert_eq!(db.checkpoint(&id), Ok(None));
        drop(m);

        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        m.pump(T0 + 3);
        assert!(m.get(&id).is_none());
        assert!(control.log().is_empty());
        let next = m
            .add(DownloadKind::Http, in_folder(&dir, "b.zip"), T0)
            .unwrap();
        assert_eq!(next, "d-0002", "a hidden download's id isn't given again");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_waiting_download_the_engine_never_had_loses_its_part_file_when_removed() {
        let dir = folder("waiting");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let id = {
            let fake = FakeTransfer::new();
            let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
            m.add_with(
                DownloadKind::Http,
                in_folder(&dir, "a.zip"),
                AddOptions {
                    start_at: None,
                    start_paused: true,
                    scheduled: false,
                    category_id: None,
                },
                T0,
            )
            .unwrap()
        };
        // What an earlier run left on disk.
        let part = dir.join(format!("a.zip{PART_FILE_SUFFIX}"));
        fs::write(&part, b"partial").unwrap();
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        assert_eq!(m.remove(&id, false), Ok(Vec::new()));
        assert!(!part.exists());
        assert!(control.log().is_empty(), "the engine never had it");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_engine_being_unavailable_stops_the_removal_of_a_running_download() {
        let (mut m, control, id) = setup();
        control.set_unavailable(Some(ErrorCode::EngineUnavailable));
        assert_eq!(m.remove(&id, false), Err(ErrorCode::EngineUnavailable));
        assert!(m.get(&id).is_some(), "it is still there, still running");
    }

    #[test]
    fn clear_completed_hides_completed_downloads_only_and_keeps_their_files() {
        let dir = folder("clear");
        let (mut m, control, db, done) = completed_in(&dir);
        let failed = m
            .add(DownloadKind::Http, in_folder(&dir, "b.zip"), T0)
            .unwrap();
        let running = m
            .add(DownloadKind::Http, in_folder(&dir, "c.zip"), T0)
            .unwrap();
        control.fail(
            TransferId(2),
            TransferError::new(FailureClass::Permanent, Some(404), "Not found"),
        );
        m.pump(T0 + 2);
        assert_eq!(m.clear_completed(), Ok(1));
        assert!(m.get(&done).is_none());
        assert!(m.get(&failed).is_some());
        assert!(m.get(&running).is_some());
        assert!(dir.join("a.zip").exists());
        let hidden: Vec<String> = db
            .downloads()
            .unwrap()
            .into_iter()
            .filter(|d| !d.in_list)
            .map(|d| d.id)
            .collect();
        assert_eq!(hidden, vec![done]);
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// The engine stopping (#39, #58): what a crash, a hang or a restart by hand loses comes back on
/// its own once the engine runs again (PO decision on #58), and nothing waiting fails meanwhile.
mod engine_loss {
    use super::*;
    use crate::transfer::{Checkpoint, Resume, CHECKPOINT_FORMAT, ENGINE_STOPPED};

    fn checkpoint() -> Checkpoint {
        Checkpoint {
            format: CHECKPOINT_FORMAT,
            source: "https://example.com/files/a.zip".to_owned(),
            total: 4096,
            etag: None,
            last_modified: None,
            content_encoding: None,
            durable: vec![(0, 2048)],
        }
    }

    fn lost() -> TransferError {
        TransferError::new(FailureClass::Transient, None, ENGINE_STOPPED)
    }

    #[test]
    fn a_download_the_engine_lost_waits_and_resumes_from_its_checkpoint_once_it_runs_again() {
        let (mut m, control, id) = setup();
        control.emit(TransferEvent::Checkpoint {
            id: TransferId(1),
            checkpoint: checkpoint(),
        });
        control.progress(TransferId(1), 2048, Some(4096));
        m.pump(T0 + 1);
        // The supervisor reports it lost, and has no engine for a while.
        control.fail(TransferId(1), lost());
        control.set_unavailable(Some(ErrorCode::EngineUnavailable));
        m.pump(T0 + 2);
        let r = m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Queued, "it waits, it didn't fail");
        let error = r.error.clone().unwrap();
        assert_eq!(
            error.message,
            "The transfer engine stopped unexpectedly. The download carries on from the last \
             saved point.",
            "with the reason shown in plain words (#603)"
        );
        assert_eq!(error.detail.as_deref(), Some(ENGINE_STOPPED));
        assert_eq!(r.progress.completed_bytes, 2048);
        assert_eq!(m.queue()[0].id, id);

        control.set_unavailable(None);
        m.pump(T0 + 3);
        assert_eq!(
            control.log().last().map(String::as_str),
            Some("add"),
            "added again once the engine answers"
        );
        let again = control.spec(TransferId(2));
        assert_eq!(
            again.resume,
            Some(Resume::Checkpoint {
                checkpoint: checkpoint()
            })
        );
        control.progress(TransferId(2), 3000, Some(4096));
        m.pump(T0 + 4);
        let r = m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Downloading);
        assert_eq!(r.error, None);
    }

    #[test]
    fn a_download_the_engine_lost_shows_what_its_checkpoint_kept() {
        // #603: bytes written after the last checkpoint are lost with the engine. Showing them
        // until the next engine reports made the progress step back later, with no reason given.
        let (mut m, control, id) = setup();
        control.emit(TransferEvent::Checkpoint {
            id: TransferId(1),
            checkpoint: checkpoint(),
        });
        control.progress(TransferId(1), 3000, Some(4096));
        m.pump(T0 + 1);
        control.fail(TransferId(1), lost());
        control.set_unavailable(Some(ErrorCode::EngineUnavailable));
        m.pump(T0 + 2);
        assert_eq!(m.get(&id).unwrap().progress.completed_bytes, 2048);
    }

    #[test]
    fn a_download_the_engine_lost_before_any_checkpoint_shows_none_kept() {
        let (mut m, control, id) = setup();
        control.progress(TransferId(1), 3000, Some(4096));
        m.pump(T0 + 1);
        control.fail(TransferId(1), lost());
        control.set_unavailable(Some(ErrorCode::EngineUnavailable));
        m.pump(T0 + 2);
        assert_eq!(m.get(&id).unwrap().progress.completed_bytes, 0);
    }

    #[test]
    fn the_time_without_an_engine_does_not_lower_the_average_speed() {
        // #59: a download the engine lost wasn't running until the engine reports it again.
        let (mut m, control, id) = setup();
        control.progress(TransferId(1), 0, Some(10_000_000));
        m.pump(T0 + 1_000);
        control.progress(TransferId(1), 1_000_000, Some(10_000_000));
        m.pump(T0 + 2_000);
        control.fail(TransferId(1), lost());
        control.set_unavailable(Some(ErrorCode::EngineUnavailable));
        m.pump(T0 + 3_000);
        control.set_unavailable(None);
        m.pump(T0 + 60_000);
        control.progress(TransferId(2), 1_000_000, Some(10_000_000));
        m.pump(T0 + 61_000);
        control.progress(TransferId(2), 2_000_000, Some(10_000_000));
        m.pump(T0 + 62_000);
        assert_eq!(m.get(&id).unwrap().average_speed_bps, Some(1_000_000));
    }

    #[test]
    fn a_retrying_download_the_engine_lost_waits_without_a_retry_time() {
        // #59: the engine that would have tried again is gone, so there's nothing to count to.
        let (mut m, control, id) = setup();
        control.emit(TransferEvent::Changed {
            snapshot: TransferSnapshot {
                status: DownloadStatus::Retrying,
                retry_at_ms: Some(T0 + 30_000),
                ..control.snapshot(TransferId(1))
            },
        });
        m.pump(T0 + 1);
        control.fail(TransferId(1), lost());
        control.set_unavailable(Some(ErrorCode::EngineUnavailable));
        m.pump(T0 + 2);
        let r = m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Queued);
        assert_eq!(r.retry_at_ms, None);
        assert_eq!(m.snapshot().downloads[0].retry_at_ms, None);
    }

    #[test]
    fn an_ordinary_retryable_failure_stays_failed() {
        let (mut m, control, id) = setup();
        control.fail(
            TransferId(1),
            TransferError::new(FailureClass::Transient, None, "Connection reset"),
        );
        m.pump(T0 + 1);
        assert_eq!(status(&m, &id), DownloadStatus::Failed);
        assert_eq!(
            control.log(),
            ["add"],
            "the engine already retried it (#48)"
        );
    }

    #[test]
    fn a_paused_download_the_engine_lost_stays_paused() {
        let (mut m, control, id) = setup();
        m.pause(&id).unwrap();
        control.fail(TransferId(1), lost());
        m.pump(T0 + 1);
        assert_eq!(status(&m, &id), DownloadStatus::Paused);
        m.resume(&id).unwrap();
        // The supervisor's record of the lost transfer is dropped (`remove 1`).
        assert_eq!(control.log(), ["add", "pause 1", "remove 1", "add"]);
    }

    #[test]
    fn while_the_engine_is_unavailable_waiting_downloads_keep_waiting() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        let id = m
            .add_with(
                DownloadKind::Http,
                spec(),
                AddOptions {
                    start_at: None,
                    start_paused: true,
                    scheduled: false,
                    category_id: None,
                },
                T0,
            )
            .unwrap();
        control.set_unavailable(Some(ErrorCode::EngineUnavailable));
        m.resume(&id).unwrap();
        m.pump(T0 + 1);
        let r = m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Queued);
        assert_eq!(r.error, None);
        control.set_unavailable(None);
        m.pump(T0 + 2);
        assert_eq!(control.log().last().map(String::as_str), Some("add"));
        assert!(m.get(&id).unwrap().error.is_none());
    }
}

/// A download's own speed limit and connections (V1's `set_download_speed_limit` and
/// `set_download_connections`; #47, #49, #58): live while it runs, kept for when it starts, and
/// stored.
mod per_download {
    use super::*;

    fn paused_one(m: &mut Manager) -> String {
        m.add_with(
            DownloadKind::Http,
            spec(),
            AddOptions {
                start_at: None,
                start_paused: true,
                scheduled: false,
                category_id: None,
            },
            T0,
        )
        .unwrap()
    }

    #[test]
    fn a_speed_limit_applies_to_a_running_download_at_once_and_is_stored() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        let limit = Limits {
            max_download_bps: Some(64 * 1024),
        };
        m.set_download_limits(&id, limit).unwrap();
        assert_eq!(control.limits(TransferId(1)), limit);
        let stored = db.downloads().unwrap().remove(0);
        assert_eq!(
            stored.options.known().unwrap().max_download_bps,
            Some(64 * 1024)
        );
        m.set_download_limits(&id, Limits::default()).unwrap();
        assert_eq!(control.limits(TransferId(1)), Limits::default());
    }

    #[test]
    fn a_waiting_download_takes_its_limit_when_it_starts() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        let id = paused_one(&mut m);
        let limit = Limits {
            max_download_bps: Some(2048),
        };
        m.set_download_limits(&id, limit).unwrap();
        assert!(control.log().is_empty());
        m.resume(&id).unwrap();
        assert_eq!(control.spec(TransferId(1)).limits, limit);
    }

    #[test]
    fn a_limit_below_one_kib_per_second_is_refused_with_nothing_sent() {
        let (mut m, control, id) = setup();
        let too_low = Limits {
            max_download_bps: Some(1000),
        };
        assert_eq!(
            m.set_download_limits(&id, too_low),
            Err(ErrorCode::InvalidInput)
        );
        assert_eq!(control.log(), ["add"]);
    }

    #[test]
    fn connections_change_live_and_the_engine_decides_how_many_apply() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        // The sample engine allows 8 per host.
        assert_eq!(m.set_download_connections(&id, 2), Ok(2));
        assert_eq!(control.spec(TransferId(1)).max_connections, 2);
        assert_eq!(m.set_download_connections(&id, 50), Ok(8));
        let stored = db.downloads().unwrap().remove(0);
        assert_eq!(stored.options.known().unwrap().max_connections, 8);
        assert_eq!(
            m.set_download_connections(&id, 0),
            Err(ErrorCode::InvalidInput)
        );
    }

    #[test]
    fn a_waiting_download_starts_with_its_connections_capped_by_the_profile() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        let id = paused_one(&mut m);
        assert_eq!(m.set_download_connections(&id, 3), Ok(3));
        let cap = m.connections_for_new_downloads();
        assert_eq!(m.set_download_connections(&id, 99), Ok(cap));
        m.resume(&id).unwrap();
        assert_eq!(control.spec(TransferId(1)).max_connections, cap);
    }

    #[test]
    fn the_download_shows_its_own_limit_and_connections_after_a_restart_too() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut m = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&db)).unwrap();
        let id = paused_one(&mut m);
        let r = m.get(&id).unwrap();
        assert_eq!(r.speed_limit_bps, None, "no limit of its own");
        assert_eq!(r.requested_connections, Some(4), "the spec's");
        m.set_download_limits(
            &id,
            Limits {
                max_download_bps: Some(64 * 1024),
            },
        )
        .unwrap();
        m.set_download_connections(&id, 2).unwrap();
        let r = m.get(&id).unwrap();
        assert_eq!(r.speed_limit_bps, Some(64 * 1024));
        assert_eq!(r.requested_connections, Some(2));
        assert_eq!(r.torrent, None, "a direct download");
        drop(m);
        let again = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&db)).unwrap();
        let r = again.get(&id).unwrap();
        assert_eq!(r.speed_limit_bps, Some(64 * 1024));
        assert_eq!(r.requested_connections, Some(2));
    }

    #[test]
    fn a_finished_download_takes_neither() {
        let (mut m, control, id) = setup();
        control.complete(TransferId(1));
        m.pump(T0 + 1);
        assert_eq!(
            m.set_download_limits(&id, Limits::default()),
            Err(ErrorCode::InvalidState)
        );
        assert_eq!(
            m.set_download_connections(&id, 2),
            Err(ErrorCode::InvalidState)
        );
    }
}

/// The history (#32, V1's): every finished download, cleared or pruned without touching a file.
mod history {
    use super::*;
    use crate::history::{HistoryQuery, HistoryStatus, StorageSettings};

    const DAY: u64 = 86_400_000;

    fn named(name: &str) -> TransferSpec {
        TransferSpec {
            urls: vec![format!("https://example.com/files/{name}")],
            file_name: Some(name.to_owned()),
            ..spec()
        }
    }

    /// Downloads finished `days_ago` days before T0 + 100 days: completed, failed or cancelled,
    /// and taken out of the list unless `in_list`.
    struct Fixture {
        m: Manager,
        db: Arc<Database>,
        control: FakeControl,
        next: u64,
    }

    impl Fixture {
        fn new() -> Self {
            let fake = FakeTransfer::new();
            let control = fake.control();
            let db = Arc::new(Database::open_in_memory().unwrap());
            // Each download finishes before the next is added, so the queue never holds one back.
            let m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
            Fixture {
                m,
                db,
                control,
                next: 0,
            }
        }

        fn finished(&mut self, name: &str, how: DownloadStatus, at: u64, in_list: bool) -> String {
            let id = self.m.add(DownloadKind::Http, named(name), at).unwrap();
            self.next += 1;
            let transfer = TransferId(self.next);
            match how {
                DownloadStatus::Completed => self.control.complete(transfer),
                DownloadStatus::Failed => self.control.fail(
                    transfer,
                    TransferError::new(FailureClass::Permanent, Some(404), "Not found"),
                ),
                _ => {
                    self.m.pump(at);
                    self.m.cancel(&id).unwrap();
                }
            }
            self.m.pump(at);
            if !in_list {
                self.m.remove(&id, false).unwrap();
            }
            id
        }
    }

    fn names(page: &crate::history::HistoryPage) -> Vec<&str> {
        page.entries
            .iter()
            .map(|e| e.file_name.as_deref().unwrap_or("?"))
            .collect()
    }

    #[test]
    fn the_history_lists_finished_downloads_newest_first_in_the_list_or_not() {
        let mut f = Fixture::new();
        f.finished("old.zip", DownloadStatus::Completed, T0, false);
        f.finished("broken.iso", DownloadStatus::Failed, T0 + 10, true);
        f.finished("stopped.bin", DownloadStatus::Removed, T0 + 20, true);
        f.m.add(DownloadKind::Http, named("running.zip"), T0 + 30)
            .unwrap();
        let page = f.m.history(&HistoryQuery::default()).unwrap();
        assert_eq!(names(&page), ["stopped.bin", "broken.iso", "old.zip"]);
        assert_eq!(page.total, 3);
        assert!(!page.entries[2].in_list);
        assert!(page.entries[1].in_list);
        assert_eq!(page.entries[1].error_message.as_deref(), Some("Not found"));
    }

    #[test]
    fn the_history_is_searched_filtered_and_paged() {
        let mut f = Fixture::new();
        f.finished("holiday.mp4", DownloadStatus::Completed, T0, false);
        f.finished("holiday-2.mp4", DownloadStatus::Failed, T0 + 1, false);
        f.finished("notes.txt", DownloadStatus::Completed, T0 + 2, false);
        let search = |s: &str, status| HistoryQuery {
            search: Some(s.to_owned()),
            status,
            ..HistoryQuery::default()
        };
        assert_eq!(
            names(&f.m.history(&search("HOLIDAY", None)).unwrap()),
            ["holiday-2.mp4", "holiday.mp4"]
        );
        assert_eq!(
            names(
                &f.m.history(&search("holiday", Some(HistoryStatus::Completed)))
                    .unwrap()
            ),
            ["holiday.mp4"]
        );
        // `%` and `_` are searched for as themselves.
        assert_eq!(f.m.history(&search("%", None)).unwrap().total, 0);
        let page =
            f.m.history(&HistoryQuery {
                limit: Some(1),
                offset: Some(1),
                ..HistoryQuery::default()
            })
            .unwrap();
        assert_eq!(names(&page), ["holiday-2.mp4"]);
        assert_eq!(page.total, 3);
        assert_eq!(
            f.m.history(&search(
                &"x".repeat(HistoryQuery::MAX_SEARCH_BYTES + 1),
                None
            )),
            Err(ErrorCode::InvalidInput)
        );
    }

    /// #600 (PO decision: select all that match, then confirm): every match, not just the page.
    #[test]
    fn the_history_gives_every_matching_id_whatever_the_page() {
        let mut f = Fixture::new();
        let first = f.finished("holiday.mp4", DownloadStatus::Completed, T0, false);
        let second = f.finished("holiday-2.mp4", DownloadStatus::Failed, T0 + 1, false);
        f.finished("notes.txt", DownloadStatus::Completed, T0 + 2, false);
        let query = HistoryQuery {
            search: Some("holiday".to_owned()),
            limit: Some(1),
            offset: Some(1),
            ..HistoryQuery::default()
        };
        assert_eq!(f.m.history_ids(&query), Ok(vec![second.clone(), first]));
        let failed = HistoryQuery {
            status: Some(HistoryStatus::Failed),
            ..query.clone()
        };
        assert_eq!(f.m.history_ids(&failed), Ok(vec![second.clone()]));
        assert_eq!(
            f.db.history_ids(&HistoryQuery::default(), 1).unwrap().len(),
            1,
            "at most as many as one batch may remove"
        );
        assert_eq!(
            f.m.history_ids(&HistoryQuery {
                search: Some("x".repeat(HistoryQuery::MAX_SEARCH_BYTES + 1)),
                ..HistoryQuery::default()
            }),
            Err(ErrorCode::InvalidInput)
        );
    }

    #[test]
    fn clearing_the_history_forgets_entries_but_keeps_files_and_the_list() {
        let dir = std::env::temp_dir().join(format!("v2-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = Fixture::new();
        let gone = f.finished("old.zip", DownloadStatus::Completed, T0, false);
        let listed = f.finished("kept.zip", DownloadStatus::Completed, T0 + 1, true);
        std::fs::write(dir.join("old.zip"), b"zip").unwrap();
        assert_eq!(f.m.clear_history(), Ok(2));
        assert_eq!(f.m.history(&HistoryQuery::default()).unwrap().total, 0);
        assert!(dir.join("old.zip").exists(), "files are never touched");
        assert!(f.m.get(&listed).is_some(), "still in the list");
        let stored: Vec<_> =
            f.db.downloads()
                .unwrap()
                .into_iter()
                .map(|d| d.id)
                .collect();
        assert_eq!(
            stored,
            std::slice::from_ref(&listed),
            "the one out of the list is forgotten"
        );
        assert!(!stored.contains(&gone));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deleting_entries_takes_only_finished_ones_out_of_the_history() {
        let mut f = Fixture::new();
        let a = f.finished("a.zip", DownloadStatus::Completed, T0, false);
        let b = f.finished("b.zip", DownloadStatus::Completed, T0 + 1, true);
        let running = f.m.add(DownloadKind::Http, named("c.zip"), T0 + 2).unwrap();
        f.m.delete_history(&[a.clone(), b.clone(), running.clone(), "d-9999".to_owned()])
            .unwrap();
        assert_eq!(f.m.history(&HistoryQuery::default()).unwrap().total, 0);
        let stored: Vec<_> =
            f.db.downloads()
                .unwrap()
                .into_iter()
                .map(|d| d.id)
                .collect();
        assert_eq!(stored, [b, running], "a running download is never touched");
        assert_eq!(
            f.m.delete_history(&vec!["x".to_owned(); crate::manager::MAX_BATCH + 1]),
            Err(ErrorCode::InvalidInput)
        );
    }

    #[test]
    fn retention_forgets_old_entries_and_the_oldest_beyond_the_most_kept() {
        let mut f = Fixture::new();
        f.finished("ancient.zip", DownloadStatus::Completed, T0, false);
        f.finished("listed.zip", DownloadStatus::Completed, T0 + 1, true);
        for i in 0..150 {
            f.finished(
                &format!("f{i:03}.zip"),
                DownloadStatus::Completed,
                T0 + 90 * DAY + i,
                false,
            );
        }
        let now = T0 + 100 * DAY;
        let settings = StorageSettings {
            history_retention_days: 30,
            max_history_entries: 100,
        };
        assert_eq!(f.m.set_storage_settings(&settings, now), Ok(settings));
        let page =
            f.m.history(&HistoryQuery {
                limit: Some(1000),
                ..HistoryQuery::default()
            })
            .unwrap();
        // The entry in the list stays whatever its age; 100 others are kept, the newest.
        assert_eq!(page.total, 101);
        assert!(names(&page).contains(&"listed.zip"));
        assert!(!names(&page).contains(&"ancient.zip"));
        assert!(!names(&page).contains(&"f049.zip"));
        assert!(names(&page).contains(&"f050.zip"));
        assert_eq!(f.m.settings_section::<StorageSettings>(), Ok(settings));
    }

    #[test]
    fn retention_of_zero_days_keeps_entries_forever_and_applies_when_the_app_starts() {
        let mut f = Fixture::new();
        f.finished("ancient.zip", DownloadStatus::Completed, T0, false);
        f.db.save_section(
            &StorageSettings {
                history_retention_days: 0,
                max_history_entries: 100,
            },
            T0,
        )
        .unwrap();
        assert_eq!(f.m.apply_retention(T0 + 5000 * DAY), Ok(0));
        f.db.save_section(&StorageSettings::default(), T0).unwrap();
        let again = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&f.db)).unwrap();
        assert_eq!(
            again.history(&HistoryQuery::default()).unwrap().total,
            1,
            "opening doesn't prune: the app does, with the time"
        );
        let mut again = again;
        assert_eq!(again.apply_retention(T0 + 91 * DAY), Ok(1));
    }

    #[test]
    fn retention_outside_its_bounds_is_refused_and_nothing_is_forgotten() {
        let mut f = Fixture::new();
        f.finished("old.zip", DownloadStatus::Completed, T0, false);
        for bad in [
            StorageSettings {
                history_retention_days: StorageSettings::MAX_RETENTION_DAYS + 1,
                ..StorageSettings::default()
            },
            StorageSettings {
                max_history_entries: StorageSettings::MIN_ENTRIES - 1,
                ..StorageSettings::default()
            },
        ] {
            assert_eq!(
                f.m.set_storage_settings(&bad, T0 + 999 * DAY),
                Err(ErrorCode::InvalidInput)
            );
        }
        assert_eq!(f.m.history(&HistoryQuery::default()).unwrap().total, 1);
    }
}

/// The Settings screen's settings (#30): checked whole, saved in one write, applied at once.
mod settings_screen {
    use super::*;
    use crate::manager::adding::{AddOutcome, AddRequest};
    use crate::settings::Settings;
    use crate::torrent_engine::fake::{FakeTorrentControl, FakeTorrentEngine};
    use crate::transfer::{EngineSettings, Preallocation};

    struct Setup {
        m: Manager,
        direct: FakeControl,
        torrents: FakeTorrentControl,
        db: Arc<Database>,
    }

    fn setup() -> Setup {
        let fake = FakeTransfer::new();
        let direct = fake.control();
        let lt = FakeTorrentEngine::new();
        let torrents = lt.control();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let m = Manager::open(Box::new(fake), Arc::clone(&db))
            .unwrap()
            .with_torrents(Box::new(lt));
        Setup {
            m,
            direct,
            torrents,
            db,
        }
    }

    fn changed() -> Settings {
        let mut s = Settings::default();
        s.queue.max_concurrent_downloads = 5;
        s.engine = EngineSettings {
            failures_in_a_row: 9,
            preallocation: Preallocation::Full,
            connection_budget: 20,
            ..EngineSettings::DEFAULT
        };
        s.advanced.global_download_limit_kib = 512;
        s.advanced.enable_metalink = true;
        s.advanced.user_agent = Some("Velocity-Test/1".to_owned());
        s.torrent.max_active_seeds = 2;
        s.storage.history_retention_days = 30;
        s
    }

    #[test]
    fn the_settings_are_the_defaults_until_saved_then_as_saved() {
        let mut s = setup();
        assert_eq!(s.m.settings(), Ok(Settings::default()));
        let saved = s.m.set_settings(&changed(), T0).unwrap();
        assert_eq!(saved, changed());
        assert_eq!(s.m.settings(), Ok(changed()));
        // Saved in the document: a new manager reads them.
        let again = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&s.db)).unwrap();
        assert_eq!(again.settings(), Ok(changed()));
    }

    #[test]
    fn saving_applies_them_at_once() {
        // A folder of its own: the system's Downloads folder isn't there on every machine.
        let dir = std::env::temp_dir().join(format!("v2-settings-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = setup();
        let mut settings = changed();
        settings.downloads.default_directory = dir.to_string_lossy().into_owned();
        settings.downloads.category_subfolders = false;
        s.m.set_settings(&settings, T0).unwrap();
        assert_eq!(s.direct.engine_settings(), changed().engine);
        assert_eq!(s.direct.global_limits().max_download_bps, Some(512 * 1024));
        assert!(s.torrents.log().contains(&"set_settings".to_owned()));
        assert_eq!(s.m.queue_settings_now().max_concurrent_downloads, 5);
        let request = AddRequest {
            links: vec!["https://example.com/files/b.zip".to_owned()],
            ..AddRequest::default()
        };
        let results = s.m.add_request(&request, T0).unwrap();
        assert!(
            matches!(results[0].outcome, AddOutcome::Added { .. }),
            "{:?}",
            results[0].outcome
        );
        // The engine was given exactly this one download, after the settings, and the proxy, which
        // is always set explicitly, here as none (#192).
        assert_eq!(
            s.direct.log(),
            [
                "set_engine_limits",
                "set_engine_settings",
                "set_global_limits",
                "set_proxy",
                "add"
            ]
        );
        assert_eq!(
            s.direct.spec(TransferId(1)).user_agent.as_deref(),
            Some("Velocity-Test/1"),
            "new downloads send the user's user agent"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_out_of_bounds_are_refused_whole_even_from_outside_the_window() {
        let mut s = setup();
        let mut bad = changed();
        bad.engine.connection_budget = 0;
        assert_eq!(s.m.set_settings(&bad, T0), Err(ErrorCode::InvalidInput));
        assert_eq!(s.m.settings(), Ok(Settings::default()), "nothing saved");
        assert_eq!(
            s.direct.engine_settings(),
            EngineSettings::DEFAULT,
            "nothing applied"
        );
        let mut bad = changed();
        bad.queue.max_concurrent_downloads = 0;
        assert_eq!(s.m.set_settings(&bad, T0), Err(ErrorCode::InvalidInput));
        assert_eq!(s.m.settings(), Ok(Settings::default()));
    }

    #[test]
    fn with_bittorrent_off_torrents_and_magnets_are_refused() {
        let mut s = setup();
        let mut off = Settings::default();
        off.advanced.enable_bittorrent = false;
        s.m.set_settings(&off, T0).unwrap();
        let request = AddRequest {
            links: vec!["magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()],
            ..AddRequest::default()
        };
        let results = s.m.add_request(&request, T0).unwrap();
        assert!(
            matches!(
                results[0].outcome,
                AddOutcome::Failed {
                    code: ErrorCode::ProtocolDisabled
                }
            ),
            "{:?}",
            results[0].outcome
        );
        assert!(s.torrents.log().iter().all(|l| l != "add"));
    }

    #[test]
    fn a_reset_keeps_the_download_folder() {
        let mut s = setup();
        let mut mine = changed();
        mine.downloads.default_directory = if cfg!(windows) {
            "C:\\Mine".to_owned()
        } else {
            "/mine".to_owned()
        };
        s.m.set_settings(&mine, T0).unwrap();
        let reset = s.m.reset_settings(T0).unwrap();
        let mut expected = Settings::default();
        expected.downloads.default_directory = mine.downloads.default_directory.clone();
        assert_eq!(reset, expected);
        assert_eq!(s.direct.engine_settings(), EngineSettings::DEFAULT);
    }

    #[test]
    fn the_saved_settings_apply_when_the_app_starts() {
        let s = setup();
        s.db.save_sections(changed().sections().unwrap(), T0)
            .unwrap();
        let fake = FakeTransfer::new();
        let direct = fake.control();
        let mut m = Manager::open(Box::new(fake), Arc::clone(&s.db)).unwrap();
        m.apply_saved_settings(T0).unwrap();
        assert_eq!(direct.engine_settings(), changed().engine);
    }
}

/// Opening a finished download's file, and showing it in its folder (#61).
mod opening {
    use super::*;
    use std::fs;

    fn folder(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("v2-opening-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A manager with a download of `name` into `dir`, completed when `complete`.
    fn download(dir: &std::path::Path, name: &str, complete: bool) -> (Manager, String) {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        let spec = TransferSpec {
            directory: dir.to_path_buf(),
            file_name: Some(name.to_owned()),
            ..spec()
        };
        let id = m.add(DownloadKind::Http, spec, T0).unwrap();
        if complete {
            control.complete(TransferId(1));
        }
        m.pump(T0 + 1);
        (m, id)
    }

    #[test]
    fn a_completed_download_opens_its_own_file() {
        let dir = folder("file");
        let (m, id) = download(&dir, "a.zip", true);
        fs::write(dir.join("a.zip"), b"zip").unwrap();
        assert_eq!(m.file_to_open(&id, false), Ok(dir.join("a.zip")));
        assert_eq!(m.file_to_open("d-9999", false), Err(ErrorCode::NotFound));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unfinished_download_has_no_file_to_open() {
        let dir = folder("unfinished");
        let (m, id) = download(&dir, "a.zip", false);
        fs::write(dir.join("a.zip"), b"someone else's").unwrap();
        assert_eq!(m.file_to_open(&id, false), Err(ErrorCode::InvalidState));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_that_is_gone_is_reported_not_found() {
        let dir = folder("gone");
        let (m, id) = download(&dir, "a.zip", true);
        assert_eq!(m.file_to_open(&id, false), Err(ErrorCode::NotFound));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_program_opens_only_once_the_user_confirmed() {
        let dir = folder("program");
        for name in [
            "setup.exe",
            "install.MSI",
            "run.sh",
            "tool.AppImage",
            "start.bat",
        ] {
            let (m, id) = download(&dir, name, true);
            fs::write(dir.join(name), b"program").unwrap();
            assert_eq!(
                m.file_to_open(&id, false),
                Err(ErrorCode::ConfirmationRequired),
                "{name}"
            );
            assert_eq!(m.file_to_open(&id, true), Ok(dir.join(name)), "{name}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// On Linux a file the system would run is a program whatever its name.
    #[cfg(unix)]
    #[test]
    fn an_executable_file_is_a_program_whatever_its_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = folder("mode");
        let (m, id) = download(&dir, "notes.txt", true);
        fs::write(dir.join("notes.txt"), b"#!/bin/sh").unwrap();
        fs::set_permissions(dir.join("notes.txt"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            m.file_to_open(&id, false),
            Err(ErrorCode::ConfirmationRequired)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_link_at_the_files_name_is_never_opened() {
        let dir = folder("link");
        let outside = folder("link-outside");
        let (m, id) = download(&dir, "album", true);
        let link = dir.join("album");
        crate::fs_safety::test_links::folder_link(&outside, &link);
        assert_eq!(m.file_to_open(&id, true), Err(ErrorCode::InvalidPath));
        assert_eq!(
            m.folder_to_open(&id),
            Ok(FolderView::Folder(dir.clone())),
            "the folder, without selecting the link"
        );
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn open_folder_selects_the_file_or_shows_the_folder_when_the_file_is_gone() {
        let dir = folder("folder");
        let (m, id) = download(&dir, "a.zip", false);
        assert_eq!(m.folder_to_open(&id), Ok(FolderView::Folder(dir.clone())));
        fs::write(dir.join("a.zip"), b"zip").unwrap();
        assert_eq!(
            m.folder_to_open(&id),
            Ok(FolderView::Select(dir.join("a.zip")))
        );
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            m.folder_to_open(&id),
            Err(ErrorCode::DestinationMissing),
            "the folder is gone too"
        );
        assert_eq!(m.folder_to_open("d-9999"), Err(ErrorCode::NotFound));
    }
}

/// The engine's health as the app shows it, and "Restart transfer engine" (#39, #58).
mod engine_health {
    use super::*;
    use crate::domain::EngineHealth;

    #[test]
    fn the_engines_health_is_reported_as_the_engine_gives_it() {
        let (m, control, _id) = setup();
        assert_eq!(m.engine_health(), EngineHealth::Running);
        control.set_health(EngineHealth::Unavailable {
            code: ErrorCode::EngineMissing,
        });
        assert_eq!(
            m.engine_health(),
            EngineHealth::Unavailable {
                code: ErrorCode::EngineMissing
            }
        );
    }

    #[test]
    fn restart_engine_asks_the_engine_to_restart() {
        let (mut m, control, _id) = setup();
        m.restart_engine().unwrap();
        assert_eq!(control.log(), ["add", "restart"]);
    }

    #[test]
    fn the_health_serialises_for_the_ui() {
        let json = |h: EngineHealth| serde_json::to_value(h).unwrap();
        assert_eq!(
            json(EngineHealth::Running),
            serde_json::json!({"state": "running"})
        );
        assert_eq!(
            json(EngineHealth::Restarting { attempt: 2 }),
            serde_json::json!({"state": "restarting", "attempt": 2})
        );
        assert_eq!(
            json(EngineHealth::Unavailable {
                code: ErrorCode::EngineUnavailable
            }),
            serde_json::json!({"state": "unavailable", "code": "ENGINE_UNAVAILABLE"})
        );
    }
}

/// What the UI is sent (#58, V1's `get_snapshot`): every download in the list, those this build
/// can't act on, the engine's health and the last failure to save.
mod snapshot {
    use super::*;
    use crate::database::NewDownload;
    use crate::domain::{DownloadsSnapshot, EngineHealth, UnavailableDownload};
    use crate::transfer::Credentials;

    #[test]
    fn the_snapshot_lists_the_downloads_in_queue_order_then_the_finished_ones_newest_first() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        let named = |name: &str| TransferSpec {
            file_name: Some(name.to_owned()),
            ..spec()
        };
        let a = m.add(DownloadKind::Http, named("a"), T0).unwrap();
        let b = m.add(DownloadKind::Http, named("b"), T0 + 1).unwrap();
        let c = m.add(DownloadKind::Http, named("c"), T0 + 2).unwrap();
        let d = m.add(DownloadKind::Http, named("d"), T0 + 3).unwrap();
        control.complete(TransferId(1));
        control.complete(TransferId(2));
        m.pump(T0 + 4);
        let s: DownloadsSnapshot = m.snapshot();
        let ids: Vec<&str> = s.downloads.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, [c.as_str(), d.as_str(), b.as_str(), a.as_str()]);
        assert_eq!(s.engine, EngineHealth::Running);
        assert_eq!(s.storage_error, None);
        assert!(s.unavailable.is_empty());
        assert!(s.needs_login.is_empty());
    }

    #[test]
    fn the_snapshot_names_downloads_waiting_for_a_login_and_records_it_cant_act_on() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let login = {
            let mut m = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&db)).unwrap();
            let s = TransferSpec {
                credentials: Some(Credentials {
                    user_name: "u".to_owned(),
                    password: "p".into(),
                }),
                ..spec()
            };
            m.add(DownloadKind::Http, s, T0).unwrap()
        };
        let odd = NewDownload::from_transfer("d-0009", DownloadKind::Http, &spec(), T0 + 1);
        db.insert_download(&odd).unwrap();
        db.set_raw_status_for_test("d-0009", "teleporting");
        let m = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&db)).unwrap();
        let s = m.snapshot();
        assert_eq!(s.needs_login, vec![login]);
        assert_eq!(
            s.unavailable,
            vec![UnavailableDownload {
                id: "d-0009".to_owned(),
                source_url: "https://example.com/files/a.zip".to_owned(),
                file_name: Some("a.zip".to_owned()),
                directory: "downloads".to_owned(),
                created_at_ms: T0 + 1,
            }]
        );
    }

    #[test]
    fn a_failed_save_is_in_the_snapshot() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        db.delete_download(&id).unwrap();
        control.progress(TransferId(1), 10, Some(20));
        m.pump(T0 + 1);
        assert_eq!(m.snapshot().storage_error, Some(ErrorCode::NotFound));
    }

    #[test]
    fn the_snapshot_serialises_in_camel_case() {
        let (m, _control, _id) = setup();
        let json = serde_json::to_value(m.snapshot()).unwrap();
        for key in [
            "downloads",
            "unavailable",
            "needsLogin",
            "engine",
            "storageError",
        ] {
            assert!(json.get(key).is_some(), "{key} in {json}");
        }
    }
}

/// Commands over several downloads at once (V1's batch commands, #58): each id is tried, and the
/// result says which were done and why the others weren't.
mod batch {
    use super::*;
    use crate::domain::{BatchFailure, BatchResult, KeptFile, KeptReason};
    use std::fs;

    #[test]
    fn each_id_is_tried_and_failures_carry_their_code() {
        let (mut m, control, running) = setup();
        let done = m
            .add(
                DownloadKind::Http,
                TransferSpec {
                    file_name: Some("b.zip".to_owned()),
                    ..spec()
                },
                T0,
            )
            .unwrap();
        control.complete(TransferId(2));
        m.pump(T0 + 1);
        let ids = vec![running.clone(), "d-9999".to_owned(), done.clone()];
        let result = m.batch(&ids, Manager::pause).unwrap();
        assert_eq!(
            result,
            BatchResult {
                done: vec![running],
                failed: vec![
                    BatchFailure {
                        id: "d-9999".to_owned(),
                        code: ErrorCode::NotFound
                    },
                    BatchFailure {
                        id: done,
                        code: ErrorCode::InvalidState
                    },
                ],
                kept: Vec::new(),
            }
        );
    }

    #[test]
    fn too_many_ids_or_an_overlong_one_is_refused_with_nothing_done() {
        let (mut m, control, id) = setup();
        let many = vec![id.clone(); MAX_BATCH + 1];
        assert_eq!(m.batch(&many, Manager::pause), Err(ErrorCode::InvalidInput));
        let long = vec![id, "d".repeat(65)];
        assert_eq!(m.batch(&long, Manager::pause), Err(ErrorCode::InvalidInput));
        assert_eq!(control.log(), ["add"]);
    }

    #[test]
    fn removing_several_reports_the_files_kept_and_why() {
        let dir = std::env::temp_dir().join(format!("v2-batch-remove-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        let id = m
            .add(
                DownloadKind::Http,
                TransferSpec {
                    directory: dir.clone(),
                    ..spec()
                },
                T0,
            )
            .unwrap();
        control.progress(TransferId(1), 10, Some(10));
        control.complete(TransferId(1));
        m.pump(T0 + 1);
        fs::write(dir.join("a.zip"), vec![1u8; 11]).unwrap();
        let result = m.remove_many(std::slice::from_ref(&id), true).unwrap();
        assert_eq!(result.done, vec![id]);
        assert_eq!(
            result.kept,
            vec![KeptFile {
                path: dir.join("a.zip").to_string_lossy().into_owned(),
                reason: KeptReason::TooLarge,
                code: None,
            }]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_batch_result_serialises_in_camel_case() {
        let json = serde_json::to_value(BatchResult {
            done: vec!["d-0001".to_owned()],
            failed: vec![BatchFailure {
                id: "d-0002".to_owned(),
                code: ErrorCode::NotFound,
            }],
            kept: vec![KeptFile {
                path: "x".to_owned(),
                reason: KeptReason::Failed,
                code: Some(ErrorCode::PermissionDenied),
            }],
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "done": ["d-0001"],
                "failed": [{"id": "d-0002", "code": "NOT_FOUND"}],
                "kept": [{"path": "x", "reason": "failed", "code": "PERMISSION_DENIED"}],
            })
        );
    }
}

/// Torrents in the manager (#58, part 2): added and queued like direct downloads (PO decision on
/// #58), driven through the torrent contract, and stored without trackers.
mod torrents {
    use super::*;
    use crate::database::TorrentOrigin;
    use crate::manager::ContentFile;
    use crate::queue::QueueSettings;
    use crate::seeding::SeedPolicy;
    use crate::torrent::bencode::{encode, Value};
    use crate::torrent::tests::{album, resume_for, sha1_hex};
    use crate::torrent_engine::fake::{FakeTorrentControl, FakeTorrentEngine};
    use crate::torrent_engine::{TorrentId, TorrentSource, HELPER_STOPPED};
    use std::fs;

    const MAGNET: &str = "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=album\
                          &tr=https%3A%2F%2Ftracker.example%2Fannounce%3Fpasskey%3Dsecret-key";

    fn folder(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("v2-torrents-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn request(dir: &std::path::Path) -> TorrentRequest {
        TorrentRequest {
            origin: TorrentOrigin::Magnet {
                uri: MAGNET.to_owned(),
            },
            directory: dir.to_path_buf(),
            trackers: Vec::new(),
            choose_files: false,
            files: None,
            seeding: SeedPolicy::Never {},
            upload_limit: 0,
            download_limit: 0,
            in_order: false,
            ends_first: false,
        }
    }

    /// The album's metadata (`d4:info…e`) and its v1 info hash.
    fn metadata() -> (Vec<u8>, String) {
        let info = encode(&album());
        let mut m = b"d4:info".to_vec();
        m.extend(&info);
        m.push(b'e');
        (m, sha1_hex(&info))
    }

    fn resume_data() -> Vec<u8> {
        resume_for(
            &album(),
            vec![(
                "trackers",
                Value::List(vec![Value::List(vec![Value::str(
                    "https://tracker.example/announce?passkey=secret-key",
                )])]),
            )],
        )
    }

    struct Setup {
        m: Manager,
        torrents: FakeTorrentControl,
        direct: FakeControl,
        db: Arc<Database>,
    }

    fn with_db(db: &Arc<Database>, max: u32) -> Setup {
        let fake = FakeTransfer::new();
        let direct = fake.control();
        let lt = FakeTorrentEngine::new();
        let torrents = lt.control();
        let mut m = Manager::open(Box::new(fake), Arc::clone(db))
            .unwrap()
            .with_torrents(Box::new(lt));
        m.set_queue_settings(QueueSettings {
            max_concurrent_downloads: max,
            ..QueueSettings::default()
        })
        .unwrap();
        Setup {
            m,
            torrents,
            direct,
            db: Arc::clone(db),
        }
    }

    fn setup(max: u32) -> Setup {
        with_db(&Arc::new(Database::open_in_memory().unwrap()), max)
    }

    #[test]
    fn a_magnet_is_added_and_started_with_its_trackers_and_stored_without_them() {
        let dir = folder("magnet");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        s.m.pump(T0 + 1);
        let r = s.m.get(&id).unwrap();
        assert_eq!(r.kind, DownloadKind::Magnet);
        assert_eq!(r.status, DownloadStatus::FetchingMetadata);
        assert_eq!(
            r.file_name.as_deref(),
            Some("album"),
            "the magnet's name until the metadata's"
        );
        let spec = s.torrents.spec(TorrentId(1));
        assert_eq!(
            spec.source,
            TorrentSource::Magnet {
                uri: MAGNET.to_owned()
            },
            "this session keeps the trackers in memory"
        );
        assert_eq!(spec.directory, dir);

        let stored = s.db.torrent(&id).unwrap().unwrap();
        let options = stored.options.known().unwrap().clone();
        let TorrentOrigin::Magnet { uri } = &options.origin else {
            panic!("a magnet origin: {options:?}");
        };
        assert!(uri.starts_with("magnet:?xt=urn:btih:aaaa"), "{uri}");
        let everything = format!("{:?} {:?}", s.db.downloads().unwrap(), stored);
        assert!(
            !everything.contains("secret-key"),
            "no passkey stored: {everything}"
        );
        assert!(!everything.contains("tracker.example"), "no tracker stored");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_the_helper_reports_reaches_the_record_and_the_database() {
        let dir = folder("events");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        let (meta, hash) = metadata();
        s.torrents
            .metadata_known(TorrentId(1), "album", &hash, 32_000, meta.clone());
        s.torrents.progress(TorrentId(1), 16_000);
        s.m.pump(T0 + 1);
        let r = s.m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Downloading);
        assert_eq!(r.progress.completed_bytes, 16_000);
        assert_eq!(r.progress.total_bytes, Some(32_000));
        let d = s.db.downloads().unwrap().remove(0);
        assert_eq!(d.info_hash.as_deref(), Some(hash.as_str()));
        assert_eq!(
            s.db.torrent(&id).unwrap().unwrap().metadata,
            Some(meta),
            "its metadata is kept once known (#62)"
        );
        s.torrents.complete(TorrentId(1));
        s.m.pump(T0 + 2);
        let r = s.m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Completed);
        assert_eq!(r.completed_at_ms, Some(T0 + 2));
        assert!(s.m.queue().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn metadata_that_isnt_the_torrents_is_never_kept() {
        let dir = folder("bad-metadata");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        let (meta, _hash) = metadata();
        s.torrents
            .metadata_known(TorrentId(1), "album", &"b".repeat(40), 32_000, meta);
        s.m.pump(T0 + 1);
        assert_eq!(s.db.torrent(&id).unwrap().unwrap().metadata, None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resume_data_is_put_together_stripped_of_its_trackers_and_saved() {
        let dir = folder("resume");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        s.torrents.resume_data(TorrentId(1), &resume_data());
        s.m.pump(T0 + 1);
        let saved = s.db.torrent(&id).unwrap().unwrap().resume_data.unwrap();
        assert!(!String::from_utf8_lossy(&saved).contains("secret-key"));
        let (expected, _) = crate::torrent::strip_trackers(&resume_data()).unwrap();
        assert_eq!(saved, expected);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A manager with a keychain, for remembered trackers (#472, ADR-0021).
    fn with_keychain(db: &Arc<Database>, keychain: &crate::keychain::MemoryKeychain) -> Setup {
        let fake = FakeTransfer::new();
        let direct = fake.control();
        let lt = FakeTorrentEngine::new();
        let torrents = lt.control();
        let m =
            Manager::open_with_keychain(Box::new(fake), Arc::clone(db), Box::new(keychain.clone()))
                .unwrap()
                .with_torrents(Box::new(lt));
        Setup {
            m,
            torrents,
            direct,
            db: Arc::clone(db),
        }
    }

    const PASSKEY_TRACKER: &str = "https://tracker.example/announce?passkey=secret-key";
    const TYPED_TRACKER: &str = "udp://typed.example:6969";

    #[test]
    fn remembered_trackers_come_back_after_a_restart_and_never_reach_the_database() {
        let dir = folder("trackers-restart");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keychain =
            crate::keychain::MemoryKeychain::with_limit(crate::keychain::WINDOWS_ENTRY_CHARS);
        let id = {
            let mut s = with_keychain(&db, &keychain);
            let id =
                s.m.add_torrent(
                    TorrentRequest {
                        trackers: vec![TYPED_TRACKER.to_owned()],
                        ..request(&dir)
                    },
                    AddOptions::default(),
                    T0,
                )
                .unwrap();
            // Its file's own trackers come with its resume data, and are stripped before saving.
            s.torrents.resume_data(TorrentId(1), &resume_data());
            s.m.pump(T0 + 1);
            assert!(!s.m.torrent_details(&id).unwrap().trackers_saved);
            s.m.remember_trackers(&id).unwrap();
            assert!(s.m.torrent_details(&id).unwrap().trackers_saved);
            id
        };
        let saved = keychain.load_trackers(&id).unwrap().unwrap();
        assert!(
            saved.contains(&PASSKEY_TRACKER.to_owned())
                && saved.contains(&TYPED_TRACKER.to_owned()),
            "{saved:?}"
        );
        // Nothing of them in the database.
        for d in db.downloads().unwrap() {
            assert!(!format!("{d:?}").contains("secret-key"));
        }
        assert!(!format!("{:?}", db.torrent(&id).unwrap()).contains("secret-key"));

        let mut s = with_keychain(&db, &keychain);
        s.m.pump(T0 + 2);
        let trackers = s.torrents.spec(TorrentId(1)).trackers;
        assert!(
            trackers.contains(&PASSKEY_TRACKER.to_owned()),
            "{trackers:?}"
        );
        assert!(trackers.contains(&TYPED_TRACKER.to_owned()), "{trackers:?}");
        let details = s.m.torrent_details(&id).unwrap();
        assert!(details.trackers_saved && !details.trackers_missing);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trackers_not_remembered_or_lost_from_the_keychain_say_so_after_a_restart() {
        let dir = folder("trackers-lost");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keychain = crate::keychain::MemoryKeychain::default();
        let (kept, lost) = {
            let mut s = with_keychain(&db, &keychain);
            let kept =
                s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                    .unwrap();
            let lost =
                s.m.add_torrent(
                    request(&folder("trackers-lost-2")),
                    AddOptions::default(),
                    T0,
                )
                .unwrap();
            s.torrents.resume_data(TorrentId(2), &resume_data());
            s.m.pump(T0 + 1);
            s.m.remember_trackers(&lost).unwrap();
            (kept, lost)
        };
        keychain.delete_trackers(&lost).unwrap();
        let s = with_keychain(&db, &keychain);
        // Never remembered: as before, nothing to say.
        assert!(!s.m.torrent_details(&kept).unwrap().trackers_missing);
        // Remembered, and gone from the keychain: its details say why it has none.
        assert!(s.m.torrent_details(&lost).unwrap().trackers_missing);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trackers_are_forgotten_on_request_and_with_their_download() {
        let dir = folder("trackers-forget");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keychain = crate::keychain::MemoryKeychain::default();
        let mut s = with_keychain(&db, &keychain);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        s.torrents.resume_data(TorrentId(1), &resume_data());
        s.m.pump(T0 + 1);
        s.m.remember_trackers(&id).unwrap();
        s.m.forget_trackers(&id).unwrap();
        assert_eq!(keychain.load_trackers(&id), Ok(None));
        assert!(!s.m.torrent_details(&id).unwrap().trackers_saved);
        s.m.remember_trackers(&id).unwrap();
        s.m.remove(&id, false).unwrap();
        assert!(keychain.ids().is_empty(), "removed with its download");
        assert_eq!(
            crate::keychain::MemoryKeychain::refusing().save_trackers("x", &[]),
            Err(ErrorCode::KeychainUnavailable)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_refused_remember_keeps_nothing_and_says_so() {
        let dir = folder("trackers-refused");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut s = with_keychain(&db, &crate::keychain::MemoryKeychain::refusing());
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        assert_eq!(
            s.m.remember_trackers(&id),
            Err(ErrorCode::KeychainUnavailable)
        );
        assert!(!s.m.torrent_details(&id).unwrap().trackers_saved);
        assert_eq!(s.m.remember_trackers("nope"), Err(ErrorCode::NotFound));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn torrents_wait_for_a_slot_and_free_it_to_seed_or_choose_files() {
        let dir = folder("queue");
        let mut s = setup(1);
        let seeding = request(&dir);
        let a =
            s.m.add_torrent(
                TorrentRequest {
                    seeding: SeedPolicy::Unlimited {},
                    ..seeding
                },
                AddOptions::default(),
                T0,
            )
            .unwrap();
        let b = s.m.add(DownloadKind::Http, spec(), T0).unwrap();
        s.m.pump(T0 + 1);
        assert!(s.direct.log().is_empty(), "the torrent holds the one slot");
        assert_eq!(status(&s.m, &b), DownloadStatus::Queued);
        let (meta, hash) = metadata();
        s.torrents
            .metadata_known(TorrentId(1), "album", &hash, 32_000, meta);
        s.torrents.complete(TorrentId(1));
        s.m.pump(T0 + 2);
        assert_eq!(status(&s.m, &a), DownloadStatus::Seeding);
        assert_eq!(s.direct.log(), ["add"], "seeding frees the slot");

        let mut s = setup(1);
        let c =
            s.m.add_torrent(
                TorrentRequest {
                    choose_files: true,
                    ..request(&dir)
                },
                AddOptions::default(),
                T0,
            )
            .unwrap();
        s.m.add(DownloadKind::Http, spec(), T0).unwrap();
        let (meta, hash) = metadata();
        s.torrents
            .metadata_known(TorrentId(1), "album", &hash, 32_000, meta);
        s.m.pump(T0 + 1);
        assert_eq!(status(&s.m, &c), DownloadStatus::ChoosingFiles);
        assert_eq!(s.direct.log(), ["add"], "choosing files frees the slot");
        fs::remove_dir_all(&dir).unwrap();
    }

    const FIVE_MINUTES: u64 = 5 * 60 * 1000;

    fn peers(n: u32) -> TorrentActivity {
        TorrentActivity {
            peers: n,
            seeds: 0,
            uploaded_bytes: 0,
            seeding_secs: 0,
            seed_queued: false,
        }
    }

    /// One slot: a magnet that finds no peers, and a direct download queued behind it.
    fn dead_magnet(test: &str) -> (Setup, PathBuf, String, String) {
        let dir = folder(test);
        let mut s = setup(1);
        let a =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        let b = s.m.add(DownloadKind::Http, spec(), T0).unwrap();
        s.m.pump(T0);
        assert!(s.direct.log().is_empty(), "the torrent holds the one slot");
        (s, dir, a, b)
    }

    /// #595: a torrent with no peers and no data for 5 minutes says it waits for peers, and
    /// lets the next download have its slot (PO decision, changing #58's rule).
    #[test]
    fn a_torrent_without_peers_for_five_minutes_frees_its_slot() {
        let (mut s, dir, a, _) = dead_magnet("no-peers");
        s.m.pump(T0 + FIVE_MINUTES - 1);
        assert!(s.direct.log().is_empty(), "not yet");
        s.m.pump(T0 + FIVE_MINUTES);
        assert_eq!(status(&s.m, &a), DownloadStatus::Stalled);
        assert_eq!(s.direct.log(), ["add"], "the next download takes the slot");
        s.m.pump(T0 + FIVE_MINUTES + 1);
        assert_eq!(status(&s.m, &a), DownloadStatus::Stalled);
        assert_eq!(s.direct.log(), ["add"]);
        assert!(
            !s.torrents.log().contains(&"pause 1".to_owned()),
            "it keeps looking for peers"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torrent_with_peers_or_data_keeps_its_slot() {
        let (mut s, dir, a, _) = dead_magnet("some-peers");
        s.torrents.activity(TorrentId(1), peers(2));
        s.m.pump(T0 + FIVE_MINUTES);
        assert!(s.direct.log().is_empty(), "it has peers");

        s.torrents.activity(TorrentId(1), peers(0));
        s.torrents.progress(TorrentId(1), 1000);
        s.m.pump(T0 + 2 * FIVE_MINUTES - 1);
        assert!(s.direct.log().is_empty(), "data came 5 minutes ago");
        s.torrents.progress(TorrentId(1), 2000);
        s.m.pump(T0 + 3 * FIVE_MINUTES - 2);
        assert!(s.direct.log().is_empty(), "more data came");
        assert_eq!(status(&s.m, &a), DownloadStatus::Downloading);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Back with peers, it takes a free slot; with none free it waits at its place in the queue,
    /// and interrupts nothing (PO decision on #595).
    #[test]
    fn a_torrent_that_finds_peers_again_waits_for_a_slot_in_queue_order() {
        let (mut s, dir, a, b) = dead_magnet("peers-back");
        s.m.pump(T0 + FIVE_MINUTES);
        assert_eq!(s.direct.log(), ["add"], "the next download takes the slot");

        s.torrents.activity(TorrentId(1), peers(3));
        s.m.pump(T0 + FIVE_MINUTES + 1);
        assert_eq!(status(&s.m, &a), DownloadStatus::Queued);
        assert!(s.torrents.log().contains(&"pause 1".to_owned()));
        assert_eq!(
            s.direct.log(),
            ["add"],
            "the other download isn't interrupted"
        );

        s.direct.complete(TransferId(1));
        s.m.pump(T0 + FIVE_MINUTES + 2);
        assert_eq!(status(&s.m, &b), DownloadStatus::Completed);
        assert!(s.torrents.log().contains(&"resume 1".to_owned()));
        s.m.pump(T0 + FIVE_MINUTES + 3);
        assert_eq!(status(&s.m, &a), DownloadStatus::Downloading);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torrent_that_finds_peers_again_takes_a_free_slot() {
        let (mut s, dir, a, b) = dead_magnet("peers-free-slot");
        s.m.pump(T0 + FIVE_MINUTES);
        s.direct.complete(TransferId(1));
        s.m.pump(T0 + FIVE_MINUTES + 1);
        assert_eq!(status(&s.m, &b), DownloadStatus::Completed);
        assert_eq!(status(&s.m, &a), DownloadStatus::Stalled, "still no peers");

        s.torrents.activity(TorrentId(1), peers(3));
        s.torrents.progress(TorrentId(1), 1000);
        s.m.pump(T0 + FIVE_MINUTES + 2);
        assert_eq!(status(&s.m, &a), DownloadStatus::Downloading);
        assert!(!s.torrents.log().contains(&"pause 1".to_owned()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_are_chosen_and_the_choice_is_stored() {
        let dir = folder("choose");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(
                TorrentRequest {
                    choose_files: true,
                    ..request(&dir)
                },
                AddOptions::default(),
                T0,
            )
            .unwrap();
        assert_eq!(s.m.choose_files(&id, vec![1]), Err(ErrorCode::InvalidState));
        let (meta, hash) = metadata();
        s.torrents
            .metadata_known(TorrentId(1), "album", &hash, 32_000, meta);
        s.m.pump(T0 + 1);
        s.m.choose_files(&id, vec![1]).unwrap();
        assert!(s.torrents.log().contains(&"set_files 1 [1]".to_owned()));
        let options =
            s.db.torrent(&id)
                .unwrap()
                .unwrap()
                .options
                .known()
                .unwrap()
                .clone();
        assert_eq!(options.files, Some(vec![1]));
        assert!(!options.choose_files, "chosen");
        assert_eq!(
            s.m.choose_files("d-9999", vec![1]),
            Err(ErrorCode::NotFound)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_seeding_policy_and_limits_change_live_and_are_stored() {
        let dir = folder("policy");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        s.m.set_seeding(&id, SeedPolicy::Ratio { ratio: 2.0 })
            .unwrap();
        s.m.set_download_limits(
            &id,
            Limits {
                max_download_bps: Some(64 * 1024),
            },
        )
        .unwrap();
        assert!(s.torrents.log().contains(&"set_seeding 1".to_owned()));
        assert!(s
            .torrents
            .log()
            .contains(&"set_limits 1 0 65536".to_owned()));
        let options =
            s.db.torrent(&id)
                .unwrap()
                .unwrap()
                .options
                .known()
                .unwrap()
                .clone();
        assert_eq!(options.seeding, SeedPolicy::Ratio { ratio: 2.0 });
        assert_eq!(options.download_limit, 64 * 1024);
        assert_eq!(
            s.m.set_seeding(&id, SeedPolicy::Ratio { ratio: 1000.0 }),
            Err(ErrorCode::InvalidInput)
        );
        assert_eq!(
            s.m.set_download_connections(&id, 4),
            Err(ErrorCode::Unsupported),
            "libtorrent chooses its peers"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torrent_shows_its_peers_and_seeding_once_the_helper_reports_them() {
        let dir = folder("activity");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        s.m.pump(T0 + 1);
        let r = s.m.get(&id).unwrap();
        assert_eq!(
            r.torrent,
            Some(TorrentActivity {
                peers: 0,
                seeds: 0,
                uploaded_bytes: 0,
                seeding_secs: 0,
                seed_queued: false,
            }),
            "what the helper reported on adding it"
        );
        assert_eq!(r.requested_connections, None, "libtorrent chooses peers");
        s.torrents.activity(
            TorrentId(1),
            TorrentActivity {
                peers: 7,
                seeds: 2,
                uploaded_bytes: 4096,
                seeding_secs: 30,
                seed_queued: false,
            },
        );
        s.m.pump(T0 + 2);
        let r = s.m.get(&id).unwrap();
        assert_eq!(r.torrent.map(|t| (t.peers, t.seeds)), Some((7, 2)));
        assert_eq!(
            r.torrent.map(|t| (t.uploaded_bytes, t.seeding_secs)),
            Some((4096, 30))
        );
        s.m.set_download_limits(
            &id,
            Limits {
                max_download_bps: Some(64 * 1024),
            },
        )
        .unwrap();
        assert_eq!(s.m.get(&id).unwrap().speed_limit_bps, Some(64 * 1024));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torrent_read_back_after_a_restart_waits_for_the_helper_before_showing_peers() {
        let dir = folder("activity-restart");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut s = with_db(&db, 3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        s.m.set_download_limits(
            &id,
            Limits {
                max_download_bps: Some(64 * 1024),
            },
        )
        .unwrap();
        s.m.pump(T0 + 1);
        drop(s);
        let again = with_db(&db, 3);
        let r = again.m.get(&id).unwrap();
        assert_eq!(r.torrent, None, "nothing reported yet");
        assert_eq!(r.speed_limit_bps, Some(64 * 1024));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torrents_file_count_is_known_once_its_metadata_is_and_after_a_restart() {
        // #313: the list showed a folder for every download without a category, plain files
        // included. It needs to know whether a torrent has one file or several.
        let dir = folder("file-count");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut s = with_db(&db, 3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        assert_eq!(
            s.m.get(&id).unwrap().file_count,
            None,
            "before its metadata"
        );
        let (meta, hash) = metadata();
        s.torrents
            .metadata_known(TorrentId(1), "album", &hash, 32_000, meta);
        s.m.pump(T0 + 1);
        assert_eq!(
            s.m.get(&id).unwrap().file_count,
            Some(2),
            "the album's two files"
        );
        drop(s);
        let mut again = with_db(&db, 3);
        assert_eq!(
            again.m.get(&id).unwrap().file_count,
            Some(2),
            "read back from its metadata"
        );
        let direct = again.m.add(DownloadKind::Http, spec(), T0).unwrap();
        assert_eq!(
            again.m.get(&direct).unwrap().file_count,
            None,
            "a direct download has none"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The album's metadata is known to the helper and stored by the manager.
    fn with_metadata(s: &mut Setup, dir: &std::path::Path, choose_files: bool) -> String {
        let id =
            s.m.add_torrent(
                TorrentRequest {
                    choose_files,
                    ..request(dir)
                },
                AddOptions::default(),
                T0,
            )
            .unwrap();
        let (meta, hash) = metadata();
        s.torrents
            .metadata_known(TorrentId(1), "album", &hash, 32_000, meta);
        s.m.pump(T0 + 1);
        id
    }

    #[test]
    fn a_torrents_details_say_its_files_once_the_metadata_is_known() {
        let dir = folder("details");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        let before = s.m.torrent_details(&id).unwrap();
        assert_eq!(before.contents, None, "a magnet before its metadata");
        assert_eq!(before.chosen, None);
        assert_eq!(before.upload_limit_bps, 0);
        assert_eq!(before.seeding, SeedPolicy::Never {});

        let (meta, hash) = metadata();
        s.torrents
            .metadata_known(TorrentId(1), "album", &hash, 32_000, meta);
        s.m.pump(T0 + 1);
        let contents = s.m.torrent_details(&id).unwrap().contents.unwrap();
        assert_eq!(contents.name, "album");
        assert_eq!(contents.info_hash_v1, Some(hash));
        assert_eq!(contents.version, crate::torrent::TorrentVersion::V1);
        assert_eq!(contents.total_bytes, 32_000);
        assert_eq!(
            contents.files,
            [
                ContentFile {
                    index: 1,
                    path: "album/a.bin".to_owned(),
                    length: 20_000
                },
                ContentFile {
                    index: 2,
                    path: "album/b.bin".to_owned(),
                    length: 12_000
                },
            ]
        );
        assert_eq!(s.m.torrent_details("d-9999"), Err(ErrorCode::NotFound));
        let direct = s.m.add(DownloadKind::Http, spec(), T0).unwrap();
        assert_eq!(
            s.m.torrent_details(&direct),
            Err(ErrorCode::Unsupported),
            "not a torrent"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trackers_and_peers_come_from_the_helper_and_re_announcing_goes_to_it() {
        use crate::torrent_engine::{PeerStatus, TrackerState, TrackerStatus};
        let dir = folder("swarm");
        let mut s = setup(3);
        let id = with_metadata(&mut s, &dir, false);
        let tracker = TrackerStatus {
            url: "https://tracker.example/announce?passkey=REDACTED".to_owned(),
            tier: 0,
            state: TrackerState::Working,
            message: None,
            fails: 0,
            next_announce_secs: Some(1800),
            seeds: Some(4),
            peers: Some(9),
        };
        let peer = PeerStatus {
            ip: "203.0.113.7".to_owned(),
            port: 51413,
            download_speed_bps: 1024,
            upload_speed_bps: 0,
            seed: true,
            progress_permille: 1000,
            client: "Transmission 4.0".to_owned(),
        };
        s.torrents
            .set_swarm(TorrentId(1), vec![tracker.clone()], vec![peer.clone()]);
        assert_eq!(s.m.torrent_trackers(&id), Ok(vec![tracker]));
        assert_eq!(s.m.torrent_peers(&id), Ok(vec![peer]));
        s.m.reannounce(&id).unwrap();
        assert!(s.torrents.log().contains(&"reannounce 1".to_owned()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torrent_the_helper_doesnt_have_has_no_trackers_or_peers_to_show() {
        let dir = folder("swarm-paused");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(
                request(&dir),
                AddOptions {
                    start_paused: true,
                    ..AddOptions::default()
                },
                T0,
            )
            .unwrap();
        assert_eq!(s.m.torrent_trackers(&id), Err(ErrorCode::InvalidState));
        assert_eq!(s.m.torrent_peers(&id), Err(ErrorCode::InvalidState));
        assert_eq!(s.m.reannounce(&id), Err(ErrorCode::InvalidState));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torrent_is_added_to_download_in_order_with_its_files_ends_first() {
        // #470 (PO decision: two separate switches).
        let dir = folder("in-order-add");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(
                TorrentRequest {
                    in_order: true,
                    ends_first: true,
                    ..request(&dir)
                },
                AddOptions::default(),
                T0,
            )
            .unwrap();
        let spec = s.torrents.spec(TorrentId(1));
        assert!(spec.in_order && spec.ends_first);
        let stored =
            s.db.torrent(&id)
                .unwrap()
                .unwrap()
                .options
                .known()
                .unwrap()
                .clone();
        assert!(
            stored.in_order && stored.ends_first,
            "added again with them"
        );
        let details = s.m.torrent_details(&id).unwrap();
        assert!(details.in_order && details.ends_first);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_order_changes_live_each_switch_alone_and_is_stored() {
        let dir = folder("in-order-live");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        assert!(!s.torrents.spec(TorrentId(1)).in_order, "off by default");
        s.m.set_torrent_order(&id, true, false).unwrap();
        assert!(s
            .torrents
            .log()
            .contains(&"set_order 1 true false".to_owned()));
        s.m.set_torrent_order(&id, false, true).unwrap();
        assert!(s
            .torrents
            .log()
            .contains(&"set_order 1 false true".to_owned()));
        let stored =
            s.db.torrent(&id)
                .unwrap()
                .unwrap()
                .options
                .known()
                .unwrap()
                .clone();
        assert!(!stored.in_order && stored.ends_first);
        let details = s.m.torrent_details(&id).unwrap();
        assert!(!details.in_order && details.ends_first);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_order_is_only_for_a_torrent() {
        let mut s = setup(3);
        assert_eq!(
            s.m.set_torrent_order("nope", true, true),
            Err(ErrorCode::NotFound)
        );
    }

    #[test]
    fn the_upload_limit_changes_live_and_is_stored() {
        let dir = folder("upload");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        s.m.set_upload_limit(&id, 64 * 1024).unwrap();
        assert!(s
            .torrents
            .log()
            .contains(&"set_limits 1 65536 0".to_owned()));
        let stored =
            s.db.torrent(&id)
                .unwrap()
                .unwrap()
                .options
                .known()
                .unwrap()
                .clone();
        assert_eq!(stored.upload_limit, 64 * 1024);
        assert_eq!(
            s.m.torrent_details(&id).unwrap().upload_limit_bps,
            64 * 1024
        );
        assert_eq!(
            s.m.set_upload_limit(&id, crate::torrent_engine::MAX_RATE_LIMIT + 1),
            Err(ErrorCode::InvalidInput)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_dropped_from_a_torrent_are_kept_unless_the_user_asks_to_delete_them() {
        let dir = folder("drop");
        let mut s = setup(3);
        let id = with_metadata(&mut s, &dir, false);
        fs::create_dir_all(dir.join("album")).unwrap();
        fs::write(dir.join("album").join("a.bin"), vec![1u8; 20_000]).unwrap();
        fs::write(dir.join("album").join("b.bin"), vec![2u8; 12_000]).unwrap();

        assert_eq!(s.m.change_files(&id, vec![1], false), Ok(Vec::new()));
        assert!(dir.join("album").join("b.bin").exists(), "kept");
        assert_eq!(s.m.torrent_details(&id).unwrap().chosen, Some(vec![1]));

        s.m.change_files(&id, vec![1, 2], false).unwrap();
        assert_eq!(s.m.change_files(&id, vec![2], true), Ok(Vec::new()));
        assert!(
            !dir.join("album").join("a.bin").exists(),
            "deleted when asked"
        );
        assert!(dir.join("album").join("b.bin").exists(), "still chosen");
        assert_eq!(
            s.m.change_files(&id, Vec::new(), true),
            Err(ErrorCode::InvalidInput),
            "at least one file"
        );
        assert!(dir.join("album").join("b.bin").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_late_running_status_doesnt_undo_a_pause() {
        let dir = folder("late");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        s.m.pump(T0 + 1);
        s.m.pause(&id).unwrap();
        // The helper's snapshot from before it paused arrives after the pause.
        s.torrents.progress(TorrentId(1), 1000);
        s.m.pump(T0 + 2);
        assert_eq!(status(&s.m, &id), DownloadStatus::Paused);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torrent_waiting_for_a_seeding_slot_says_so() {
        let dir = folder("seed-queue");
        let mut s = setup(3);
        let id = with_metadata(&mut s, &dir, false);
        s.torrents.seed_queued(TorrentId(1), true);
        s.m.pump(T0 + 2);
        assert_eq!(
            s.m.get(&id).unwrap().torrent.map(|t| t.seed_queued),
            Some(true)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The helper reports a torrent that waits for a seeding slot as completed, then seeding once
    /// it has one (#578): it stays in the list all along, in the unfinished part while it seeds.
    #[test]
    fn a_torrent_that_leaves_the_seeding_queue_to_seed_stays_in_the_list() {
        let dir = folder("seed-from-queue");
        let mut s = setup(3);
        let id = with_metadata(&mut s, &dir, false);
        s.torrents.complete(TorrentId(1));
        s.torrents.seed_queued(TorrentId(1), true);
        s.m.pump(T0 + 2);
        assert_eq!(status(&s.m, &id), DownloadStatus::Completed);
        s.torrents.seed_queued(TorrentId(1), false);
        s.m.pump(T0 + 3);
        assert_eq!(status(&s.m, &id), DownloadStatus::Seeding);
        let listed: Vec<_> = s.m.snapshot().downloads.into_iter().map(|d| d.id).collect();
        assert_eq!(
            listed,
            [id.as_str()],
            "the seeding torrent is in the snapshot"
        );
        let order: Vec<_> = s.m.queue().into_iter().map(|e| e.id).collect();
        assert_eq!(
            order,
            [id.as_str()],
            "and in the queue order, with the unfinished ones"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pause_resume_and_cancel_go_to_the_helper() {
        let dir = folder("lifecycle");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        s.m.pump(T0 + 1);
        s.m.pause(&id).unwrap();
        s.m.pump(T0 + 2);
        assert_eq!(status(&s.m, &id), DownloadStatus::Paused);
        s.m.resume(&id).unwrap();
        s.m.pump(T0 + 3);
        assert_eq!(s.torrents.log(), ["add", "pause 1", "resume 1"]);
        s.m.cancel(&id).unwrap();
        s.m.pump(T0 + 4);
        assert_eq!(status(&s.m, &id), DownloadStatus::Removed);
        assert!(s.torrents.log().contains(&"remove 1".to_owned()));
        assert!(s.m.queue().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torrent_the_helper_lost_waits_for_it_to_come_back() {
        let dir = folder("lost");
        let mut s = setup(1);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        s.m.add(DownloadKind::Http, spec(), T0).unwrap();
        s.torrents.progress(TorrentId(1), 100);
        s.torrents.fail(
            TorrentId(1),
            TransferError::new(FailureClass::Transient, None, HELPER_STOPPED),
        );
        s.m.pump(T0 + 1);
        let r = s.m.get(&id).unwrap();
        assert_eq!(
            r.status,
            DownloadStatus::Queued,
            "not failed: it comes back"
        );
        assert!(r.error.is_some());
        assert!(s.direct.log().is_empty(), "it keeps its slot");
        // The supervisor adds it back under the same id.
        s.torrents.progress(TorrentId(1), 200);
        s.m.pump(T0 + 2);
        let r = s.m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Downloading);
        assert_eq!(r.error, None);
        assert_eq!(s.torrents.log(), ["add"], "the manager adds nothing itself");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn after_a_restart_a_torrent_comes_back_from_its_resume_data_without_trackers() {
        let dir = folder("restart");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let id = {
            let mut s = with_db(&db, 3);
            let id =
                s.m.add_torrent(
                    TorrentRequest {
                        origin: TorrentOrigin::File {
                            path: dir.join("album.torrent"),
                        },
                        files: Some(vec![1]),
                        upload_limit: 1024,
                        ..request(&dir)
                    },
                    AddOptions::default(),
                    T0,
                )
                .unwrap();
            s.torrents.progress(TorrentId(1), 100);
            s.torrents.resume_data(TorrentId(1), &resume_data());
            s.m.pump(T0 + 1);
            id
        };
        let mut s = with_db(&db, 3);
        s.m.pump(T0 + 2);
        assert_eq!(status(&s.m, &id), DownloadStatus::Queued);
        let log = s.torrents.log();
        assert_eq!(log.first().map(String::as_str), Some("upload 0"));
        assert_eq!(log.last().map(String::as_str), Some("add"));
        let (expected, _) = crate::torrent::strip_trackers(&resume_data()).unwrap();
        assert_eq!(s.torrents.uploaded(), expected);
        let spec = s.torrents.spec(TorrentId(1));
        assert_eq!(spec.source, TorrentSource::Resume {});
        assert!(
            spec.trackers.is_empty(),
            "trackers wait for the keychain (#70)"
        );
        assert_eq!(spec.upload_limit, 1024);
        assert_eq!(spec.directory, dir);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn after_a_restart_a_torrent_without_resume_data_comes_back_from_its_origin() {
        let dir = folder("origin");
        let db = Arc::new(Database::open_in_memory().unwrap());
        {
            let mut s = with_db(&db, 3);
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        }
        let mut s = with_db(&db, 3);
        s.m.pump(T0 + 1);
        let spec = s.torrents.spec(TorrentId(1));
        let TorrentSource::Magnet { uri } = spec.source else {
            panic!("from the magnet");
        };
        assert!(!uri.contains("tr="), "without its trackers: {uri}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_a_torrent_with_its_files_deletes_only_its_own() {
        let dir = folder("delete");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        let (meta, hash) = metadata();
        s.torrents
            .metadata_known(TorrentId(1), "album", &hash, 32_000, meta);
        s.torrents.complete(TorrentId(1));
        s.m.pump(T0 + 1);
        fs::create_dir_all(dir.join("album")).unwrap();
        fs::write(dir.join("album").join("a.bin"), vec![1u8; 20_000]).unwrap();
        fs::write(dir.join("album").join("b.bin"), vec![1u8; 12_000]).unwrap();
        fs::write(dir.join("other.txt"), b"not the torrent's").unwrap();
        assert_eq!(s.m.remove(&id, true), Ok(Vec::new()));
        assert!(
            !dir.join("album").exists(),
            "its files and its emptied folder"
        );
        assert!(dir.join("other.txt").exists());
        assert!(s.m.get(&id).is_none());
        assert!(!s.db.downloads().unwrap()[0].in_list);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn metadata_the_helper_can_give_only_a_moment_later_is_still_kept() {
        // #268: the field test found most magnets' metadata never saved. It was tried once, as
        // soon as the hash was known; the helper couldn't give it yet, and it was never tried
        // again.
        let dir = folder("late-metadata");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        let (meta, hash) = metadata();
        s.torrents.hash_known(TorrentId(1), "album", &hash, 32_000);
        s.m.pump(T0 + 1);
        assert_eq!(s.db.torrent(&id).unwrap().unwrap().metadata, None);
        s.torrents.metadata_ready(TorrentId(1), meta.clone());
        s.torrents.progress(TorrentId(1), 4_000);
        s.m.pump(T0 + 2);
        assert_eq!(s.db.torrent(&id).unwrap().unwrap().metadata, Some(meta));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_a_torrent_whose_metadata_wasnt_saved_still_deletes_its_files() {
        // #268: "removed, and its files deleted" was logged while the files stayed: without
        // stored metadata, the files to delete came out empty. The helper still knows them.
        let dir = folder("delete-unsaved");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        let (meta, hash) = metadata();
        s.torrents.hash_known(TorrentId(1), "album", &hash, 32_000);
        s.torrents.progress(TorrentId(1), 4_000);
        s.m.pump(T0 + 1);
        s.torrents.metadata_ready(TorrentId(1), meta);
        fs::create_dir_all(dir.join("album")).unwrap();
        fs::write(dir.join("album").join("a.bin"), vec![1u8; 20_000]).unwrap();
        assert_eq!(s.m.remove(&id, true), Ok(Vec::new()));
        assert!(!dir.join("album").exists(), "its files were deleted");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torrent_whose_files_cant_be_known_reports_them_kept() {
        // #268: when neither the database nor the helper has its metadata, its files can't be
        // worked out: they're reported kept, never as deleted.
        let dir = folder("delete-unknown");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        let (_meta, hash) = metadata();
        s.torrents.hash_known(TorrentId(1), "album", &hash, 32_000);
        s.torrents.progress(TorrentId(1), 4_000);
        s.m.pump(T0 + 1);
        let kept = s.m.remove(&id, true).unwrap();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[0].0, dir.join("album"));
        assert!(
            matches!(kept[0].1, crate::torrent_files::Kept::Failed(_)),
            "{kept:?}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn before_the_app_closes_every_torrents_resume_data_is_asked_for_and_saved() {
        let dir = folder("close");
        let mut s = setup(3);
        let id =
            s.m.add_torrent(request(&dir), AddOptions::default(), T0)
                .unwrap();
        s.m.pump(T0 + 1);
        // The helper answers save_resume with the data, as the real one does.
        let control = s.torrents.clone();
        let answer = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !control.log().contains(&"save_resume".to_owned()) {
                assert!(std::time::Instant::now() < deadline, "asked in time");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            control.resume_data(TorrentId(1), &resume_data());
        });
        s.m.prepare_to_close(std::time::Duration::from_secs(5), T0 + 2);
        answer.join().unwrap();
        assert!(s.db.torrent(&id).unwrap().unwrap().resume_data.is_some());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_link_that_isnt_a_magnet_or_a_bad_policy_is_refused_with_nothing_stored() {
        let dir = folder("refused");
        let mut s = setup(3);
        let bad = TorrentRequest {
            origin: TorrentOrigin::Magnet {
                uri: "https://example.com/a.torrent".to_owned(),
            },
            ..request(&dir)
        };
        assert_eq!(
            s.m.add_torrent(bad, AddOptions::default(), T0).err(),
            Some(ErrorCode::InvalidUrl)
        );
        let policy = TorrentRequest {
            seeding: SeedPolicy::Time { minutes: 0 },
            ..request(&dir)
        };
        assert_eq!(
            s.m.add_torrent(policy, AddOptions::default(), T0).err(),
            Some(ErrorCode::InvalidInput)
        );
        assert!(s.db.downloads().unwrap().is_empty());
        assert!(s.torrents.log().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_snapshot_shows_the_helpers_health() {
        let s = setup(3);
        assert_eq!(s.m.snapshot().torrent_engine, EngineHealth::Running);
        s.torrents
            .set_health(EngineHealth::Restarting { attempt: 1 });
        assert_eq!(
            s.m.snapshot().torrent_engine,
            EngineHealth::Restarting { attempt: 1 }
        );
    }

    #[test]
    fn without_a_torrent_engine_a_torrent_waits_and_says_why() {
        let dir = folder("no-engine");
        let fake = FakeTransfer::new();
        let mut m = in_memory(fake);
        let id = m
            .add_torrent(request(&dir), AddOptions::default(), T0)
            .unwrap();
        m.pump(T0 + 1);
        assert_eq!(status(&m, &id), DownloadStatus::Queued);
        assert!(matches!(
            m.snapshot().torrent_engine,
            EngineHealth::Unavailable { .. }
        ));
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// Categories and destinations in the manager (#31): a download's category, the folder and name
/// it is placed at, and what happens when the name is taken. The rules themselves are tested in
/// `destination` and `category`.
mod categories {
    use super::*;
    use crate::category::CategoryInput;
    use crate::destination::{Choice, FolderSettings, OnConflict, Placement};
    use crate::domain::{CategoryMove, DestinationCheck};
    use crate::naming::PART_FILE_SUFFIX;
    use crate::transfer::{Checkpoint, Resume, CHECKPOINT_FORMAT};
    use std::fs;
    use std::path::Path;

    /// A manager whose default folder is a fresh `dir`, with its database.
    fn in_folder(test: &str) -> (Manager, FakeControl, Arc<Database>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("v2-categories-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.save_section(
            &FolderSettings {
                default_directory: dir.to_string_lossy().into_owned(),
                ..FolderSettings::default()
            },
            T0,
        )
        .unwrap();
        let fake = FakeTransfer::new();
        let control = fake.control();
        let m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        (m, control, db, dir)
    }

    fn with_category(category_id: &str) -> AddOptions {
        AddOptions {
            category_id: Some(category_id.to_owned()),
            ..AddOptions::default()
        }
    }

    fn stored_category(db: &Database, id: &str) -> Option<String> {
        db.downloads()
            .unwrap()
            .into_iter()
            .find(|d| d.id == id)
            .expect("stored")
            .category_id
    }

    fn typed(name: &str) -> Choice {
        Choice {
            file_name: Some(name.to_owned()),
            ..Choice::default()
        }
    }

    #[test]
    fn a_download_added_with_a_category_keeps_it_after_a_restart() {
        let (mut m, _control, db, dir) = in_folder("added");
        let id = m
            .add_with(DownloadKind::Http, spec(), with_category("video"), T0)
            .unwrap();
        assert_eq!(m.get(&id).unwrap().category_id.as_deref(), Some("video"));
        assert_eq!(stored_category(&db, &id).as_deref(), Some("video"));
        // An unknown category adds nothing.
        assert_eq!(
            m.add_with(DownloadKind::Http, spec(), with_category("c-404"), T0),
            Err(ErrorCode::NotFound)
        );
        assert_eq!(db.downloads().unwrap().len(), 1);
        drop(m);
        let m = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&db)).unwrap();
        assert_eq!(m.get(&id).unwrap().category_id.as_deref(), Some("video"));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A finished `a.zip` of 4096 bytes in `dir`, with no category.
    fn finished_in(m: &mut Manager, control: &FakeControl, dir: &std::path::Path) -> String {
        let spec = TransferSpec {
            directory: dir.to_path_buf(),
            ..spec()
        };
        let id = m.add(DownloadKind::Http, spec, T0).unwrap();
        control.progress(TransferId(1), 4096, Some(4096));
        control.complete(TransferId(1));
        m.pump(T0 + 1);
        assert_eq!(m.get(&id).unwrap().status, DownloadStatus::Completed);
        fs::write(dir.join("a.zip"), vec![7u8; 4096]).unwrap();
        id
    }

    fn stored_directory(db: &Database, id: &str) -> String {
        db.downloads()
            .unwrap()
            .into_iter()
            .find(|d| d.id == id)
            .expect("stored")
            .directory
    }

    #[test]
    fn a_finished_download_moves_to_its_new_categorys_folder() {
        let (mut m, control, db, dir) = in_folder("move");
        let id = finished_in(&mut m, &control, &dir);
        let documents = dir.join("Documents");
        let moved = m.set_download_category(&id, Some("documents")).unwrap();
        let path = documents.join("a.zip");
        assert_eq!(
            moved,
            CategoryMove::Moved {
                path: path.to_string_lossy().into_owned()
            }
        );
        assert_eq!(fs::read(&path).unwrap(), vec![7u8; 4096]);
        assert!(!dir.join("a.zip").exists());
        let r = m.get(&id).unwrap();
        assert_eq!(r.category_id.as_deref(), Some("documents"));
        assert_eq!(Path::new(&r.directory), documents);
        assert_eq!(Path::new(&stored_directory(&db, &id)), documents);
        // Clearing the category brings it back to the default folder.
        m.set_download_category(&id, None).unwrap();
        assert!(dir.join("a.zip").is_file());
        assert_eq!(Path::new(&m.get(&id).unwrap().directory), dir);
        assert_eq!(stored_category(&db, &id), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_finished_file_from_a_metalink_moves_like_any_other() {
        let (_, _, db, dir) = in_folder("move-metalink");
        let fake = FakeTransfer::with_capabilities(Capabilities {
            metalink: true,
            ..Capabilities::sample()
        });
        let control = fake.control();
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        m.set_metalink_enabled(true);
        let spec = TransferSpec {
            directory: dir.clone(),
            ..spec()
        };
        let id = m.add(DownloadKind::Metalink, spec, T0).unwrap();
        control.progress(TransferId(1), 4096, Some(4096));
        control.complete(TransferId(1));
        m.pump(T0 + 1);
        fs::write(dir.join("a.zip"), vec![7u8; 4096]).unwrap();
        let moved = m.set_download_category(&id, Some("documents")).unwrap();
        assert!(matches!(moved, CategoryMove::Moved { .. }), "{moved:?}");
        assert!(dir.join("Documents").join("a.zip").is_file());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_moved_download_takes_the_next_free_name_and_replaces_nothing() {
        let (mut m, control, db, dir) = in_folder("move-taken");
        let id = finished_in(&mut m, &control, &dir);
        let documents = dir.join("Documents");
        fs::create_dir_all(&documents).unwrap();
        fs::write(documents.join("a.zip"), b"keep me").unwrap();
        let moved = m.set_download_category(&id, Some("documents")).unwrap();
        let path = documents.join("a (1).zip");
        assert_eq!(
            moved,
            CategoryMove::Moved {
                path: path.to_string_lossy().into_owned()
            }
        );
        assert_eq!(fs::read(documents.join("a.zip")).unwrap(), b"keep me");
        assert_eq!(fs::read(&path).unwrap(), vec![7u8; 4096]);
        let r = m.get(&id).unwrap();
        assert_eq!(r.file_name.as_deref(), Some("a (1).zip"));
        let stored = db
            .downloads()
            .unwrap()
            .into_iter()
            .find(|d| d.id == id)
            .unwrap();
        assert_eq!(stored.file_name.as_deref(), Some("a (1).zip"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_finished_file_that_is_gone_stays_and_the_category_still_changes() {
        let (mut m, control, db, dir) = in_folder("move-gone");
        let id = finished_in(&mut m, &control, &dir);
        fs::remove_file(dir.join("a.zip")).unwrap();
        let moved = m.set_download_category(&id, Some("documents")).unwrap();
        assert_eq!(
            moved,
            CategoryMove::Stayed {
                path: dir.join("a.zip").to_string_lossy().into_owned(),
                code: ErrorCode::NotFound,
            }
        );
        assert_eq!(stored_category(&db, &id).as_deref(), Some("documents"));
        assert_eq!(Path::new(&m.get(&id).unwrap().directory), dir);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn saved_checkpoint() -> Checkpoint {
        Checkpoint {
            format: CHECKPOINT_FORMAT,
            source: "https://example.com/files/a.zip".to_owned(),
            total: 4096,
            etag: Some("\"v1\"".to_owned()),
            last_modified: None,
            content_encoding: None,
            durable: vec![(0, 1024)],
        }
    }

    /// `a.zip` in `dir`, 1024 of 4096 bytes in, with a saved checkpoint and its part file.
    fn started_in(m: &mut Manager, control: &FakeControl, dir: &std::path::Path) -> String {
        let spec = TransferSpec {
            directory: dir.to_path_buf(),
            ..spec()
        };
        let id = m.add(DownloadKind::Http, spec, T0).unwrap();
        control.progress(TransferId(1), 1024, Some(4096));
        control.emit(TransferEvent::Checkpoint {
            id: TransferId(1),
            checkpoint: saved_checkpoint(),
        });
        m.pump(T0 + 1);
        fs::write(
            dir.join(format!("a.zip{PART_FILE_SUFFIX}")),
            vec![7u8; 1024],
        )
        .unwrap();
        id
    }

    #[test]
    fn a_paused_download_moves_its_part_file_and_resumes_from_its_checkpoint_there() {
        let (mut m, control, db, dir) = in_folder("move-paused");
        let id = started_in(&mut m, &control, &dir);
        m.pause(&id).unwrap();
        m.pump(T0 + 2);
        assert_eq!(m.get(&id).unwrap().status, DownloadStatus::Paused);
        let documents = dir.join("Documents");
        let moved = m.set_download_category(&id, Some("documents")).unwrap();
        assert_eq!(
            moved,
            CategoryMove::Moved {
                path: documents.join("a.zip").to_string_lossy().into_owned()
            }
        );
        assert!(control.log().contains(&"release 1".to_owned()));
        let part = documents.join(format!("a.zip{PART_FILE_SUFFIX}"));
        assert_eq!(fs::read(&part).unwrap(), vec![7u8; 1024]);
        assert!(!dir.join(format!("a.zip{PART_FILE_SUFFIX}")).exists());
        assert_eq!(Path::new(&stored_directory(&db, &id)), documents);
        assert_eq!(m.get(&id).unwrap().status, DownloadStatus::Paused);
        m.pump(T0 + 3);
        assert_eq!(
            m.get(&id).unwrap().status,
            DownloadStatus::Paused,
            "still paused"
        );

        m.resume(&id).unwrap();
        m.pump(T0 + 4);
        let again = control.spec(TransferId(2));
        assert_eq!(again.directory, documents);
        assert_eq!(again.file_name.as_deref(), Some("a.zip"));
        assert_eq!(
            again.resume,
            Some(Resume::Checkpoint {
                checkpoint: saved_checkpoint()
            })
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_download_moves_its_part_file_under_a_free_name_and_retries_there() {
        let (mut m, control, _db, dir) = in_folder("move-failed");
        let id = started_in(&mut m, &control, &dir);
        control.fail(
            TransferId(1),
            TransferError::new(FailureClass::Permanent, None, "gone"),
        );
        m.pump(T0 + 2);
        let documents = dir.join("Documents");
        fs::create_dir_all(&documents).unwrap();
        // Another download's unfinished "a.zip" is there: the name is taken.
        fs::write(
            documents.join(format!("a.zip{PART_FILE_SUFFIX}")),
            b"theirs",
        )
        .unwrap();
        let moved = m.set_download_category(&id, Some("documents")).unwrap();
        assert_eq!(
            moved,
            CategoryMove::Moved {
                path: documents.join("a (1).zip").to_string_lossy().into_owned()
            }
        );
        assert_eq!(
            fs::read(documents.join(format!("a.zip{PART_FILE_SUFFIX}"))).unwrap(),
            b"theirs"
        );
        let part = documents.join(format!("a (1).zip{PART_FILE_SUFFIX}"));
        assert_eq!(fs::read(&part).unwrap(), vec![7u8; 1024]);
        m.retry(&id).unwrap();
        m.pump(T0 + 3);
        let again = control.spec(TransferId(2));
        assert_eq!(again.directory, documents);
        assert_eq!(again.file_name.as_deref(), Some("a (1).zip"));
        assert!(matches!(again.resume, Some(Resume::Checkpoint { .. })));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_running_download_is_paused_moved_and_resumed() {
        let (mut m, control, db, dir) = in_folder("move-running");
        let id = started_in(&mut m, &control, &dir);
        assert_eq!(m.get(&id).unwrap().status, DownloadStatus::Downloading);
        let documents = dir.join("Documents");
        assert_eq!(
            m.set_download_category(&id, Some("documents")),
            Ok(CategoryMove::Moving)
        );
        assert!(control.log().contains(&"pause 1".to_owned()));
        assert_eq!(stored_category(&db, &id).as_deref(), Some("documents"));
        // Once the engine has paused it, it moves and carries on from its checkpoint.
        m.pump(T0 + 2);
        assert!(control.log().contains(&"release 1".to_owned()));
        let part = documents.join(format!("a.zip{PART_FILE_SUFFIX}"));
        assert_eq!(fs::read(&part).unwrap(), vec![7u8; 1024]);
        let again = control.spec(TransferId(2));
        assert_eq!(again.directory, documents);
        assert!(matches!(again.resume, Some(Resume::Checkpoint { .. })));
        assert_ne!(m.get(&id).unwrap().status, DownloadStatus::Paused);
        assert_eq!(Path::new(&stored_directory(&db, &id)), documents);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_category_change_checks_the_category_and_the_download() {
        let (mut m, control, _db, dir) = in_folder("set");
        let id = finished_in(&mut m, &control, &dir);
        assert_eq!(
            m.set_download_category(&id, Some("c-404")),
            Err(ErrorCode::NotFound)
        );
        assert_eq!(
            m.set_download_category("d-404", Some("video")),
            Err(ErrorCode::NotFound)
        );
        assert!(dir.join("a.zip").is_file(), "nothing moved");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_deleted_categorys_downloads_are_left_without_one_and_still_save() {
        let (mut m, control, db, dir) = in_folder("deleted");
        let mine = m
            .create_category(&CategoryInput {
                name: "Mine".to_owned(),
                color: "#112233".to_owned(),
                icon: "folder".to_owned(),
                extensions: vec!["zip".to_owned()],
                directory: None,
            })
            .unwrap();
        assert_eq!(m.categories().unwrap().last(), Some(&mine));
        let id = m
            .add_with(DownloadKind::Http, spec(), with_category(&mine.id), T0)
            .unwrap();
        m.delete_category(&mine.id).unwrap();
        assert_eq!(m.get(&id).unwrap().category_id, None);
        // The next save of the record doesn't name the deleted category.
        m.pump(T0);
        control.complete(TransferId(1));
        m.pump(T0);
        assert_eq!(m.snapshot().storage_error, None);
        assert_eq!(stored_category(&db, &id), None);
        assert_eq!(
            m.delete_category("video"),
            Err(ErrorCode::InvalidState),
            "built in"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_name_learned_after_the_start_sets_the_automatic_category_and_keeps_the_folder() {
        // PO decision on #31: the server's name categorises the download; nothing is moved.
        let (mut m, control, db, dir) = in_folder("learned");
        // Three run at once, as before the default became 2 (#351).
        m.set_queue_settings(QueueSettings {
            max_concurrent_downloads: 3,
            ..QueueSettings::default()
        })
        .unwrap();
        let unnamed = || TransferSpec {
            urls: vec!["https://example.com/download.php?id=3".to_owned()],
            directory: dir.clone(),
            file_name: None,
            ..spec()
        };
        let id = m.add(DownloadKind::Http, unnamed(), T0).unwrap();
        m.pump(T0);
        assert_eq!(m.get(&id).unwrap().category_id, None);
        control.named(TransferId(1), "report.pdf");
        m.pump(T0);
        let r = m.get(&id).unwrap();
        assert_eq!(r.category_id.as_deref(), Some("documents"));
        assert_eq!(PathBuf::from(&r.directory), dir, "not moved");
        assert_eq!(stored_category(&db, &id).as_deref(), Some("documents"));

        // A chosen category stays.
        let chosen = m
            .add_with(DownloadKind::Http, unnamed(), with_category("music"), T0)
            .unwrap();
        m.pump(T0);
        control.named(TransferId(2), "report.pdf");
        m.pump(T0);
        assert_eq!(
            m.get(&chosen).unwrap().category_id.as_deref(),
            Some("music")
        );

        // With automatic categories off, none is set.
        db.save_section(
            &FolderSettings {
                auto_categorize: false,
                default_directory: dir.to_string_lossy().into_owned(),
                ..FolderSettings::default()
            },
            T0,
        )
        .unwrap();
        let off = m.add(DownloadKind::Http, unnamed(), T0).unwrap();
        m.pump(T0);
        control.named(TransferId(3), "report.pdf");
        m.pump(T0);
        assert_eq!(m.get(&off).unwrap().category_id, None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_destination_check_shows_what_adding_would_do() {
        let (m, _control, _db, dir) = in_folder("check");
        let url = "https://example.com/files/report.pdf";
        assert_eq!(
            m.check_destination(url, &Choice::default()),
            Ok(DestinationCheck {
                directory: dir.join("Documents").to_string_lossy().into_owned(),
                directory_exists: false,
                automatic_directory: true,
                category_id: Some("documents".to_owned()),
                file_name: Some("report.pdf".to_owned()),
                path: Some(
                    dir.join("Documents")
                        .join("report.pdf")
                        .to_string_lossy()
                        .into_owned()
                ),
                file_exists: false,
                partial_download_exists: false,
                suggested_name: None,
            })
        );
        // A typed name keeps the link's file type (V1 #46).
        let check = m.check_destination(url, &typed("Annual report")).unwrap();
        assert_eq!(check.file_name.as_deref(), Some("Annual report.pdf"));
        // A link the server names: no name, no category, the default folder.
        let check = m
            .check_destination("https://example.com/download.php?id=3", &Choice::default())
            .unwrap();
        assert_eq!(
            (
                check.file_name,
                check.category_id,
                PathBuf::from(check.directory)
            ),
            (None, None, dir.clone())
        );
        assert_eq!(
            m.check_destination(url, &typed("a/b")),
            Err(ErrorCode::InvalidFilename)
        );
        let long = format!(
            "https://example.com/{}.pdf",
            "x".repeat(crate::request::MAX_URL_BYTES)
        );
        assert_eq!(
            m.check_destination(&long, &Choice::default()),
            Err(ErrorCode::InvalidUrl)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// #277: a taken name is shown at its full path, which core joins in the platform's
    /// separator, even for a folder typed with `/`.
    #[test]
    fn a_taken_name_is_shown_at_its_full_path() {
        let (m, _control, _db, dir) = in_folder("full-path");
        fs::write(dir.join("report.pdf"), b"there").unwrap();
        let chosen = Choice {
            directory: Some(dir.to_string_lossy().replace('\\', "/")),
            ..Choice::default()
        };
        let url = "https://example.com/files/report.pdf";
        let want = dir.join("report.pdf").to_string_lossy().into_owned();
        let check = m.check_destination(url, &chosen).unwrap();
        assert_eq!(check.path.as_deref(), Some(want.as_str()));
        let Ok(Placement::Conflict(conflict)) = m.place(url, &chosen, OnConflict::Ask) else {
            panic!("a conflict")
        };
        assert_eq!(conflict.path.as_deref(), Some(want.as_str()));
        // A link the server names has no path yet.
        let unnamed = m
            .check_destination("https://example.com/download.php?id=3", &chosen)
            .unwrap();
        assert_eq!(unnamed.path, None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn placing_creates_the_category_subfolder_and_nothing_else() {
        let (m, _control, _db, dir) = in_folder("subfolder");
        let url = "https://example.com/files/ubuntu.iso";
        let Ok(Placement::Placed(place)) = m.place(url, &Choice::default(), OnConflict::Ask) else {
            panic!("placed")
        };
        assert_eq!(place.directory, dir.join("Disk images"));
        assert!(place.directory.is_dir(), "created");
        // A chosen folder must exist: it isn't created.
        let missing = dir.join("missing");
        let chosen = Choice {
            directory: Some(missing.to_string_lossy().into_owned()),
            ..Choice::default()
        };
        assert_eq!(
            m.place(url, &chosen, OnConflict::Ask),
            Err(ErrorCode::DestinationMissing)
        );
        assert!(!missing.exists());
        // Nor is a missing default folder.
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            m.place(url, &Choice::default(), OnConflict::Ask),
            Err(ErrorCode::DestinationMissing)
        );
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_the_category_subfolder_is_refused() {
        let (m, _control, _db, dir) = in_folder("link");
        let elsewhere = dir.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("Disk images")).unwrap();
        assert_eq!(
            m.place(
                "https://example.com/files/ubuntu.iso",
                &Choice::default(),
                OnConflict::Ask
            ),
            Err(ErrorCode::InvalidPath)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_taken_name_is_asked_about_or_renamed_never_replaced() {
        // PO decision on #31: ask or rename only.
        let (mut m, _control, _db, dir) = in_folder("conflict");
        let documents = dir.join("Documents");
        fs::create_dir_all(&documents).unwrap();
        fs::write(documents.join("report.pdf"), b"keep me").unwrap();
        let url = "https://example.com/files/report.pdf";

        let Ok(Placement::Conflict(check)) = m.place(url, &Choice::default(), OnConflict::Ask)
        else {
            panic!("asked")
        };
        assert!(check.file_exists);
        assert_eq!(check.suggested_name.as_deref(), Some("report (1).pdf"));

        let Ok(Placement::Placed(place)) = m.place(url, &Choice::default(), OnConflict::Rename)
        else {
            panic!("renamed")
        };
        assert_eq!(place.directory, documents);
        assert_eq!(place.file_name.as_deref(), Some("report (1).pdf"));
        assert_eq!(place.category_id.as_deref(), Some("documents"));
        assert_eq!(fs::read(documents.join("report.pdf")).unwrap(), b"keep me");

        // A download waiting in the list takes its name too, before it has any file.
        let waiting = TransferSpec {
            directory: documents.clone(),
            file_name: Some("report (1).pdf".to_owned()),
            ..spec()
        };
        m.add_with(
            DownloadKind::Http,
            waiting,
            AddOptions {
                start_paused: true,
                ..AddOptions::default()
            },
            T0,
        )
        .unwrap();
        let Ok(Placement::Placed(place)) = m.place(url, &Choice::default(), OnConflict::Rename)
        else {
            panic!("renamed")
        };
        assert_eq!(place.file_name.as_deref(), Some("report (2).pdf"));

        // A free name is placed as it is, whatever the choice.
        let Ok(Placement::Placed(place)) = m.place(url, &typed("Fresh"), OnConflict::Ask) else {
            panic!("placed")
        };
        assert_eq!(place.file_name.as_deref(), Some("Fresh.pdf"));
        fs::remove_dir_all(&dir).unwrap();
    }
}

mod adding {
    //! The Add dialog's request (#60): a result for each link, conflicts, duplicates, a chosen
    //! folder, and the options that reach the engines.
    use super::*;
    use crate::destination::{FolderSettings, OnConflict};
    use crate::domain::CategoryMove;
    use crate::manager::adding::{
        AddOutcome, AddRequest, Duplicate, FileChoice, StoppedDownload, MAX_ADD,
    };
    use crate::naming::PART_FILE_SUFFIX;
    use crate::seeding::SeedPolicy;
    use crate::torrent::bencode::{encode, Value};
    use crate::torrent::tests::{file, multi, sha1_hex, torrent};
    use crate::torrent_engine::fake::{FakeTorrentControl, FakeTorrentEngine};
    use crate::torrent_engine::TorrentId;
    use crate::transfer::{Checksum, Credentials, HashAlgorithm, Header, SshKey};
    use std::fs;
    use std::path::Path;

    const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    struct Setup {
        m: Manager,
        direct: FakeControl,
        torrents: FakeTorrentControl,
        db: Arc<Database>,
        dir: PathBuf,
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// A manager with both engines, whose default folder is a fresh folder.
    fn setup(test: &str) -> Setup {
        let dir = std::env::temp_dir().join(format!("v2-adding-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        // Downloads go in the folder itself: category subfolders are #31's tests.
        db.save_section(
            &FolderSettings {
                default_directory: dir.to_string_lossy().into_owned(),
                category_subfolders: false,
                ..FolderSettings::default()
            },
            T0,
        )
        .unwrap();
        let fake = FakeTransfer::with_capabilities(with_sftp());
        let direct = fake.control();
        let lt = FakeTorrentEngine::new();
        let torrents = lt.control();
        let m = Manager::open(Box::new(fake), Arc::clone(&db))
            .unwrap()
            .with_torrents(Box::new(lt));
        Setup {
            m,
            direct,
            torrents,
            db,
            dir,
        }
    }

    /// The sample engine, which downloads over SFTP too.
    fn with_sftp() -> Capabilities {
        let mut caps = Capabilities::sample();
        let mut sftp = caps.protocols[0];
        sftp.kind = DownloadKind::Sftp;
        caps.protocols.push(sftp);
        caps
    }

    fn links(links: &[&str]) -> AddRequest {
        AddRequest {
            links: links.iter().map(|l| (*l).to_owned()).collect(),
            ..AddRequest::default()
        }
    }

    fn added(outcome: &AddOutcome) -> String {
        match outcome {
            AddOutcome::Added { id } => id.clone(),
            other => panic!("not added: {other:?}"),
        }
    }

    /// The album, with a video as its largest file, written as a `.torrent` in `dir`; and its v1
    /// info hash.
    fn album_file(dir: &Path) -> (PathBuf, String) {
        let info = multi(
            "album",
            vec![file(&["clip.mp4"], 20_000), file(&["notes.txt"], 12_000)],
            16_384,
            2,
        );
        let hash = sha1_hex(&encode(&info));
        let bytes = torrent(
            info,
            vec![("announce", Value::str("https://tracker.example/announce"))],
        );
        let path = dir.join("album.torrent");
        fs::write(&path, bytes).unwrap();
        (path, hash)
    }

    /// #568 (PO decision, as browsers do): the server names a link's file, its
    /// `Content-Disposition` name first; the list shows the link's name until it does. A typed
    /// name (or the browser's suggestion in its place) is kept, with the link's file type.
    #[test]
    fn the_server_names_a_links_file_unless_a_name_was_typed() {
        let mut s = setup("server-names");
        let link = "https://site.example/download/setup.exe";
        let id = added(&s.m.add_request(&links(&[link]), T0).unwrap()[0].outcome);
        s.m.pump(T0);
        assert_eq!(
            s.direct.spec(TransferId(1)).file_name,
            None,
            "the engine takes the server's name"
        );
        assert_eq!(
            s.m.get(&id).unwrap().file_name.as_deref(),
            Some("setup.exe"),
            "the link's name until the server answers"
        );
        s.direct.named(TransferId(1), "Setup-2.1.exe");
        s.m.pump(T0 + 1);
        assert_eq!(
            s.m.get(&id).unwrap().file_name.as_deref(),
            Some("Setup-2.1.exe")
        );

        let typed = AddRequest {
            file_name: Some("Installer".to_owned()),
            allow_duplicate: true,
            ..links(&[link])
        };
        added(&s.m.add_request(&typed, T0 + 2).unwrap()[0].outcome);
        s.m.pump(T0 + 2);
        assert_eq!(
            s.direct.spec(TransferId(2)).file_name.as_deref(),
            Some("Installer.exe")
        );
    }

    #[test]
    fn the_automatic_category_follows_the_name_the_server_sends() {
        // #568 (PO decisions): the link's category until the server answers, then the server's
        // name's; the file stays in the folder it started in. A chosen category or a typed name
        // keeps what it had.
        let link = "https://site.example/download/setup.zip";
        // Adds `request`, does `then`, and has the server name the file `name`: its category.
        let category =
            |case: &str, request: AddRequest, then: &dyn Fn(&mut Manager, &str), name| {
                let mut s = setup(case);
                let id = added(&s.m.add_request(&request, T0).unwrap()[0].outcome);
                s.m.pump(T0);
                then(&mut s.m, &id);
                s.m.pump(T0 + 1);
                let before = s.m.get(&id).unwrap().clone();
                s.direct.named(TransferId(1), name);
                s.m.pump(T0 + 2);
                let after = s.m.get(&id).unwrap();
                assert_eq!(after.directory, before.directory, "{case}: not moved");
                (before.category_id, after.category_id.clone())
            };
        let nothing = |_: &mut Manager, _: &str| {};
        assert_eq!(
            category("follows", links(&[link]), &nothing, "Setup-2.1.exe"),
            (Some("compressed".to_owned()), Some("programs".to_owned()))
        );
        // A server name no category lists: none, not the link's.
        assert_eq!(
            category("unlisted", links(&[link]), &nothing, "setup.data"),
            (Some("compressed".to_owned()), None)
        );
        // A category the user chose stays.
        let chosen = AddRequest {
            category_id: Some("music".to_owned()),
            ..links(&[link])
        };
        assert_eq!(
            category("chosen", chosen, &nothing, "Setup-2.1.exe")
                .1
                .as_deref(),
            Some("music")
        );
        // So does one set after adding.
        let set = |m: &mut Manager, id: &str| {
            m.set_download_category(id, Some("documents")).unwrap();
        };
        assert_eq!(
            category("set", links(&[link]), &set, "Setup-2.1.exe")
                .1
                .as_deref(),
            Some("documents")
        );
    }

    #[test]
    fn each_link_gets_its_own_result_in_the_order_given() {
        let mut s = setup("each");
        let results =
            s.m.add_request(
                &links(&[
                    "https://example.com/a.zip",
                    "file:///etc/passwd",
                    "ftp://example.com/b.iso",
                ]),
                T0,
            )
            .unwrap();
        let sources: Vec<&str> = results.iter().map(|r| r.source.as_str()).collect();
        assert_eq!(
            sources,
            [
                "https://example.com/a.zip",
                "file:///etc/passwd",
                "ftp://example.com/b.iso"
            ]
        );
        let a = added(&results[0].outcome);
        assert_eq!(
            results[1].outcome,
            AddOutcome::Failed {
                code: ErrorCode::UnsupportedScheme
            }
        );
        let b = added(&results[2].outcome);
        assert_eq!(s.m.get(&a).unwrap().kind, DownloadKind::Http);
        assert_eq!(s.m.get(&b).unwrap().kind, DownloadKind::Ftp);
        let folder = s.dir.to_string_lossy().into_owned();
        assert_eq!(s.m.get(&a).unwrap().directory, folder);
        assert_eq!(s.m.get(&a).unwrap().file_name.as_deref(), Some("a.zip"));
        assert_eq!(s.db.downloads().unwrap().len(), 2);
    }

    #[test]
    fn sftp_links_are_added_with_their_key_login() {
        let mut s = setup("sftp");
        let key = SshKey {
            path: s.dir.join("id_ed25519"),
            passphrase: None,
        };
        let request = AddRequest {
            credentials: Some(Credentials {
                user_name: "me".to_owned(),
                password: Default::default(),
            }),
            ssh_key: Some(key.clone()),
            ..links(&["sftp://files.example/pub/a.tar"])
        };
        let results = s.m.add_request(&request, T0).unwrap();
        let id = added(&results[0].outcome);
        assert_eq!(s.m.get(&id).unwrap().kind, DownloadKind::Sftp);
        s.m.pump(T0);
        assert_eq!(s.direct.spec(TransferId(1)).ssh_key, Some(key));
    }

    #[test]
    fn a_taken_name_is_asked_about_and_then_renamed_never_replaced() {
        let mut s = setup("taken");
        fs::write(s.dir.join("a.zip"), b"mine").unwrap();
        let ask = links(&["https://example.com/a.zip"]);
        let results = s.m.add_request(&ask, T0).unwrap();
        let AddOutcome::Conflict { check, .. } = &results[0].outcome else {
            panic!("{:?}", results[0].outcome);
        };
        assert!(check.file_exists);
        assert_eq!(check.suggested_name.as_deref(), Some("a (1).zip"));
        assert!(s.db.downloads().unwrap().is_empty(), "nothing added");
        let rename = AddRequest {
            on_conflict: OnConflict::Rename,
            ..ask
        };
        let results = s.m.add_request(&rename, T0).unwrap();
        let id = added(&results[0].outcome);
        assert_eq!(
            s.m.get(&id).unwrap().file_name.as_deref(),
            Some("a (1).zip")
        );
        assert_eq!(fs::read(s.dir.join("a.zip")).unwrap(), b"mine");
    }

    /// Adds `link`, lets 1 KiB of 4 KiB arrive, and leaves the download `how`: failed with its
    /// part file kept (the engine's, written here by hand), or paused. Its id.
    fn stopped_at_a_quarter(s: &mut Setup, link: &str, how: DownloadStatus) -> String {
        let id = added(&s.m.add_request(&links(&[link]), T0).unwrap()[0].outcome);
        s.m.pump(T0);
        s.direct.progress(TransferId(1), 1024, Some(4096));
        s.m.pump(T0 + 1);
        match how {
            DownloadStatus::Failed => {
                fs::write(s.dir.join(format!("a.zip{PART_FILE_SUFFIX}")), [0; 1024]).unwrap();
                let expired = TransferError::new(FailureClass::Permanent, Some(404), "Gone");
                s.direct.fail(TransferId(1), expired);
            }
            DownloadStatus::Paused => s.m.pause(&id).unwrap(),
            other => panic!("{other:?}"),
        }
        s.m.pump(T0 + 2);
        assert_eq!(s.m.get(&id).unwrap().status, how);
        id
    }

    fn stopped(outcome: &AddOutcome) -> Option<&StoppedDownload> {
        let AddOutcome::Conflict { stopped, .. } = outcome else {
            panic!("{outcome:?}");
        };
        stopped.as_ref()
    }

    #[test]
    fn a_fresh_link_for_a_failed_or_paused_download_offers_to_continue_it() {
        for how in [DownloadStatus::Failed, DownloadStatus::Paused] {
            let mut s = setup(&format!("continue-{how:?}"));
            let id = stopped_at_a_quarter(&mut s, "https://example.com/a.zip?token=old", how);
            // Another server and another token: file hosts hand out links on other nodes (#540).
            let fresh = links(&["https://cdn.example.net/files/a.zip?token=new"]);
            let results = s.m.add_request(&fresh, T0 + 3).unwrap();
            assert_eq!(
                stopped(&results[0].outcome),
                Some(&StoppedDownload {
                    existing_id: id,
                    status: how,
                    completed_bytes: 1024,
                    total_bytes: Some(4096),
                }),
                "{how:?}"
            );
            assert_eq!(s.db.downloads().unwrap().len(), 1, "nothing added");
        }
    }

    #[test]
    fn running_and_finished_downloads_and_other_kinds_are_never_offered() {
        // Running: the name is taken by a download still at work.
        let mut s = setup("continue-running");
        added(
            &s.m.add_request(&links(&["https://example.com/a.zip"]), T0)
                .unwrap()[0]
                .outcome,
        );
        s.m.pump(T0);
        let fresh = links(&["https://example.com/a.zip?token=new"]);
        assert_eq!(
            stopped(&s.m.add_request(&fresh, T0 + 1).unwrap()[0].outcome),
            None
        );

        // Finished: the file itself is there.
        let mut s = setup("continue-done");
        let id = added(
            &s.m.add_request(&links(&["https://example.com/a.zip"]), T0)
                .unwrap()[0]
                .outcome,
        );
        s.m.pump(T0);
        fs::write(s.dir.join("a.zip"), b"done").unwrap();
        s.direct.complete(TransferId(1));
        s.m.pump(T0 + 1);
        assert_eq!(s.m.get(&id).unwrap().status, DownloadStatus::Completed);
        assert_eq!(
            stopped(&s.m.add_request(&fresh, T0 + 2).unwrap()[0].outcome),
            None
        );

        // Another kind: an FTP link can't continue an HTTPS download.
        let mut s = setup("continue-kind");
        stopped_at_a_quarter(&mut s, "https://example.com/a.zip", DownloadStatus::Paused);
        let ftp = links(&["ftp://files.example.com/a.zip"]);
        assert_eq!(
            stopped(&s.m.add_request(&ftp, T0 + 3).unwrap()[0].outcome),
            None
        );
    }

    #[test]
    fn a_link_added_before_is_a_duplicate_that_can_be_added_anyway() {
        let mut s = setup("dup-link");
        let first =
            s.m.add_request(&links(&["https://example.com/a.zip"]), T0)
                .unwrap();
        let first = added(&first[0].outcome);
        let again =
            s.m.add_request(&links(&["https://example.com/a.zip"]), T0)
                .unwrap();
        assert_eq!(
            again[0].outcome,
            AddOutcome::Duplicate {
                duplicate: Duplicate {
                    existing_id: first.clone(),
                    name: Some("a.zip".to_owned()),
                    status: DownloadStatus::Queued,
                    in_list: true,
                    can_add_anyway: true,
                }
            }
        );
        let anyway = AddRequest {
            allow_duplicate: true,
            on_conflict: OnConflict::Rename,
            ..links(&["https://example.com/a.zip"])
        };
        let results = s.m.add_request(&anyway, T0).unwrap();
        let second = added(&results[0].outcome);
        assert_ne!(first, second);
    }

    #[test]
    fn a_link_only_in_history_is_still_a_duplicate() {
        let mut s = setup("dup-history");
        let first =
            s.m.add_request(&links(&["https://example.com/a.zip"]), T0)
                .unwrap();
        let first = added(&first[0].outcome);
        s.m.pump(T0);
        s.direct.complete(TransferId(1));
        s.m.pump(T0);
        s.m.remove_many(std::slice::from_ref(&first), false)
            .unwrap();
        let again =
            s.m.add_request(&links(&["https://example.com/a.zip"]), T0)
                .unwrap();
        let AddOutcome::Duplicate { duplicate } = &again[0].outcome else {
            panic!("{:?}", again[0].outcome);
        };
        assert_eq!(duplicate.existing_id, first);
        assert!(!duplicate.in_list);
        assert!(duplicate.can_add_anyway);
    }

    #[test]
    fn a_torrent_still_in_the_list_is_never_added_twice() {
        // V1's rule: two copies of one torrent can't run.
        let mut s = setup("dup-magnet");
        let magnet = format!("magnet:?xt=urn:btih:{HASH}&dn=album");
        let first = s.m.add_request(&links(&[&magnet]), T0).unwrap();
        let first = added(&first[0].outcome);
        // The same torrent by another spelling, even when the user says "Add anyway".
        let upper = format!("magnet:?xt=urn:btih:{}", HASH.to_uppercase());
        let anyway = AddRequest {
            allow_duplicate: true,
            ..links(&[&upper])
        };
        let again = s.m.add_request(&anyway, T0).unwrap();
        let AddOutcome::Duplicate { duplicate } = &again[0].outcome else {
            panic!("{:?}", again[0].outcome);
        };
        assert_eq!(duplicate.existing_id, first);
        assert!(duplicate.in_list);
        assert!(!duplicate.can_add_anyway);
        assert_eq!(s.torrents.log().len(), 1, "one torrent given to the helper");
    }

    #[test]
    fn a_torrent_only_in_history_can_be_added_anyway() {
        let mut s = setup("dup-torrent-history");
        let magnet = format!("magnet:?xt=urn:btih:{HASH}&dn=album");
        let first = s.m.add_request(&links(&[&magnet]), T0).unwrap();
        let first = added(&first[0].outcome);
        s.m.remove_many(std::slice::from_ref(&first), false)
            .unwrap();
        let again = s.m.add_request(&links(&[&magnet]), T0).unwrap();
        let AddOutcome::Duplicate { duplicate } = &again[0].outcome else {
            panic!("{:?}", again[0].outcome);
        };
        assert!(!duplicate.in_list);
        assert!(duplicate.can_add_anyway);
        let anyway = AddRequest {
            allow_duplicate: true,
            ..links(&[&magnet])
        };
        let results = s.m.add_request(&anyway, T0).unwrap();
        assert_ne!(added(&results[0].outcome), first);
    }

    #[test]
    fn a_torrent_file_is_found_by_its_info_hash_and_categorised_by_its_largest_file() {
        let mut s = setup("torrent-file");
        let source = s.dir.join("from");
        fs::create_dir_all(&source).unwrap();
        let (path, hash) = album_file(&source);
        let request = AddRequest {
            torrent_files: vec![path.to_string_lossy().into_owned()],
            ..AddRequest::default()
        };
        let results = s.m.add_request(&request, T0).unwrap();
        assert_eq!(results[0].source, path.to_string_lossy());
        let id = added(&results[0].outcome);
        let record = s.m.get(&id).unwrap();
        assert_eq!(record.kind, DownloadKind::Torrent);
        assert_eq!(record.category_id.as_deref(), Some("video"));
        // The same torrent as a magnet link is a duplicate.
        let magnet = format!("magnet:?xt=urn:btih:{hash}");
        let again = s.m.add_request(&links(&[&magnet]), T0).unwrap();
        assert!(
            matches!(&again[0].outcome, AddOutcome::Duplicate { duplicate } if duplicate.existing_id == id),
            "{:?}",
            again[0].outcome
        );
    }

    /// A link without a `.torrent` ending, added as a plain download into `s.dir`, which the
    /// server names `name`; the album torrent's bytes are what it downloads. Its id.
    fn served_torrent(s: &mut Setup, name: &str) -> String {
        let link = "https://archlinux.example/releng/releases/2026.12.01/torrent/";
        let id = added(&s.m.add_request(&links(&[link]), T0).unwrap()[0].outcome);
        let source = s.dir.join("from");
        fs::create_dir_all(&source).unwrap();
        let (album, _) = album_file(&source);
        fs::copy(album, s.dir.join(name)).unwrap();
        s.direct.named(TransferId(1), name);
        id
    }

    /// #594: a link the server sends as a torrent is added as one once it is downloaded, in its
    /// folder; the `.torrent` file stays, a completed download.
    #[test]
    fn a_link_served_as_a_torrent_is_added_as_a_torrent() {
        let mut s = setup("served-torrent");
        let id = served_torrent(&mut s, "archlinux-2026.12.01-x86_64.iso.torrent");
        s.direct.typed(TransferId(1), "application/x-bittorrent");
        s.direct.complete(TransferId(1));
        s.m.pump(T0 + 1);
        assert_eq!(s.m.get(&id).unwrap().status, DownloadStatus::Completed);
        assert!(s
            .dir
            .join("archlinux-2026.12.01-x86_64.iso.torrent")
            .is_file());
        let torrent =
            s.m.snapshot()
                .downloads
                .into_iter()
                .find(|d| d.kind == DownloadKind::Torrent)
                .expect("a torrent was added");
        assert_eq!(PathBuf::from(&torrent.directory), s.dir);
        assert_eq!(s.torrents.spec(TorrentId(1)).directory, s.dir);
    }

    /// A link from the browser, which the browser called `browser_type`, that the server names
    /// `name`, sends as `server_type` and that completes with `body` in `s.dir`. Its id.
    fn served_from_browser(
        s: &mut Setup,
        browser_type: Option<&str>,
        name: &str,
        server_type: &str,
        body: &[u8],
    ) -> String {
        let link = "https://drive.usercontent.google.com/download?id=abc&export=download";
        let request = AddRequest {
            from_browser: true,
            browser_type: browser_type.map(str::to_owned),
            ..links(&[link])
        };
        let id = added(&s.m.add_request(&request, T0).unwrap()[0].outcome);
        s.m.pump(T0);
        fs::write(s.dir.join(name), body).unwrap();
        s.direct.named(TransferId(1), name);
        s.direct.typed(TransferId(1), server_type);
        let len = body.len() as u64;
        s.direct.progress(TransferId(1), len, Some(len));
        s.direct.complete(TransferId(1));
        s.m.pump(T0 + 1);
        id
    }

    const SIGN_IN: &[u8] = b"<!doctype html><title>Google Drive: Sign-in</title>";

    /// #657: the browser said a file; without the browser's sign-in, the server sent its sign-in
    /// page, which was saved as `identifier` and shown as Completed.
    #[test]
    fn a_web_page_instead_of_the_file_the_browser_saw_fails_and_is_deleted() {
        let mut s = setup("sign-in-page");
        let id = served_from_browser(
            &mut s,
            Some("application/octet-stream"),
            "identifier",
            "text/html",
            SIGN_IN,
        );
        let record = s.m.get(&id).unwrap();
        assert_eq!(record.status, DownloadStatus::Failed);
        assert_eq!(record.completed_at_ms, None);
        let error = record.error.clone().expect("why it failed");
        assert!(error.sign_in_page, "{error:?}");
        assert!(!error.retryable);
        assert!(error.message.contains("signed in"), "{}", error.message);
        assert!(error.message.contains("browser"), "{}", error.message);
        assert!(!s.dir.join("identifier").exists(), "the page is deleted");
    }

    /// #657: the failed download's link opens in the browser, which has the sign-in; only for
    /// this failure.
    #[test]
    fn only_a_download_that_got_a_web_page_gives_its_link_to_open_in_the_browser() {
        let mut s = setup("link-to-open");
        let id = served_from_browser(
            &mut s,
            Some("application/octet-stream"),
            "identifier",
            "text/html",
            SIGN_IN,
        );
        assert_eq!(
            s.m.link_to_open(&id).as_deref(),
            Ok("https://drive.usercontent.google.com/download?id=abc&export=download")
        );
        assert_eq!(s.m.link_to_open("d-9999"), Err(ErrorCode::NotFound));
        let mut s = setup("no-link-to-open");
        let done = served_from_browser(
            &mut s,
            Some("application/zip"),
            "photos.zip",
            "application/zip",
            b"PK",
        );
        assert_eq!(s.m.link_to_open(&done), Err(ErrorCode::InvalidState));
    }

    #[test]
    fn a_web_page_is_kept_when_a_web_page_was_expected() {
        for (browser_type, name) in [
            // The browser was downloading a web page too.
            (Some("text/html"), "identifier"),
            // A typed or pasted link: the browser said nothing.
            (None, "identifier"),
            // The file is named as a web page.
            (Some("application/octet-stream"), "saved page.html"),
        ] {
            let mut s = setup("expected-page");
            let id = served_from_browser(&mut s, browser_type, name, "text/html", SIGN_IN);
            let record = s.m.get(&id).unwrap();
            assert_eq!(
                record.status,
                DownloadStatus::Completed,
                "{browser_type:?} {name}"
            );
            assert!(s.dir.join(name).is_file());
        }
    }

    #[test]
    fn the_file_the_browser_saw_completes() {
        let mut s = setup("browser-file");
        let id = served_from_browser(
            &mut s,
            Some("application/zip"),
            "photos.zip",
            "application/zip",
            b"PK\x03\x04",
        );
        assert_eq!(s.m.get(&id).unwrap().status, DownloadStatus::Completed);
    }

    #[test]
    fn a_browser_type_that_isnt_a_media_type_is_refused() {
        let mut s = setup("bad-browser-type");
        for bad in ["a".repeat(300), "text/html\n".to_owned()] {
            let request = AddRequest {
                from_browser: true,
                browser_type: Some(bad),
                ..links(&["https://example.com/a.zip"])
            };
            assert_eq!(s.m.add_request(&request, T0), Err(ErrorCode::InvalidInput));
        }
    }

    #[test]
    fn a_link_is_known_as_a_torrent_by_its_name_too() {
        let mut s = setup("named-torrent");
        served_torrent(&mut s, "arch.torrent");
        s.direct.complete(TransferId(1));
        s.m.pump(T0 + 1);
        assert!(s.torrents.log().contains(&"add".to_owned()));
    }

    #[test]
    fn a_downloaded_file_that_is_no_torrent_fails_with_the_reason() {
        let mut s = setup("not-torrent");
        let id = served_torrent(&mut s, "arch.torrent");
        fs::write(s.dir.join("arch.torrent"), "<html>not found</html>").unwrap();
        s.direct.typed(TransferId(1), "application/x-bittorrent");
        s.direct.complete(TransferId(1));
        s.m.pump(T0 + 1);
        let r = s.m.get(&id).unwrap();
        assert_eq!(r.status, DownloadStatus::Failed);
        let error = r.error.as_ref().unwrap();
        assert!(error.message.contains("torrent"), "{}", error.message);
        assert_eq!(r.completed_at_ms, None);
        // The file the user downloaded is kept.
        assert!(s.dir.join("arch.torrent").is_file());
        assert!(s.torrents.log().iter().all(|l| l != "add"));
    }

    #[test]
    fn with_bittorrent_off_a_downloaded_torrent_is_just_a_file() {
        let mut s = setup("torrent-off");
        let mut off = crate::settings::Settings::default();
        off.advanced.enable_bittorrent = false;
        // The test's folder stays the default one.
        off.downloads = FolderSettings {
            default_directory: s.dir.to_string_lossy().into_owned(),
            category_subfolders: false,
            ..FolderSettings::default()
        };
        s.m.set_settings(&off, T0).unwrap();
        let id = served_torrent(&mut s, "arch.torrent");
        s.direct.typed(TransferId(1), "application/x-bittorrent");
        s.direct.complete(TransferId(1));
        s.m.pump(T0 + 1);
        assert_eq!(s.m.get(&id).unwrap().status, DownloadStatus::Completed);
        assert!(s.torrents.log().iter().all(|l| l != "add"));
    }

    /// The album torrent added to `s.dir`, its name known, with category subfolders turned on
    /// afterwards, so another category's folder is a subfolder.
    fn album_known(s: &mut Setup) -> String {
        let source = s.dir.join("from");
        fs::create_dir_all(&source).unwrap();
        let (path, hash) = album_file(&source);
        let request = AddRequest {
            torrent_files: vec![path.to_string_lossy().into_owned()],
            ..AddRequest::default()
        };
        let id = added(&s.m.add_request(&request, T0).unwrap()[0].outcome);
        s.torrents.hash_known(TorrentId(1), "album", &hash, 32_000);
        s.m.pump(T0 + 1);
        s.db.save_section(
            &FolderSettings {
                default_directory: s.dir.to_string_lossy().into_owned(),
                ..FolderSettings::default()
            },
            T0,
        )
        .unwrap();
        id
    }

    /// #366: a torrent's category change has the torrent engine move its files; its folder
    /// follows once they are there.
    #[test]
    fn a_torrent_moves_through_its_engine_and_its_folder_follows() {
        let mut s = setup("torrent-move");
        let id = album_known(&mut s);
        let documents = s.dir.join("Documents");
        assert_eq!(
            s.m.set_download_category(&id, Some("documents")),
            Ok(CategoryMove::Moving)
        );
        assert!(s
            .torrents
            .log()
            .contains(&format!("move_storage 1 {}", documents.display())));
        assert_eq!(Path::new(&s.m.get(&id).unwrap().directory), s.dir);
        s.torrents.moved(TorrentId(1), &documents);
        s.m.pump(T0 + 2);
        assert_eq!(Path::new(&s.m.get(&id).unwrap().directory), documents);
        let stored = s.db.downloads().unwrap();
        let stored = stored.iter().find(|d| d.id == id).unwrap();
        assert_eq!(Path::new(&stored.directory), documents);
        assert_eq!(stored.category_id.as_deref(), Some("documents"));
    }

    #[test]
    fn a_torrent_whose_name_is_taken_there_stays_and_says_so() {
        let mut s = setup("torrent-move-taken");
        let id = album_known(&mut s);
        let documents = s.dir.join("Documents");
        fs::create_dir_all(documents.join("album")).unwrap();
        assert_eq!(
            s.m.set_download_category(&id, Some("documents")),
            Ok(CategoryMove::Stayed {
                path: s.dir.join("album").to_string_lossy().into_owned(),
                code: ErrorCode::FileExists,
            })
        );
        assert!(!s
            .torrents
            .log()
            .iter()
            .any(|c| c.starts_with("move_storage")));
        assert_eq!(
            s.m.get(&id).unwrap().category_id.as_deref(),
            Some("documents")
        );
    }

    /// The helper's word is untrusted: a `Moved` the app never asked for, or to another folder,
    /// changes nothing.
    #[test]
    fn a_torrent_takes_only_the_folder_it_was_moved_to() {
        let mut s = setup("torrent-move-unasked");
        let id = album_known(&mut s);
        let elsewhere = s.dir.join("elsewhere");
        s.torrents.moved(TorrentId(1), &elsewhere);
        s.m.pump(T0 + 2);
        assert_eq!(
            Path::new(&s.m.get(&id).unwrap().directory),
            s.dir,
            "never asked"
        );
        s.m.set_download_category(&id, Some("documents")).unwrap();
        s.torrents.moved(TorrentId(1), &elsewhere);
        s.m.pump(T0 + 3);
        assert_eq!(
            Path::new(&s.m.get(&id).unwrap().directory),
            s.dir,
            "another folder"
        );
        s.torrents.moved(TorrentId(1), &s.dir.join("Documents"));
        s.m.pump(T0 + 4);
        assert_eq!(
            Path::new(&s.m.get(&id).unwrap().directory),
            s.dir.join("Documents")
        );
    }

    #[test]
    fn a_torrent_whose_move_fails_keeps_its_folder() {
        let mut s = setup("torrent-move-fails");
        let id = album_known(&mut s);
        s.m.set_download_category(&id, Some("documents")).unwrap();
        s.torrents.move_failed(TorrentId(1), "the disk is full");
        s.m.pump(T0 + 2);
        assert_eq!(Path::new(&s.m.get(&id).unwrap().directory), s.dir);
        assert_eq!(
            s.m.get(&id).unwrap().category_id.as_deref(),
            Some("documents")
        );
    }

    /// V1's `inspect_torrent_file` (#63): the files and identity before adding, and what it repeats.
    #[test]
    fn a_torrent_file_is_previewed_with_its_files_and_the_download_it_repeats() {
        let mut s = setup("torrent-preview");
        let source = s.dir.join("from");
        fs::create_dir_all(&source).unwrap();
        let (path, hash) = album_file(&source);
        let preview = s.m.preview_torrent(&path).unwrap();
        assert_eq!(preview.contents.name, "album");
        assert_eq!(
            preview.contents.info_hash_v1.as_deref(),
            Some(hash.as_str())
        );
        let files: Vec<_> = preview
            .contents
            .files
            .iter()
            .map(|f| (f.index, f.path.as_str(), f.length))
            .collect();
        assert_eq!(
            files,
            [
                (1, "album/clip.mp4", 20_000),
                (2, "album/notes.txt", 12_000)
            ]
        );
        assert_eq!(preview.duplicate, None);
        assert!(s.torrents.log().is_empty(), "nothing added");

        let request = AddRequest {
            torrent_files: vec![path.to_string_lossy().into_owned()],
            ..AddRequest::default()
        };
        let id = added(&s.m.add_request(&request, T0).unwrap()[0].outcome);
        let duplicate = s.m.preview_torrent(&path).unwrap().duplicate.unwrap();
        assert_eq!(duplicate.existing_id, id);
        assert!(duplicate.in_list);
        assert!(!duplicate.can_add_anyway, "a torrent still in the list");
        assert_eq!(
            s.m.preview_torrent(Path::new("relative.torrent")),
            Err(ErrorCode::InvalidPath)
        );
    }

    /// V1's "adds only the chosen files" and its seeding fields (#63).
    #[test]
    fn a_torrent_file_is_added_with_the_files_chosen_its_seeding_and_its_upload_limit() {
        let mut s = setup("torrent-choice");
        let source = s.dir.join("from");
        fs::create_dir_all(&source).unwrap();
        let (path, _) = album_file(&source);
        let path = path.to_string_lossy().into_owned();
        let request = AddRequest {
            torrent_files: vec![path.clone()],
            file_choices: vec![FileChoice {
                torrent_file: path,
                files: vec![2],
            }],
            seeding: Some(SeedPolicy::Ratio { ratio: 2.0 }),
            upload_limit_kib: 64,
            ..AddRequest::default()
        };
        let id = added(&s.m.add_request(&request, T0).unwrap()[0].outcome);
        let spec = s.torrents.spec(TorrentId(1));
        assert_eq!(spec.files, Some(vec![2]));
        assert_eq!(spec.seeding, SeedPolicy::Ratio { ratio: 2.0 });
        assert_eq!(spec.upload_limit, 64 * 1024);
        let details = s.m.torrent_details(&id).unwrap();
        assert_eq!(details.chosen, Some(vec![2]));
        assert_eq!(details.upload_limit_bps, 64 * 1024);
    }

    #[test]
    fn a_file_choice_must_name_one_of_the_requests_torrent_files_and_some_files() {
        let mut s = setup("torrent-choice-bad");
        let source = s.dir.join("from");
        fs::create_dir_all(&source).unwrap();
        let (path, _) = album_file(&source);
        let path = path.to_string_lossy().into_owned();
        for choice in [
            FileChoice {
                torrent_file: "/elsewhere/other.torrent".to_owned(),
                files: vec![1],
            },
            FileChoice {
                torrent_file: path.clone(),
                files: Vec::new(),
            },
        ] {
            let request = AddRequest {
                torrent_files: vec![path.clone()],
                file_choices: vec![choice],
                ..AddRequest::default()
            };
            assert_eq!(s.m.add_request(&request, T0), Err(ErrorCode::InvalidInput));
        }
        let request = AddRequest {
            torrent_files: vec![path],
            seeding: Some(SeedPolicy::Ratio { ratio: 1000.0 }),
            ..AddRequest::default()
        };
        assert_eq!(s.m.add_request(&request, T0), Err(ErrorCode::InvalidInput));
        assert!(s.torrents.log().is_empty());
    }

    #[test]
    fn a_torrent_whose_name_is_taken_is_asked_about_and_never_renamed() {
        let mut s = setup("torrent-taken");
        let source = s.dir.join("from");
        fs::create_dir_all(&source).unwrap();
        let (path, _) = album_file(&source);
        let target = s.dir.join("target");
        fs::create_dir_all(target.join("album")).unwrap();
        let request = AddRequest {
            torrent_files: vec![path.to_string_lossy().into_owned()],
            directory: Some(target.to_string_lossy().into_owned()),
            on_conflict: OnConflict::Rename,
            ..AddRequest::default()
        };
        let results = s.m.add_request(&request, T0).unwrap();
        let AddOutcome::Conflict { check, .. } = &results[0].outcome else {
            panic!("{:?}", results[0].outcome);
        };
        assert_eq!(check.file_name.as_deref(), Some("album"));
        assert!(check.file_exists);
        assert_eq!(
            check.suggested_name, None,
            "a torrent's files can't be renamed"
        );
        assert!(s.torrents.log().is_empty());
    }

    #[test]
    fn a_torrent_file_must_be_a_readable_torrent_file() {
        let mut s = setup("torrent-bad");
        fs::write(s.dir.join("junk.torrent"), b"not bencode").unwrap();
        let request = AddRequest {
            torrent_files: vec![
                "relative.torrent".to_owned(),
                s.dir.join("missing.torrent").to_string_lossy().into_owned(),
                s.dir.join("junk.torrent").to_string_lossy().into_owned(),
            ],
            ..AddRequest::default()
        };
        let results = s.m.add_request(&request, T0).unwrap();
        let outcomes: Vec<&AddOutcome> = results.iter().map(|r| &r.outcome).collect();
        assert_eq!(
            outcomes,
            [
                &AddOutcome::Failed {
                    code: ErrorCode::InvalidPath
                },
                &AddOutcome::Failed {
                    code: ErrorCode::NotFound
                },
                &AddOutcome::Failed {
                    code: ErrorCode::InvalidInput
                },
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_torrent_file_behind_a_link_is_refused() {
        let mut s = setup("torrent-link");
        let source = s.dir.join("from");
        fs::create_dir_all(&source).unwrap();
        let (path, _) = album_file(&source);
        let link = s.dir.join("link.torrent");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let request = AddRequest {
            torrent_files: vec![link.to_string_lossy().into_owned()],
            ..AddRequest::default()
        };
        let results = s.m.add_request(&request, T0).unwrap();
        assert_eq!(
            results[0].outcome,
            AddOutcome::Failed {
                code: ErrorCode::InvalidPath
            }
        );
    }

    #[test]
    fn a_missing_chosen_folder_is_created_only_when_the_user_agrees() {
        let mut s = setup("create");
        let chosen = s.dir.join("new").join("deeper");
        let request = AddRequest {
            directory: Some(chosen.to_string_lossy().into_owned()),
            ..links(&["https://example.com/a.zip"])
        };
        let results = s.m.add_request(&request, T0).unwrap();
        assert_eq!(
            results[0].outcome,
            AddOutcome::Failed {
                code: ErrorCode::DestinationMissing
            }
        );
        assert!(!chosen.exists());
        let create = AddRequest {
            create_directory: true,
            ..request
        };
        let results = s.m.add_request(&create, T0).unwrap();
        let id = added(&results[0].outcome);
        assert!(chosen.is_dir());
        assert_eq!(s.m.get(&id).unwrap().directory, chosen.to_string_lossy());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_is_never_created_through_a_link() {
        let mut s = setup("create-link");
        let outside = s.dir.join("outside");
        std::os::unix::fs::symlink(&outside, s.dir.join("dangling")).unwrap();
        let request = AddRequest {
            directory: Some(
                s.dir
                    .join("dangling")
                    .join("x")
                    .to_string_lossy()
                    .into_owned(),
            ),
            create_directory: true,
            ..links(&["https://example.com/a.zip"])
        };
        assert_eq!(s.m.add_request(&request, T0), Err(ErrorCode::InvalidPath));
        assert!(!outside.exists());
    }

    #[test]
    fn a_request_is_refused_whole_when_it_breaks_the_rules() {
        let mut s = setup("refused");
        assert_eq!(
            s.m.add_request(&AddRequest::default(), T0),
            Err(ErrorCode::InvalidInput),
            "nothing to add"
        );
        let named_two = AddRequest {
            file_name: Some("x.zip".to_owned()),
            ..links(&["https://example.com/a.zip", "https://example.com/b.zip"])
        };
        assert_eq!(
            s.m.add_request(&named_two, T0),
            Err(ErrorCode::InvalidInput),
            "a name is for one link"
        );
        let many: Vec<String> = (0..=MAX_ADD)
            .map(|i| format!("https://example.com/{i}.zip"))
            .collect();
        let too_many = AddRequest {
            links: many,
            ..AddRequest::default()
        };
        assert_eq!(s.m.add_request(&too_many, T0), Err(ErrorCode::InvalidInput));
        let bad_header = AddRequest {
            headers: vec![Header {
                name: "Bad\nName".to_owned(),
                value: "x".into(),
            }],
            ..links(&["https://example.com/a.zip"])
        };
        assert_eq!(
            s.m.add_request(&bad_header, T0),
            Err(ErrorCode::InvalidInput)
        );
        let bad_checksum = AddRequest {
            checksum: Some(Checksum {
                algorithm: HashAlgorithm::Sha256,
                hex: "xyz".to_owned(),
            }),
            ..links(&["https://example.com/a.zip"])
        };
        assert_eq!(
            s.m.add_request(&bad_checksum, T0),
            Err(ErrorCode::InvalidInput)
        );
        let login_in_link = links(&["https://me:secret@example.com/a.zip"]);
        let results = s.m.add_request(&login_in_link, T0).unwrap();
        assert_eq!(
            results[0].outcome,
            AddOutcome::Failed {
                code: ErrorCode::InvalidUrl
            }
        );
        assert!(s.db.downloads().unwrap().is_empty());
    }

    #[test]
    fn the_dialogs_options_reach_the_engine() {
        let mut s = setup("options");
        let digest = "ab".repeat(32);
        let request = AddRequest {
            file_name: Some("Annual report".to_owned()),
            connections: Some(2),
            speed_limit_kib: 64,
            headers: vec![Header {
                name: "Cookie".to_owned(),
                value: "s=1".into(),
            }],
            referrer: Some("https://example.com/page".to_owned()),
            credentials: Some(Credentials {
                user_name: "me".to_owned(),
                password: "pw".into(),
            }),
            checksum: Some(Checksum {
                algorithm: HashAlgorithm::Sha256,
                hex: digest.to_uppercase(),
            }),
            require_encryption: true,
            ..links(&["ftp://example.com/docs/report.pdf"])
        };
        let results = s.m.add_request(&request, T0).unwrap();
        let id = added(&results[0].outcome);
        assert_eq!(
            s.m.get(&id).unwrap().file_name.as_deref(),
            Some("Annual report.pdf")
        );
        s.m.pump(T0);
        let spec = s.direct.spec(TransferId(1));
        assert_eq!(spec.max_connections, 2);
        assert_eq!(spec.limits.max_download_bps, Some(64 * 1024));
        assert_eq!(spec.headers.len(), 1);
        assert_eq!(spec.referrer.as_deref(), Some("https://example.com/page"));
        assert_eq!(spec.credentials.unwrap().user_name, "me");
        assert_eq!(spec.checksum.unwrap().hex, digest, "in lowercase");
        assert!(spec.require_encryption);
    }

    #[test]
    fn add_paused_and_choose_files_are_kept() {
        let mut s = setup("paused");
        let magnet = format!("magnet:?xt=urn:btih:{HASH}");
        let request = AddRequest {
            start_paused: true,
            choose_files: true,
            ..links(&["https://example.com/a.zip", &magnet])
        };
        let results = s.m.add_request(&request, T0).unwrap();
        for r in &results {
            let id = added(&r.outcome);
            assert_eq!(s.m.get(&id).unwrap().status, DownloadStatus::Paused);
        }
        assert!(s.direct.log().is_empty());
        let magnet_id = added(&results[1].outcome);
        s.m.resume(&magnet_id).unwrap();
        s.m.pump(T0);
        assert!(s.torrents.spec(TorrentId(1)).choose_files);
    }

    #[test]
    fn a_protocol_the_engine_lacks_is_refused_with_why_before_any_folder_is_made() {
        let s = setup("lacks");
        let mut caps = Capabilities::sample();
        caps.protocols.retain(|p| p.kind != DownloadKind::Sftp);
        // Category subfolders on: placing the link would create one.
        s.db.save_section(
            &FolderSettings {
                default_directory: s.dir.to_string_lossy().into_owned(),
                ..FolderSettings::default()
            },
            T0,
        )
        .unwrap();
        let mut m = Manager::open(
            Box::new(FakeTransfer::with_capabilities(caps)),
            Arc::clone(&s.db),
        )
        .unwrap();
        let results = m
            .add_request(&links(&["sftp://files.example/a.zip"]), T0)
            .unwrap();
        assert_eq!(
            results[0].outcome,
            AddOutcome::Failed {
                code: ErrorCode::Unsupported
            }
        );
        assert_eq!(
            fs::read_dir(&s.dir).unwrap().count(),
            0,
            "no category subfolder was made for it"
        );
    }

    #[test]
    fn duplicates_in_one_request_are_caught_too() {
        let mut s = setup("same-request");
        let results =
            s.m.add_request(
                &links(&["https://example.com/a.zip", "https://example.com/a.zip"]),
                T0,
            )
            .unwrap();
        added(&results[0].outcome);
        assert!(matches!(results[1].outcome, AddOutcome::Duplicate { .. }));
    }
}

mod torrent_links {
    //! `.torrent` links (PO decision on #60): fetched into the app's folder, kept without their
    //! trackers, then added from there.
    use super::*;
    use crate::destination::FolderSettings;
    use crate::manager::adding::{AddOutcome, AddRequest};
    use crate::naming::PART_FILE_SUFFIX;
    use crate::torrent::bencode::Value;
    use crate::torrent::tests::{file, multi, torrent};
    use crate::torrent::MAX_TORRENT_BYTES;
    use crate::torrent_engine::fake::{FakeTorrentControl, FakeTorrentEngine};
    use crate::torrent_engine::TorrentId;
    use std::fs;
    use std::sync::mpsc::{channel, Receiver};

    const LINK: &str = "https://tracker.example/files/album.torrent";

    struct Setup {
        m: Manager,
        direct: FakeControl,
        torrents: FakeTorrentControl,
        db: Arc<Database>,
        /// The app's folder for fetched `.torrent` files.
        links: PathBuf,
        dir: PathBuf,
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn folder(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("v2-links-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("downloads")).unwrap();
        dir
    }

    fn open(dir: &std::path::Path, db: &Arc<Database>) -> Setup {
        let fake = FakeTransfer::new();
        let direct = fake.control();
        let lt = FakeTorrentEngine::new();
        let torrents = lt.control();
        let links = dir.join("torrent-links");
        let m = Manager::open(Box::new(fake), Arc::clone(db))
            .unwrap()
            .with_torrents(Box::new(lt))
            .with_torrent_links(links.clone())
            .unwrap();
        Setup {
            m,
            direct,
            torrents,
            db: Arc::clone(db),
            links,
            dir: dir.to_path_buf(),
        }
    }

    fn setup(test: &str) -> Setup {
        let dir = folder(test);
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.save_section(
            &FolderSettings {
                default_directory: dir.join("downloads").to_string_lossy().into_owned(),
                category_subfolders: false,
                ..FolderSettings::default()
            },
            T0,
        )
        .unwrap();
        open(&dir, &db)
    }

    fn album_bytes() -> Vec<u8> {
        let info = multi(
            "album",
            vec![file(&["clip.mp4"], 20_000), file(&["notes.txt"], 12_000)],
            16_384,
            2,
        );
        torrent(
            info,
            vec![(
                "announce",
                Value::str("https://tracker.example/announce?passkey=secret-key"),
            )],
        )
    }

    fn fetch(s: &mut Setup, link: &str) -> Receiver<Result<PathBuf, AddOutcome>> {
        let (reply, answer) = channel();
        s.m.fetch_torrent_link(link, &AddRequest::default(), reply)
            .unwrap();
        answer
    }

    /// The engine writes the fetched file and reports it complete.
    fn fetched(s: &mut Setup, bytes: &[u8]) {
        let spec = s.direct.spec(TransferId(1));
        fs::write(spec.directory.join(spec.file_name.unwrap()), bytes).unwrap();
        s.direct
            .progress(TransferId(1), 0, Some(bytes.len() as u64));
        s.direct.complete(TransferId(1));
        s.m.pump(T0);
    }

    #[test]
    fn a_torrent_link_is_fetched_into_the_apps_folder_and_kept_without_its_trackers() {
        let mut s = setup("fetched");
        let answer = fetch(&mut s, LINK);
        let spec = s.direct.spec(TransferId(1));
        assert_eq!(spec.urls, [LINK]);
        assert_eq!(spec.directory, s.links);
        assert_eq!(spec.max_connections, 1);
        assert!(
            s.m.snapshot().downloads.is_empty(),
            "not a download in the list"
        );
        fetched(&mut s, &album_bytes());
        let kept = answer.try_recv().unwrap().unwrap();
        assert!(kept.starts_with(&s.links), "{kept:?}");
        let text = String::from_utf8_lossy(&fs::read(&kept).unwrap()).into_owned();
        assert!(!text.contains("secret-key"), "no tracker is kept: {text}");
        let names: Vec<_> = fs::read_dir(&s.links)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "only the kept file: {names:?}");
        assert!(s.direct.log().contains(&"remove 1".to_owned()));
        // Added from there, with its trackers in memory.
        let request = AddRequest {
            torrent_files: vec![kept.to_string_lossy().into_owned()],
            ..AddRequest::default()
        };
        let results = s.m.add_request(&request, T0).unwrap();
        assert!(matches!(results[0].outcome, AddOutcome::Added { .. }));
        s.m.pump(T0);
        assert_eq!(
            s.torrents.spec(TorrentId(1)).trackers,
            ["https://tracker.example/announce?passkey=secret-key"]
        );
    }

    #[test]
    fn a_fetch_larger_than_a_torrent_can_be_is_cancelled() {
        let mut s = setup("large");
        let answer = fetch(&mut s, LINK);
        s.direct
            .progress(TransferId(1), 0, Some(MAX_TORRENT_BYTES as u64 + 1));
        s.m.pump(T0);
        assert_eq!(
            answer.try_recv().unwrap(),
            Err(AddOutcome::Failed {
                code: ErrorCode::InvalidInput
            })
        );
        assert!(s.direct.log().contains(&"cancel 1".to_owned()));
    }

    #[test]
    fn a_failed_fetch_says_why() {
        let mut s = setup("failed");
        let answer = fetch(&mut s, LINK);
        let error = TransferError::new(FailureClass::Permanent, Some(404), "Not found");
        s.direct.fail(TransferId(1), error.clone());
        s.m.pump(T0);
        assert_eq!(
            answer.try_recv().unwrap(),
            Err(AddOutcome::NotFetched { error })
        );
    }

    #[test]
    fn what_was_fetched_must_be_a_torrent() {
        let mut s = setup("junk");
        let answer = fetch(&mut s, LINK);
        fetched(&mut s, b"<html>sign in</html>");
        assert_eq!(
            answer.try_recv().unwrap(),
            Err(AddOutcome::Failed {
                code: ErrorCode::InvalidInput
            })
        );
        assert_eq!(fs::read_dir(&s.links).unwrap().count(), 0, "nothing kept");
    }

    #[test]
    fn a_fetch_given_up_on_is_cancelled() {
        let mut s = setup("given-up");
        let (reply, answer) = channel();
        let fetch =
            s.m.fetch_torrent_link(LINK, &AddRequest::default(), reply)
                .unwrap();
        s.m.cancel_torrent_link(fetch);
        s.m.pump(T0);
        assert!(s.direct.log().contains(&"cancel 1".to_owned()));
        assert!(answer.try_recv().is_err(), "no answer is waited for");
    }

    #[test]
    fn only_http_and_ftp_links_without_a_login_are_fetched() {
        let mut s = setup("refused");
        for (link, code) in [
            ("sftp://host/a.torrent", ErrorCode::UnsupportedScheme),
            ("file:///a.torrent", ErrorCode::UnsupportedScheme),
            ("https://me:pw@host/a.torrent", ErrorCode::InvalidUrl),
        ] {
            let (reply, _answer) = channel();
            assert_eq!(
                s.m.fetch_torrent_link(link, &AddRequest::default(), reply),
                Err(code),
                "{link}"
            );
        }
        assert!(s.direct.log().is_empty());
    }

    #[test]
    fn leftovers_are_cleared_when_the_app_starts_and_kept_torrents_stay() {
        let mut s = setup("leftovers");
        let answer = fetch(&mut s, LINK);
        fetched(&mut s, &album_bytes());
        let kept = answer.try_recv().unwrap().unwrap();
        let request = AddRequest {
            torrent_files: vec![kept.to_string_lossy().into_owned()],
            ..AddRequest::default()
        };
        s.m.add_request(&request, T0).unwrap();
        // A fetch the app quit during, and a fetched torrent that was never added.
        fs::write(
            s.links.join(format!("fetch-9.torrent{PART_FILE_SUFFIX}")),
            b"x",
        )
        .unwrap();
        fs::write(s.links.join("ffff.torrent"), b"x").unwrap();
        fs::create_dir(s.links.join("a folder")).unwrap();
        let (dir, db) = (s.dir.clone(), Arc::clone(&s.db));
        std::mem::forget(s);
        let s = open(&dir, &db);
        let mut names: Vec<String> = fs::read_dir(&s.links)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let kept = kept.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(names, ["a folder".to_owned(), kept]);
    }

    // #324: mirrors. An official list is fetched as a `.torrent` link is, into the app's folder.
    const ISO: &str = "https://dl.fedoraproject.org/pub/f/x.iso";

    #[test]
    fn an_official_mirror_list_is_fetched_into_the_apps_folder_read_and_deleted() {
        let mut s = setup("mirror-list");
        let (reply, answer) = channel();
        s.m.fetch_mirror_list(ISO, reply).unwrap();
        let spec = s.direct.spec(TransferId(1));
        assert_eq!(
            spec.urls,
            ["https://mirrors.fedoraproject.org/mirrorlist?path=pub/f/x.iso"]
        );
        assert_eq!(spec.directory, s.links);
        assert_eq!(spec.max_connections, 1);
        assert!(
            s.m.snapshot().downloads.is_empty(),
            "not a download in the list"
        );
        fetched(&mut s, format!("# path = pub/f/x.iso\nhttps://m1.example.org/pub/f/x.iso\n{ISO}\nrsync://m2.example.org/x.iso\n").as_bytes());
        let found = answer.try_recv().unwrap().unwrap();
        assert_eq!(
            found.iter().map(|c| c.url.as_str()).collect::<Vec<_>>(),
            ["https://m1.example.org/pub/f/x.iso"]
        );
        assert_eq!(
            fs::read_dir(&s.links).unwrap().count(),
            0,
            "the list is deleted once read"
        );
        assert!(s.direct.log().contains(&"remove 1".to_owned()));
    }

    #[test]
    fn a_mirror_list_too_large_is_cancelled_and_a_link_without_one_isnt_fetched() {
        let mut s = setup("mirror-list-large");
        let (reply, answer) = channel();
        s.m.fetch_mirror_list(ISO, reply).unwrap();
        s.direct.progress(
            TransferId(1),
            0,
            Some(crate::mirrors::MAX_LIST_BYTES as u64 + 1),
        );
        s.m.pump(T0);
        assert_eq!(answer.try_recv().unwrap(), Err(ErrorCode::InvalidInput));
        assert!(s.direct.log().contains(&"cancel 1".to_owned()));
        let (reply, _) = channel();
        assert_eq!(
            s.m.fetch_mirror_list("https://example.org/x.iso", reply),
            Err(ErrorCode::NotFound)
        );
    }

    #[test]
    fn the_add_dialog_gives_a_link_the_mirrors_the_user_chose() {
        let mut s = setup("mirrors-added");
        let request = AddRequest {
            links: vec![ISO.to_owned()],
            mirrors: vec![
                "https://m1.example.org/x.iso".to_owned(),
                "ftp://m2.example.org/x.iso".to_owned(),
            ],
            ..AddRequest::default()
        };
        let results = s.m.add_request(&request, T0).unwrap();
        assert!(
            matches!(results[0].outcome, AddOutcome::Added { .. }),
            "{results:?}"
        );
        s.m.pump(T0);
        assert_eq!(
            s.direct.spec(TransferId(1)).urls,
            [
                ISO,
                "https://m1.example.org/x.iso",
                "ftp://m2.example.org/x.iso"
            ]
        );
        let stored = s.db.downloads().unwrap().remove(0);
        assert_eq!(
            stored.options.known().unwrap().urls.len(),
            3,
            "kept across a restart"
        );
        // Only for one link, at most 8, each a mirror the link may have.
        let two = AddRequest {
            links: vec![ISO.to_owned(), "https://example.org/y.iso".to_owned()],
            ..request.clone()
        };
        assert_eq!(s.m.add_request(&two, T0), Err(ErrorCode::InvalidInput));
        let nine = AddRequest {
            mirrors: (0..9)
                .map(|i| format!("https://m{i}.example.org/x.iso"))
                .collect(),
            ..request.clone()
        };
        assert_eq!(s.m.add_request(&nine, T0), Err(ErrorCode::InvalidInput));
        let rsync = AddRequest {
            mirrors: vec!["rsync://m.example.org/x.iso".to_owned()],
            allow_duplicate: true,
            ..request.clone()
        };
        assert_eq!(
            s.m.add_request(&rsync, T0).unwrap()[0].outcome,
            AddOutcome::Failed {
                code: ErrorCode::UnsupportedScheme
            }
        );
    }

    #[test]
    fn a_paused_download_takes_the_chosen_mirrors_from_its_checkpoint_and_a_running_one_refuses() {
        let mut s = setup("mirrors-set");
        let request = AddRequest {
            links: vec![ISO.to_owned()],
            ..AddRequest::default()
        };
        let id = match &s.m.add_request(&request, T0).unwrap()[0].outcome {
            AddOutcome::Added { id, .. } => id.clone(),
            other => panic!("{other:?}"),
        };
        s.m.pump(T0);
        let mirror = "https://m1.example.org/x.iso".to_owned();
        assert_eq!(
            s.m.set_mirrors(&id, std::slice::from_ref(&mirror)),
            Err(ErrorCode::InvalidState),
            "running"
        );
        assert!(!s.m.mirrors(&id).unwrap().changeable);
        s.m.pause(&id).unwrap();
        s.m.pump(T0);
        assert!(s.m.mirrors(&id).unwrap().changeable);
        assert_eq!(
            s.m.set_mirrors(&id, &[ISO.to_owned()]),
            Err(ErrorCode::InvalidInput),
            "its own link"
        );
        assert_eq!(
            s.m.set_mirrors(&id, &[mirror.clone(), mirror.clone()]),
            Err(ErrorCode::InvalidInput),
            "twice"
        );
        s.m.set_mirrors(&id, std::slice::from_ref(&mirror)).unwrap();
        assert!(
            s.direct.log().contains(&"release 1".to_owned()),
            "{:?}",
            s.direct.log()
        );
        assert_eq!(
            s.m.mirrors(&id).unwrap().chosen,
            std::slice::from_ref(&mirror)
        );
        s.m.resume(&id).unwrap();
        s.m.pump(T0);
        assert_eq!(s.direct.spec(TransferId(2)).urls, [ISO.to_owned(), mirror]);
        // Choosing none takes them away again.
        s.m.pause(&id).unwrap();
        s.m.pump(T0);
        s.m.set_mirrors(&id, &[]).unwrap();
        assert!(s.m.mirrors(&id).unwrap().chosen.is_empty());
    }

    #[test]
    fn the_mirrors_a_server_announced_are_offered_until_chosen() {
        let mut s = setup("mirrors-announced");
        let request = AddRequest {
            links: vec![ISO.to_owned()],
            ..AddRequest::default()
        };
        let id = match &s.m.add_request(&request, T0).unwrap()[0].outcome {
            AddOutcome::Added { id, .. } => id.clone(),
            other => panic!("{other:?}"),
        };
        s.m.pump(T0);
        s.direct.announce(
            TransferId(1),
            &[
                "https://m1.example.org/x.iso",
                "https://m2.example.org/x.iso",
            ],
        );
        s.m.pump(T0);
        let mirrors = s.m.mirrors(&id).unwrap();
        assert_eq!(mirrors.announced.len(), 2);
        assert_eq!(
            mirrors.announced[0].source,
            crate::mirrors::MirrorSource::Announced
        );
        assert_eq!(
            mirrors.official,
            Some(crate::mirrors::MirrorProject::Fedora)
        );
    }
}

mod adding_through_the_service {
    //! What the app's `add_downloads` command runs (#60): `.torrent` links fetched first, then
    //! everything added, with the results in the request's order.
    use super::*;
    use crate::destination::FolderSettings;
    use crate::manager::adding::{is_torrent_link, AddOutcome, AddRequest};
    use crate::manager::ManagerService;
    use crate::torrent::bencode::Value;
    use crate::torrent::tests::{file, multi, torrent};
    use crate::torrent_engine::fake::FakeTorrentEngine;
    use std::fs;
    use std::time::{Duration, Instant};

    const LINK: &str = "https://tracker.example/files/album.torrent?key=1";

    fn service(test: &str) -> (ManagerService, FakeControl, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("v2-service-add-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("downloads")).unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.save_section(
            &FolderSettings {
                default_directory: dir.join("downloads").to_string_lossy().into_owned(),
                category_subfolders: false,
                ..FolderSettings::default()
            },
            T0,
        )
        .unwrap();
        let fake = FakeTransfer::new();
        let direct = fake.control();
        let m = Manager::open(Box::new(fake), db)
            .unwrap()
            .with_torrents(Box::new(FakeTorrentEngine::new()))
            .with_torrent_links(dir.join("torrent-links"))
            .unwrap();
        (ManagerService::start(m, |_| {}), direct, dir)
    }

    /// Waits until the engine was given `n` transfers.
    fn wait_for_adds(direct: &FakeControl, n: usize) {
        let until = Instant::now() + Duration::from_secs(10);
        while direct.log().iter().filter(|l| *l == "add").count() < n {
            assert!(Instant::now() < until, "{:?}", direct.log());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn torrent_links_are_told_apart_as_v1_did() {
        assert!(is_torrent_link("https://e.com/a/album.TORRENT"));
        assert!(is_torrent_link("http://e.com/album.torrent?x=1#y"));
        assert!(!is_torrent_link(
            "https://e.com/download.php?f=album.torrent"
        ));
        assert!(!is_torrent_link("ftp://e.com/album.torrent"));
        assert!(!is_torrent_link("magnet:?xt=urn:btih:aa"));
        assert!(!is_torrent_link("https://e.com/album.torrent.zip"));
    }

    #[test]
    fn a_torrent_link_is_fetched_then_added_with_every_result_in_order() {
        let (service, direct, dir) = service("ordered");
        let request = AddRequest {
            links: vec![
                "https://example.com/a.zip".to_owned(),
                LINK.to_owned(),
                "file:///etc/passwd".to_owned(),
            ],
            ..AddRequest::default()
        };
        let adding = std::thread::spawn(move || {
            let results = service.add(request, Duration::from_secs(10));
            (service, results)
        });
        wait_for_adds(&direct, 1);
        let spec = direct.spec(TransferId(1));
        assert_eq!(spec.urls, [LINK], "the link is fetched first");
        let bytes = torrent(
            multi("album", vec![file(&["a.mp4"], 20_000)], 16_384, 2),
            vec![("announce", Value::str("https://tracker.example/announce"))],
        );
        fs::write(spec.directory.join(spec.file_name.unwrap()), bytes).unwrap();
        direct.complete(TransferId(1));
        let (service, results) = adding.join().unwrap();
        let results = results.unwrap();
        let sources: Vec<&str> = results.iter().map(|r| r.source.as_str()).collect();
        assert_eq!(
            sources,
            ["https://example.com/a.zip", LINK, "file:///etc/passwd"]
        );
        assert!(matches!(results[0].outcome, AddOutcome::Added { .. }));
        let AddOutcome::Added { id } = &results[1].outcome else {
            panic!("{:?}", results[1].outcome);
        };
        let id = id.clone();
        let kind = service.call(move |m| m.get(&id).unwrap().kind).unwrap();
        assert_eq!(kind, DownloadKind::Torrent);
        assert_eq!(
            results[2].outcome,
            AddOutcome::Failed {
                code: ErrorCode::UnsupportedScheme
            }
        );
        drop(service);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fetch_that_takes_too_long_is_cancelled_and_says_so() {
        let (service, direct, dir) = service("slow");
        let request = AddRequest {
            links: vec![LINK.to_owned()],
            ..AddRequest::default()
        };
        let results = service.add(request, Duration::from_millis(200)).unwrap();
        let AddOutcome::NotFetched { error } = &results[0].outcome else {
            panic!("{:?}", results[0].outcome);
        };
        assert!(error.retryable, "{error:?}");
        assert!(direct.log().contains(&"cancel 1".to_owned()));
        drop(service);
        let _ = fs::remove_dir_all(&dir);
    }
}

/// What a download stops at for the user's confirmation (#67): a redirect from https to http, and
/// a link from the browser that reaches this computer or a private network (ADR-0006).
mod confirmations {
    use super::*;
    use crate::domain::{Confirm, ConfirmKind};
    use crate::transfer::Trust;

    fn local_address() -> TransferError {
        TransferError::new(FailureClass::Permanent, None, "a local address").with_confirm(
            Confirm::LocalAddress {
                host: "router.example".to_owned(),
                address: "192.168.1.1".to_owned(),
            },
        )
    }

    fn from_browser() -> TransferSpec {
        TransferSpec {
            trust: Trust {
                from_browser: true,
                ..Trust::default()
            },
            ..spec()
        }
    }

    #[test]
    fn allowing_a_local_address_retries_the_download_with_it_confirmed() {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        let id = m.add(DownloadKind::Http, from_browser(), T0).unwrap();
        m.pump(T0);
        assert!(control.spec(TransferId(1)).trust.confirms_local_addresses());
        control.fail(TransferId(1), local_address());
        m.pump(T0 + 1);
        assert_eq!(status(&m, &id), DownloadStatus::Failed);

        m.allow_download(&id, ConfirmKind::LocalAddress).unwrap();
        m.pump(T0 + 2);
        let again = control.spec(TransferId(2));
        assert!(again.trust.from_browser && again.trust.local_address_confirmed);
        assert!(!again.trust.confirms_local_addresses());
        assert!(
            !again.trust.insecure_redirect_confirmed,
            "only what was asked"
        );
        assert_eq!(m.get(&id).unwrap().error, None);
    }

    #[test]
    fn allowing_a_redirect_to_http_retries_the_download_with_it_confirmed() {
        let (mut m, control, id) = setup();
        let error = TransferError::new(FailureClass::Permanent, None, "insecure").with_confirm(
            Confirm::InsecureRedirect {
                host: "mirror.example".to_owned(),
            },
        );
        control.fail(TransferId(1), error);
        m.pump(T0 + 1);
        m.allow_download(&id, ConfirmKind::InsecureRedirect)
            .unwrap();
        let again = control.spec(TransferId(2));
        assert!(again.trust.insecure_redirect_confirmed);
        assert!(!again.trust.local_address_confirmed);
    }

    #[test]
    fn nothing_is_allowed_that_the_download_didnt_stop_at() {
        let (mut m, control, id) = setup();
        // Not failed yet.
        assert_eq!(
            m.allow_download(&id, ConfirmKind::LocalAddress),
            Err(ErrorCode::InvalidState)
        );
        // Failed for another reason, or waiting for the other confirmation.
        control.fail(
            TransferId(1),
            TransferError::new(FailureClass::Permanent, Some(404), "Not found"),
        );
        m.pump(T0 + 1);
        assert_eq!(
            m.allow_download(&id, ConfirmKind::LocalAddress),
            Err(ErrorCode::InvalidState)
        );
        assert_eq!(control.log(), ["add"], "nothing retried");
        assert_eq!(
            m.allow_download("d-missing", ConfirmKind::LocalAddress),
            Err(ErrorCode::NotFound)
        );
    }

    #[test]
    fn where_a_download_came_from_and_what_was_allowed_survive_a_restart() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        let id = m.add(DownloadKind::Http, from_browser(), T0).unwrap();
        m.pump(T0);
        control.fail(TransferId(1), local_address());
        m.pump(T0 + 1);
        m.allow_download(&id, ConfirmKind::LocalAddress).unwrap();
        m.pump(T0 + 2);
        drop(m);

        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
        m.pump(T0 + 3);
        let again = control.spec(TransferId(1));
        assert_eq!(
            again.trust,
            Trust {
                from_browser: true,
                local_address_confirmed: true,
                insecure_redirect_confirmed: false,
            }
        );
    }

    #[test]
    fn a_link_from_the_browser_is_marked_and_a_typed_one_isnt() {
        let dir = std::env::temp_dir().join(format!("v2-from-browser-{}", std::process::id()));
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        for (from_browser, file) in [(true, "b.zip"), (false, "t.zip")] {
            let request = AddRequest {
                links: vec![format!("https://example.com/{file}")],
                directory: Some(dir.to_string_lossy().into_owned()),
                create_directory: true,
                from_browser,
                ..AddRequest::default()
            };
            m.add_request(&request, T0).unwrap();
        }
        m.pump(T0);
        assert!(control.spec(TransferId(1)).trust.from_browser);
        assert!(!control.spec(TransferId(2)).trust.from_browser);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// An international domain name is stored and shown in its ASCII form (PO decision on #67).
#[test]
fn a_link_with_an_international_domain_name_is_added_in_its_ascii_form() {
    let dir = std::env::temp_dir().join(format!("v2-idn-{}", std::process::id()));
    let fake = FakeTransfer::new();
    let control = fake.control();
    let mut m = in_memory(fake);
    let request = AddRequest {
        links: vec!["https://b\u{fc}cher.example/a.zip".to_owned()],
        directory: Some(dir.to_string_lossy().into_owned()),
        create_directory: true,
        ..AddRequest::default()
    };
    let results = m.add_request(&request, T0).unwrap();
    let AddOutcome::Added { id } = &results[0].outcome else {
        panic!("{results:?}");
    };
    assert_eq!(
        m.get(id).unwrap().source_url,
        "https://xn--bcher-kva.example/a.zip"
    );
    m.pump(T0);
    assert_eq!(
        control.spec(TransferId(1)).urls,
        ["https://xn--bcher-kva.example/a.zip"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Logins remembered in the system keychain, with the user's consent (#70, ADR-0015).
mod remembered_logins {
    use super::*;
    use crate::keychain::MemoryKeychain;
    use crate::transfer::{Credentials, Header};

    fn login() -> Credentials {
        Credentials {
            user_name: "alice".to_owned(),
            password: "REMEMBERED-70".into(),
        }
    }

    fn with_login() -> TransferSpec {
        TransferSpec {
            credentials: Some(login()),
            headers: vec![Header {
                name: "Cookie".to_owned(),
                value: "session=REMEMBERED-COOKIE".into(),
            }],
            ..spec()
        }
    }

    fn open(db: &Arc<Database>, keychain: &MemoryKeychain) -> (Manager, FakeControl) {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let m =
            Manager::open_with_keychain(Box::new(fake), Arc::clone(db), Box::new(keychain.clone()))
                .unwrap();
        (m, control)
    }

    #[test]
    fn a_remembered_login_comes_back_after_a_restart_and_the_download_goes_on() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keychain = MemoryKeychain::default();
        let id = {
            let (mut m, _) = open(&db, &keychain);
            let id = m.add(DownloadKind::Http, with_login(), T0).unwrap();
            m.remember_login(&id).unwrap();
            id
        };
        assert_eq!(keychain.ids(), std::slice::from_ref(&id));
        let (mut m, control) = open(&db, &keychain);
        assert!(!m.needs_login(&id));
        assert_eq!(m.get(&id).unwrap().error, None);
        assert_eq!(
            status(&m, &id),
            DownloadStatus::Queued,
            "not held for a login"
        );
        m.pump(T0 + 1);
        let again = control.spec(TransferId(1));
        assert_eq!(again.credentials, Some(login()));
        assert_eq!(again.headers, with_login().headers);
    }

    #[test]
    fn a_login_not_remembered_is_asked_for_again_as_before() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keychain = MemoryKeychain::default();
        let id = {
            let (mut m, _) = open(&db, &keychain);
            m.add(DownloadKind::Http, with_login(), T0).unwrap()
        };
        assert!(keychain.ids().is_empty(), "nothing saved without consent");
        let (m, _) = open(&db, &keychain);
        assert!(m.needs_login(&id));
    }

    #[test]
    fn removing_the_download_forgets_its_login() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keychain = MemoryKeychain::default();
        let (mut m, _) = open(&db, &keychain);
        let id = m.add(DownloadKind::Http, with_login(), T0).unwrap();
        m.remember_login(&id).unwrap();
        m.remove(&id, false).unwrap();
        assert!(keychain.ids().is_empty());
    }

    #[test]
    fn an_unavailable_keychain_saves_nothing_and_says_so() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keychain = MemoryKeychain::refusing();
        let id = {
            let (mut m, _) = open(&db, &keychain);
            let id = m.add(DownloadKind::Http, with_login(), T0).unwrap();
            assert_eq!(m.remember_login(&id), Err(ErrorCode::KeychainUnavailable));
            id
        };
        let (m, _) = open(&db, &MemoryKeychain::default());
        assert!(m.needs_login(&id), "not marked as saved");
    }

    #[test]
    fn a_saved_login_missing_from_the_keychain_is_asked_for_again() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keychain = MemoryKeychain::default();
        let id = {
            let (mut m, _) = open(&db, &keychain);
            let id = m.add(DownloadKind::Http, with_login(), T0).unwrap();
            m.remember_login(&id).unwrap();
            id
        };
        // The user removed it from the keychain while V2 was closed.
        keychain.delete(&id).unwrap();
        let (m, _) = open(&db, &keychain);
        assert!(m.needs_login(&id));
    }

    #[test]
    fn only_a_download_with_a_login_can_have_it_remembered() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (mut m, _) = open(&db, &MemoryKeychain::default());
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        assert_eq!(m.remember_login(&id), Err(ErrorCode::InvalidState));
        assert_eq!(m.remember_login("d-missing"), Err(ErrorCode::NotFound));
    }
}

/// #251: what a download does reaches the app's log, from the engine's events and from the
/// user's actions. A retry the engine gets past before the next pump is still logged.
#[test]
fn a_download_s_life_reaches_the_app_log() {
    use tracing_subscriber::layer::SubscriberExt;
    let log = crate::logs::AppLog::new();
    let _default =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(log.layer()));
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 1024, Some(4096));
    m.pump(T0 + 1);
    control.emit(TransferEvent::Changed {
        snapshot: TransferSnapshot {
            status: DownloadStatus::Retrying,
            retry_at_ms: Some(T0 + 11_000),
            error: Some(TransferError::new(
                FailureClass::Transient,
                Some(503),
                "The server is busy",
            )),
            ..control.snapshot(TransferId(1))
        },
    });
    control.progress(TransferId(1), 2048, Some(4096));
    m.pump(T0 + 1_000);
    m.pause(&id).unwrap();
    m.pump(T0 + 2_000);
    m.resume(&id).unwrap();
    m.pump(T0 + 3_000);
    control.progress(TransferId(1), 3072, Some(4096));
    m.pump(T0 + 4_000);
    control.complete(TransferId(1));
    m.pump(T0 + 5_000);
    let lines: Vec<_> = log
        .lines()
        .into_iter()
        .filter(|l| l.target.ends_with("lifecycle"))
        .map(|l| (l.level, l.message))
        .collect();
    use crate::logs::LogLevel::{Info, Warn};
    let line = |level, text: &str| (level, format!("download {id} {text}"));
    assert_eq!(
        lines,
        [
            line(Info, "added (https, example.com)"),
            line(Info, "started at 1024 of 4096 bytes"),
            line(
                Warn,
                "retry 1 in 10 s at 1024 of 4096 bytes: The server is busy [transient, HTTP 503]"
            ),
            line(Info, "paused at 2048 of 4096 bytes"),
            line(Info, "queued"),
            line(Info, "started at 3072 of 4096 bytes"),
            line(Info, "completed: 4096 bytes"),
        ]
    );
}

/// #604: what the engine notes about a download that its status doesn't show reaches the app's
/// log, as one line each.
#[test]
fn the_engine_s_notes_reach_the_app_log() {
    use tracing_subscriber::layer::SubscriberExt;
    let log = crate::logs::AppLog::new();
    let _default =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(log.layer()));
    let (mut m, control, id) = setup();
    control.progress(TransferId(1), 1024, Some(4096));
    m.pump(T0 + 1);
    control.emit(TransferEvent::Noted {
        id: TransferId(1),
        note: crate::transfer::TransferNote::QuietWait {
            host: "example.com".to_owned(),
            wait_secs: 20,
        },
    });
    m.pump(T0 + 2);
    let lines: Vec<_> = log
        .lines()
        .into_iter()
        .filter(|l| l.target.ends_with("lifecycle"))
        .map(|l| l.message)
        .collect();
    assert_eq!(
        lines.last().map(String::as_str),
        Some(format!("download {id} waits 20 s: example.com asked to slow down").as_str()),
        "{lines:?}"
    );
}

/// #251, as the PO's tokenised link: a secret in the link's path, query or login reaches no line
/// of the app's log. Redaction catches a named token in a query but not one in a path, so the
/// lines never hold the link, only its host.
#[test]
fn a_link_s_secrets_reach_no_line_of_the_app_log() {
    use tracing_subscriber::layer::SubscriberExt;
    let log = crate::logs::AppLog::new();
    let _default =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(log.layer()));
    let fake = FakeTransfer::new();
    let control = fake.control();
    let mut m = in_memory(fake);
    let mut spec = spec();
    spec.urls = vec![
        "https://me:LEAK-PASSWORD-251@ts.example.net/LEAK-PATH-TOKEN-251/a.zip?q=LEAK-QUERY-251"
            .to_owned(),
    ];
    let id = m.add(DownloadKind::Http, spec, T0).unwrap();
    control.progress(TransferId(1), 1024, Some(4096));
    m.pump(T0 + 1);
    control.fail(
        TransferId(1),
        TransferError::new(FailureClass::Permanent, Some(403), "The link has expired"),
    );
    m.pump(T0 + 2);
    let lines = log.lines();
    assert!(
        lines
            .iter()
            .any(|l| l.message == format!("download {id} added (https, ts.example.net)")),
        "{lines:?}"
    );
    // The failure message shows the lines, not the planted value: CodeQL's cleartext-logging
    // rule reads a panic message that names a secret as logging it.
    for planted in ["LEAK-PASSWORD-251", "LEAK-PATH-TOKEN-251", "LEAK-QUERY-251"] {
        assert!(
            lines.iter().all(|l| !l.message.contains(planted)),
            "a part of the link reached the log: {lines:?}"
        );
    }
}

/// #264: a download that leaves the list says so in the app's log, with whether its files went.
#[test]
fn removing_a_download_writes_its_line_to_the_app_log() {
    use tracing_subscriber::layer::SubscriberExt;
    let log = crate::logs::AppLog::new();
    let _default =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(log.layer()));
    let (mut m, control, first) = setup();
    control.progress(TransferId(1), 4096, Some(4096));
    control.complete(TransferId(1));
    m.pump(T0 + 1);
    let second = m.add(DownloadKind::Http, spec(), T0 + 2).unwrap();
    m.pump(T0 + 3);
    m.remove(&first, false).unwrap();
    m.remove(&second, true).unwrap();
    let lines: Vec<_> = log
        .lines()
        .into_iter()
        .filter(|l| l.message.contains("removed from the list"))
        .map(|l| l.message)
        .collect();
    assert_eq!(
        lines,
        [
            format!("download {first} removed from the list"),
            format!("download {second} removed from the list, and its files deleted"),
        ]
    );
}

/// #318: a download that failed because there was no network waits for it, and starts again
/// from its checkpoint when the system says the network changed (PO decisions, 2026-11-05).
mod network {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn named(name: &str) -> TransferSpec {
        TransferSpec {
            file_name: Some(name.to_owned()),
            ..spec()
        }
    }

    fn no_network() -> TransferError {
        TransferError::new(
            FailureClass::Transient,
            None,
            "The server name could not be resolved.",
        )
        .with_no_network()
    }

    /// 2026-10-19 12:00, a Monday.
    fn noon() -> DateTime {
        jiff::civil::date(2026, 10, 19).at(12, 0, 0, 0)
    }

    /// A manager running one download at a time, and the signal the network watcher raises.
    fn setup() -> (Manager, FakeControl, Arc<AtomicBool>) {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let signal = Arc::new(AtomicBool::new(false));
        let mut m = in_memory(fake).with_network_signal(Arc::clone(&signal));
        m.set_queue_settings(QueueSettings {
            max_concurrent_downloads: 1,
            ..QueueSettings::default()
        })
        .unwrap();
        (m, control, signal)
    }

    fn adds(control: &FakeControl) -> usize {
        control.log().iter().filter(|c| *c == "add").count()
    }

    #[test]
    fn a_download_without_network_waits_for_it_and_frees_its_slot() {
        let (mut m, control, _) = setup();
        let a = m.add(DownloadKind::Http, named("a.zip"), T0).unwrap();
        let b = m.add(DownloadKind::Http, named("b.zip"), T0).unwrap();
        control.progress(TransferId(1), 1024, Some(4096));
        control.fail(TransferId(1), no_network());
        m.pump(T0 + 1);
        assert_eq!(status(&m, &a), DownloadStatus::WaitingForNetwork);
        let record = m.get(&a).unwrap();
        assert_eq!(record.progress.completed_bytes, 1024, "its bytes are kept");
        assert!(
            record.error.as_ref().is_some_and(|e| e.no_network),
            "the reason shows"
        );
        assert_eq!(status(&m, &b), DownloadStatus::Queued);
        assert_eq!(adds(&control), 2, "b took a's slot");
        // Nothing starts it again until the network changes, however many ticks pass.
        control.complete(TransferId(2));
        m.pump(T0 + 2);
        m.tick(T0 + 3, noon());
        assert_eq!(adds(&control), 2);
        assert_eq!(status(&m, &a), DownloadStatus::WaitingForNetwork);
    }

    /// #583: the engine hears that the network changed, so a download waiting out a retry after
    /// losing the network tries again at once; only when the signal was raised.
    #[test]
    fn the_engine_is_told_when_the_network_changes() {
        let (mut m, control, signal) = setup();
        m.add(DownloadKind::Http, named("a.zip"), T0).unwrap();
        m.tick(T0 + 1, noon());
        assert!(!control.log().contains(&"network_changed".to_owned()));
        signal.store(true, Ordering::SeqCst);
        m.tick(T0 + 2, noon());
        let told = control
            .log()
            .iter()
            .filter(|c| *c == "network_changed")
            .count();
        assert_eq!(told, 1);
        m.tick(T0 + 3, noon());
        let told = control
            .log()
            .iter()
            .filter(|c| *c == "network_changed")
            .count();
        assert_eq!(told, 1, "once for each change");
    }

    #[test]
    fn other_failures_stay_failed() {
        let (mut m, control, signal) = setup();
        let a = m.add(DownloadKind::Http, named("a.zip"), T0).unwrap();
        control.fail(
            TransferId(1),
            TransferError::new(FailureClass::Permanent, Some(404), "Not found"),
        );
        m.pump(T0 + 1);
        assert_eq!(status(&m, &a), DownloadStatus::Failed);
        signal.store(true, Ordering::SeqCst);
        m.tick(T0 + 2, noon());
        assert_eq!(
            status(&m, &a),
            DownloadStatus::Failed,
            "the network isn't its problem"
        );
        assert_eq!(adds(&control), 1);
    }

    #[test]
    fn when_the_network_changes_it_starts_again_from_its_checkpoint() {
        let (mut m, control, signal) = setup();
        let a = m.add(DownloadKind::Http, named("a.zip"), T0).unwrap();
        control.fail(TransferId(1), no_network());
        m.pump(T0 + 1);
        signal.store(true, Ordering::SeqCst);
        m.tick(T0 + 2, noon());
        assert!(!signal.load(Ordering::SeqCst), "the signal is taken");
        assert_eq!(adds(&control), 2, "started again");
        assert!(
            control.spec(TransferId(2)).resume.is_some(),
            "from what it kept"
        );
        assert_ne!(status(&m, &a), DownloadStatus::WaitingForNetwork);
        assert_eq!(m.get(&a).unwrap().error, None);
        // Still no network: it waits again, and the next change starts it again.
        control.fail(TransferId(2), no_network());
        m.pump(T0 + 3);
        assert_eq!(status(&m, &a), DownloadStatus::WaitingForNetwork);
        signal.store(true, Ordering::SeqCst);
        m.tick(T0 + 4, noon());
        assert_eq!(adds(&control), 3);
    }

    #[test]
    fn a_waiting_download_waits_for_a_slot_like_any_other() {
        let (mut m, control, signal) = setup();
        let a = m.add(DownloadKind::Http, named("a.zip"), T0).unwrap();
        control.fail(TransferId(1), no_network());
        m.pump(T0 + 1);
        let b = m.add(DownloadKind::Http, named("b.zip"), T0 + 1).unwrap();
        m.pump(T0 + 1);
        assert_eq!(adds(&control), 2, "b runs");
        signal.store(true, Ordering::SeqCst);
        m.tick(T0 + 2, noon());
        assert_eq!(status(&m, &a), DownloadStatus::Queued, "waits for b's slot");
        assert_eq!(adds(&control), 2);
        control.complete(TransferId(2));
        m.pump(T0 + 3);
        assert_eq!(status(&m, &b), DownloadStatus::Completed);
        assert_eq!(adds(&control), 3, "then a starts");
    }

    #[test]
    fn a_waiting_download_can_be_cancelled_retried_or_paused() {
        let (mut m, control, _) = setup();
        let mut ids = Vec::new();
        for name in ["a.zip", "b.zip", "c.zip"] {
            let id = m.add(DownloadKind::Http, named(name), T0).unwrap();
            let transfer = TransferId(adds(&control) as u64);
            control.fail(transfer, no_network());
            m.pump(T0 + 1);
            assert_eq!(status(&m, &id), DownloadStatus::WaitingForNetwork, "{name}");
            ids.push(id);
        }
        m.cancel(&ids[0]).unwrap();
        m.pump(T0 + 2);
        assert_eq!(status(&m, &ids[0]), DownloadStatus::Removed);
        m.retry(&ids[1]).unwrap();
        assert_eq!(adds(&control), 4, "retried by hand at once");
        m.pause(&ids[2]).unwrap();
        assert_eq!(status(&m, &ids[2]), DownloadStatus::Paused);
        control.complete(TransferId(4));
        m.pump(T0 + 3);
        assert_eq!(adds(&control), 4, "a paused download stays paused");
    }

    #[test]
    fn with_the_setting_off_it_fails_as_before_and_turning_it_off_fails_those_waiting() {
        let (mut m, control, signal) = setup();
        let a = m.add(DownloadKind::Http, named("a.zip"), T0).unwrap();
        control.fail(TransferId(1), no_network());
        m.pump(T0 + 1);
        assert_eq!(status(&m, &a), DownloadStatus::WaitingForNetwork);
        m.set_queue_settings(QueueSettings {
            max_concurrent_downloads: 1,
            restart_on_network: false,
            ..QueueSettings::default()
        })
        .unwrap();
        assert_eq!(status(&m, &a), DownloadStatus::Failed, "no longer waits");
        let b = m.add(DownloadKind::Http, named("b.zip"), T0).unwrap();
        control.fail(TransferId(2), no_network());
        m.pump(T0 + 2);
        assert_eq!(status(&m, &b), DownloadStatus::Failed);
        signal.store(true, Ordering::SeqCst);
        m.tick(T0 + 3, noon());
        assert_eq!(adds(&control), 2, "nothing starts by itself");
    }

    #[test]
    fn after_a_restart_a_waiting_download_tries_again() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let a = {
            let fake = FakeTransfer::new();
            let control = fake.control();
            let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
            let a = m.add(DownloadKind::Http, named("a.zip"), T0).unwrap();
            control.fail(TransferId(1), no_network());
            m.pump(T0 + 1);
            assert_eq!(status(&m, &a), DownloadStatus::WaitingForNetwork);
            a
        };
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = Manager::open(Box::new(fake), db).unwrap();
        m.pump(T0 + 2);
        assert_eq!(adds(&control), 1, "a start of the app is a new try");
        assert_ne!(status(&m, &a), DownloadStatus::WaitingForNetwork);
    }
}

/// #350, part A: the daily window, reproduced case by case. Each test is a regression test for
/// what users expect of it (docs/ENGINE_CONTRACT.md, "The schedule").
mod schedule {
    use super::*;
    use crate::queue::{QueueSettings, ScheduleSettings};
    use jiff::civil::{date, DateTime};

    /// 2026-10-19 is a Monday.
    fn on(day: i8, hour: i8, minute: i8) -> DateTime {
        date(2026, 10, day).at(hour, minute, 0, 0)
    }

    fn window(start: &str, stop: Option<&str>, days: Vec<u8>) -> QueueSettings {
        QueueSettings {
            max_concurrent_downloads: 3,
            schedule: ScheduleSettings {
                enabled: true,
                start_time: start.to_owned(),
                stop_time: stop.map(str::to_owned),
                days,
            },
            ..QueueSettings::default()
        }
    }

    fn named(name: &str) -> TransferSpec {
        TransferSpec {
            file_name: Some(name.to_owned()),
            ..spec()
        }
    }

    fn adds(control: &FakeControl) -> usize {
        control.log().iter().filter(|c| *c == "add").count()
    }

    fn manager(settings: QueueSettings) -> (Manager, FakeControl) {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        m.set_queue_settings(settings).unwrap();
        (m, control)
    }

    #[test]
    fn it_starts_exactly_at_the_start_and_never_twice() {
        let (mut m, control) = manager(window("02:00", Some("07:00"), (0..7).collect()));
        m.tick(T0, on(19, 1, 59));
        let id = m.add(DownloadKind::Http, named("a"), T0).unwrap();
        m.tick(T0, on(19, 1, 59));
        assert_eq!(adds(&control), 0, "01:59 is before the window");
        m.tick(T0, on(19, 2, 0));
        assert_eq!(adds(&control), 1, "02:00 opens it");
        control.status(TransferId(1), DownloadStatus::Downloading);
        for minute in 1..30 {
            m.tick(T0, on(19, 2, minute));
        }
        assert_eq!(adds(&control), 1, "started once, however many ticks");
        assert_eq!(status(&m, &id), DownloadStatus::Downloading);
    }

    #[test]
    fn a_window_across_midnight_runs_into_the_next_day_and_closes_there() {
        // Only Monday's window: Monday 23:00 to Tuesday 06:00.
        let (mut m, control) = manager(window("23:00", Some("06:00"), vec![0]));
        m.tick(T0, on(19, 22, 0));
        m.add(DownloadKind::Http, named("a"), T0).unwrap();
        m.tick(T0, on(19, 22, 59));
        assert_eq!(adds(&control), 0);
        m.tick(T0, on(19, 23, 0));
        assert_eq!(adds(&control), 1);
        control.status(TransferId(1), DownloadStatus::Downloading);
        m.tick(T0, on(20, 5, 59));
        assert!(
            !control.log().contains(&"pause 1".to_owned()),
            "still Monday's window"
        );
        m.tick(T0, on(20, 6, 0));
        assert!(
            control.log().contains(&"pause 1".to_owned()),
            "06:00 closes it"
        );
    }

    #[test]
    fn only_the_days_chosen_open_the_window() {
        // Saturday and Sunday only.
        let (mut m, control) = manager(window("09:00", Some("17:00"), vec![5, 6]));
        m.tick(T0, on(23, 8, 0));
        m.add(DownloadKind::Http, named("a"), T0).unwrap();
        m.tick(T0, on(23, 10, 0));
        assert_eq!(adds(&control), 0, "Friday isn't chosen");
        m.tick(T0, on(24, 9, 0));
        assert_eq!(adds(&control), 1, "Saturday is");
    }

    #[test]
    fn a_clock_set_back_out_of_the_window_pauses_and_forward_again_resumes() {
        let (mut m, control) = manager(window("02:00", Some("07:00"), (0..7).collect()));
        m.add(DownloadKind::Http, named("a"), T0).unwrap();
        m.tick(T0, on(19, 3, 0));
        assert_eq!(adds(&control), 1);
        control.status(TransferId(1), DownloadStatus::Downloading);
        m.pump(T0);
        // The clock is put back to 01:30, outside the window, then forward again.
        m.tick(T0, on(19, 1, 30));
        assert!(control.log().contains(&"pause 1".to_owned()));
        m.tick(T0, on(19, 3, 1));
        assert!(
            control.log().contains(&"resume 1".to_owned()),
            "and nothing else"
        );
        assert_eq!(adds(&control), 1, "never a second transfer");
    }

    #[test]
    fn the_schedule_leaves_paused_finished_and_failed_downloads_alone() {
        let (mut m, control) = manager(window("02:00", Some("07:00"), (0..7).collect()));
        m.tick(T0, on(19, 3, 0));
        let done = m.add(DownloadKind::Http, named("done"), T0).unwrap();
        let failed = m.add(DownloadKind::Http, named("failed"), T0).unwrap();
        let paused = m.add(DownloadKind::Http, named("paused"), T0).unwrap();
        m.tick(T0, on(19, 3, 0));
        control.complete(TransferId(1));
        control.fail(
            TransferId(2),
            TransferError::new(FailureClass::Permanent, Some(404), "Not found"),
        );
        m.pump(T0);
        m.pause(&paused).unwrap();
        m.pump(T0);
        // The window closes and opens again.
        m.tick(T0, on(19, 8, 0));
        m.tick(T0, on(20, 2, 0));
        assert_eq!(status(&m, &done), DownloadStatus::Completed);
        assert_eq!(status(&m, &failed), DownloadStatus::Failed);
        assert_eq!(
            status(&m, &paused),
            DownloadStatus::Paused,
            "a pause outlasts the window"
        );
        assert_eq!(adds(&control), 3);
    }

    #[test]
    fn after_a_restart_it_waits_outside_the_window_and_starts_inside_it() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        {
            let fake = FakeTransfer::new();
            let mut m = Manager::open(Box::new(fake), Arc::clone(&db)).unwrap();
            m.set_queue_settings(window("02:00", Some("07:00"), (0..7).collect()))
                .unwrap();
            m.tick(T0, on(19, 12, 0));
            m.add(DownloadKind::Http, named("a"), T0).unwrap();
            m.tick(T0, on(19, 12, 0));
        }
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = Manager::open(Box::new(fake), db).unwrap();
        m.set_queue_settings(window("02:00", Some("07:00"), (0..7).collect()))
            .unwrap();
        m.tick(T0, on(19, 13, 0));
        assert_eq!(
            adds(&control),
            0,
            "restarted outside the window: it still waits"
        );
        m.tick(T0, on(20, 2, 0));
        assert_eq!(adds(&control), 1, "and starts when it opens");
    }

    #[test]
    fn started_inside_the_window_after_missing_its_start_it_starts_at_once() {
        // The app was closed at 02:00 and opens at 04:00, still inside the window.
        let (mut m, control) = manager(window("02:00", Some("07:00"), (0..7).collect()));
        m.add_with(
            DownloadKind::Http,
            named("a"),
            AddOptions {
                start_paused: false,
                scheduled: true,
                category_id: None,
                ..AddOptions::default()
            },
            T0,
        )
        .unwrap();
        m.tick(T0, on(19, 4, 0));
        assert_eq!(adds(&control), 1);
    }
}

/// #350, part D (PO decisions, 2026-11-05): a download can start at a date and time of its own,
/// set when it is added or later. Its own time beats the daily window, and a time missed while
/// the app was closed starts it at once.
mod start_at {
    use super::*;
    use crate::domain::{ClockMove, ScheduleWindow, WaitReason, WaitsUntil};
    use crate::queue::{QueueSettings, ScheduleSettings};
    use jiff::civil::{date, DateTime};

    /// 2026-10-19 is a Monday.
    fn on(day: i8, hour: i8, minute: i8) -> DateTime {
        date(2026, 10, day).at(hour, minute, 0, 0)
    }

    fn named(name: &str) -> TransferSpec {
        TransferSpec {
            file_name: Some(name.to_owned()),
            ..spec()
        }
    }

    fn adds(control: &FakeControl) -> usize {
        control.log().iter().filter(|c| *c == "add").count()
    }

    fn started(control: &FakeControl) -> Vec<String> {
        let adds = control.log().iter().filter(|c| *c == "add").count() as u64;
        (1..=adds)
            .map(|n| control.spec(TransferId(n)).file_name.unwrap())
            .collect()
    }

    fn at(when: DateTime) -> AddOptions {
        AddOptions {
            start_at: Some(when),
            ..AddOptions::default()
        }
    }

    /// The daily window 02:00 to 07:00, on.
    fn night() -> QueueSettings {
        QueueSettings {
            schedule: ScheduleSettings {
                enabled: true,
                ..ScheduleSettings::default()
            },
            ..QueueSettings::default()
        }
    }

    fn manager(settings: QueueSettings) -> (Manager, FakeControl) {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = in_memory(fake);
        m.set_queue_settings(settings).unwrap();
        (m, control)
    }

    fn waits(m: &Manager, id: &str) -> Option<WaitsUntil> {
        m.snapshot()
            .downloads
            .into_iter()
            .find(|d| d.id == id)
            .unwrap()
            .waits_until
    }

    #[test]
    fn it_starts_at_its_own_time_once() {
        let (mut m, control) = manager(QueueSettings::default());
        m.tick(T0, on(19, 12, 0));
        let id = m
            .add_with(DownloadKind::Http, named("a"), at(on(24, 3, 0)), T0)
            .unwrap();
        m.tick(T0, on(24, 2, 59));
        assert_eq!(adds(&control), 0);
        assert_eq!(
            waits(&m, &id),
            Some(WaitsUntil {
                reason: WaitReason::ChosenTime,
                at: Some("2026-10-24T03:00".to_owned()),
                clock_moved: None,
            })
        );
        m.tick(T0, on(24, 3, 0));
        assert_eq!(adds(&control), 1, "Saturday 03:00");
        assert_eq!(waits(&m, &id), None);
        control.status(TransferId(1), DownloadStatus::Downloading);
        m.tick(T0, on(24, 3, 1));
        assert_eq!(adds(&control), 1, "never twice");
    }

    /// #593 (PO decision: the row explains it): a schedule with the same start and stop never
    /// opens. Settings allows it and says so; a download waiting for it says so too, rather than
    /// that it waits its turn. (An enabled schedule with no day is refused on save.)
    #[test]
    fn a_schedule_that_never_opens_is_said_to() {
        let (mut m, control) = manager(QueueSettings {
            schedule: ScheduleSettings {
                enabled: true,
                start_time: "23:30".to_owned(),
                stop_time: Some("23:30".to_owned()),
                ..ScheduleSettings::default()
            },
            ..QueueSettings::default()
        });
        m.tick(T0, on(19, 12, 0));
        let id = m.add(DownloadKind::Http, named("never"), T0).unwrap();
        m.tick(T0, on(19, 23, 31));
        assert_eq!(adds(&control), 0);
        assert_eq!(m.snapshot().schedule, None, "Settings: it never opens");
        assert_eq!(
            waits(&m, &id),
            Some(WaitsUntil {
                reason: WaitReason::ScheduleNeverOpens,
                at: None,
                clock_moved: None,
            })
        );
    }

    #[test]
    fn its_own_time_beats_the_daily_window() {
        let (mut m, control) = manager(night());
        m.tick(T0, on(19, 12, 0));
        let scheduled = m.add(DownloadKind::Http, named("night"), T0).unwrap();
        m.add_with(
            DownloadKind::Http,
            named("afternoon"),
            at(on(19, 15, 0)),
            T0,
        )
        .unwrap();
        assert_eq!(
            waits(&m, &scheduled),
            Some(WaitsUntil {
                reason: WaitReason::Schedule,
                at: Some("2026-10-20T02:00".to_owned()),
                clock_moved: None,
            }),
            "a scheduled download says when the window opens"
        );
        m.tick(T0, on(19, 15, 0));
        assert_eq!(
            started(&control),
            ["afternoon"],
            "outside the window, at its time"
        );
        control.status(TransferId(1), DownloadStatus::Downloading);
        m.tick(T0, on(19, 18, 0));
        assert!(
            !control.log().contains(&"pause 1".to_owned()),
            "the window doesn't hold it back once it started"
        );
    }

    fn moved(from: &str, to: &str) -> Option<ClockMove> {
        Some(ClockMove {
            from: from.to_owned(),
            to: to.to_owned(),
        })
    }

    /// #606 (PO decision: fix the delay, and the row says the clock moved): a start time keeps
    /// the computer's clock it was set under; once the clock is in another time zone, the row
    /// says so. It still starts at the time chosen, by the clock now.
    #[test]
    fn a_start_time_set_before_the_clock_moved_says_so() {
        let (mut m, control) = manager(QueueSettings::default());
        m.set_utc_offset(3600);
        m.tick(T0, on(19, 12, 0));
        let id = m
            .add_with(DownloadKind::Http, named("a"), at(on(24, 3, 0)), T0)
            .unwrap();
        assert_eq!(waits(&m, &id).unwrap().clock_moved, None, "the same clock");

        m.set_utc_offset(9 * 3600);
        m.tick(T0, on(19, 20, 0));
        assert_eq!(
            waits(&m, &id).unwrap().clock_moved,
            moved("UTC+01:00", "UTC+09:00")
        );
        // Chosen again by the clock now, it hasn't moved.
        m.set_start_at(&id, Some(on(24, 3, 0))).unwrap();
        assert_eq!(waits(&m, &id).unwrap().clock_moved, None);
        m.tick(T0, on(24, 3, 0));
        assert_eq!(adds(&control), 1, "03:00 by the clock now");
    }

    #[test]
    fn the_clock_a_start_time_was_set_under_is_kept_across_a_restart() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let id = {
            let mut m = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&db)).unwrap();
            m.set_utc_offset(-(5 * 3600 + 1800));
            m.tick(T0, on(19, 1, 0));
            m.add_with(DownloadKind::Http, named("a"), at(on(24, 2, 0)), T0)
                .unwrap()
        };
        let mut m = Manager::open(Box::new(FakeTransfer::new()), db).unwrap();
        m.set_utc_offset(0);
        m.tick(T0, on(19, 7, 0));
        assert_eq!(
            waits(&m, &id).unwrap().clock_moved,
            moved("UTC-05:30", "UTC+00:00")
        );
    }

    /// A start time set before the clock's time zone was known (or saved before #606) says
    /// nothing about it.
    #[test]
    fn a_start_time_without_a_known_clock_says_nothing_about_it() {
        let (mut m, _) = manager(QueueSettings::default());
        m.tick(T0, on(19, 12, 0));
        let id = m
            .add_with(DownloadKind::Http, named("a"), at(on(24, 3, 0)), T0)
            .unwrap();
        m.set_utc_offset(3600);
        m.tick(T0, on(19, 13, 0));
        assert_eq!(waits(&m, &id).unwrap().clock_moved, None);
    }

    #[test]
    fn a_time_missed_while_the_app_was_closed_starts_at_once() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        {
            let mut m = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&db)).unwrap();
            m.tick(T0, on(19, 1, 0));
            m.add_with(DownloadKind::Http, named("a"), at(on(19, 2, 0)), T0)
                .unwrap();
            m.tick(T0, on(19, 1, 30));
        }
        let fake = FakeTransfer::new();
        let control = fake.control();
        let mut m = Manager::open(Box::new(fake), db).unwrap();
        m.tick(T0, on(19, 1, 45));
        assert_eq!(adds(&control), 0, "its time was kept, and isn't here yet");
        m.tick(T0, on(19, 9, 0));
        assert_eq!(adds(&control), 1, "09:00, after 02:00 was missed");
    }

    #[test]
    fn a_waiting_or_paused_download_can_be_given_a_time_and_a_running_one_cannot() {
        let (mut m, control) = manager(QueueSettings {
            max_concurrent_downloads: 1,
            ..QueueSettings::default()
        });
        m.tick(T0, on(19, 12, 0));
        let running = m.add(DownloadKind::Http, named("running"), T0).unwrap();
        let waiting = m.add(DownloadKind::Http, named("waiting"), T0).unwrap();
        let paused = m.add(DownloadKind::Http, named("paused"), T0).unwrap();
        m.pause(&paused).unwrap();
        m.tick(T0, on(19, 12, 0));
        assert_eq!(
            m.set_start_at(&running, Some(on(19, 20, 0))),
            Err(ErrorCode::InvalidState)
        );
        m.set_start_at(&waiting, Some(on(19, 20, 0))).unwrap();
        m.set_start_at(&paused, Some(on(19, 21, 0))).unwrap();
        assert_eq!(
            status(&m, &paused),
            DownloadStatus::Queued,
            "a time un-pauses it"
        );
        control.complete(TransferId(1));
        m.tick(T0, on(19, 19, 0));
        assert_eq!(adds(&control), 1, "both wait for their times, slot or not");
        m.tick(T0, on(19, 20, 0));
        assert_eq!(started(&control), ["running", "waiting"]);
        // Taking the time away lets it start as any waiting download.
        m.set_start_at(&paused, None).unwrap();
        control.complete(TransferId(2));
        m.tick(T0, on(19, 20, 1));
        assert_eq!(started(&control), ["running", "waiting", "paused"]);
        assert_eq!(m.set_start_at("d-9999", None), Err(ErrorCode::NotFound));
    }

    /// #350, part C: the snapshot says when the schedule's window next opens and closes, for the
    /// Settings screen's "Next:" line.
    #[test]
    fn the_snapshot_says_when_the_window_next_opens() {
        let (mut m, _) = manager(night());
        assert_eq!(m.snapshot().schedule, None, "no clock read yet");
        m.tick(T0, on(19, 12, 0));
        assert_eq!(
            m.snapshot().schedule,
            Some(ScheduleWindow {
                opens: "2026-10-20T02:00".to_owned(),
                closes: "2026-10-20T07:00".to_owned(),
                open: false,
            })
        );
        m.tick(T0, on(20, 3, 0));
        assert!(m.snapshot().schedule.is_some_and(|w| w.open));
        m.set_queue_settings(QueueSettings::default()).unwrap();
        assert_eq!(m.snapshot().schedule, None, "the schedule is off");
    }

    #[test]
    fn its_time_is_saved_with_the_queue() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let id = {
            let mut m = Manager::open(Box::new(FakeTransfer::new()), Arc::clone(&db)).unwrap();
            m.tick(T0, on(19, 12, 0));
            let id = m
                .add_with(DownloadKind::Http, named("a"), at(on(24, 3, 0)), T0)
                .unwrap();
            m.tick(T0, on(19, 12, 0));
            id
        };
        let entry = db
            .queue()
            .unwrap()
            .into_iter()
            .find(|e| e.id == id)
            .unwrap();
        assert_eq!(entry.start_at.as_deref(), Some("2026-10-24T03:00"));
        let mut m = Manager::open(Box::new(FakeTransfer::new()), db).unwrap();
        m.tick(T0, on(19, 12, 1));
        assert_eq!(
            waits(&m, &id).and_then(|w| w.at),
            Some("2026-10-24T03:00".to_owned())
        );
    }
}

/// A new link for a download whose link expired (#466, PO decisions on #466): it continues from its
/// checkpoint with the new link, validated as a new one, and a login goes only to its own server.
mod new_link {
    use super::*;
    use crate::keychain::MemoryKeychain;
    use crate::transfer::{Checkpoint, Credentials, Header};

    const OLD: &str = "https://example.com/files/a.zip?token=old";

    fn open(db: &Arc<Database>, keychain: &MemoryKeychain) -> (Manager, FakeControl) {
        let fake = FakeTransfer::new();
        let control = fake.control();
        let m =
            Manager::open_with_keychain(Box::new(fake), Arc::clone(db), Box::new(keychain.clone()))
                .unwrap();
        (m, control)
    }

    fn checkpoint() -> Checkpoint {
        Checkpoint {
            format: crate::transfer::CHECKPOINT_FORMAT,
            source: "https://example.com/files/a.zip".to_owned(),
            total: 4096,
            etag: Some("\"v1\"".to_owned()),
            last_modified: Some("Sun, 06 Nov 1994 08:49:37 GMT".to_owned()),
            content_encoding: None,
            durable: vec![(0, 1024)],
        }
    }

    /// A download that got 1 KiB, was checkpointed, and failed as an expired link does.
    fn expired(m: &mut Manager, control: &FakeControl, request: TransferSpec) -> String {
        let id = m
            .add(
                DownloadKind::Http,
                TransferSpec {
                    urls: vec![OLD.to_owned()],
                    ..request
                },
                T0,
            )
            .unwrap();
        control.emit(TransferEvent::Checkpoint {
            id: TransferId(1),
            checkpoint: checkpoint(),
        });
        m.pump(T0 + 1);
        control.fail(
            TransferId(1),
            TransferError::new(FailureClass::Permanent, Some(403), "The link expired."),
        );
        m.pump(T0 + 2);
        assert_eq!(status(m, &id), DownloadStatus::Failed);
        id
    }

    fn with_login() -> TransferSpec {
        TransferSpec {
            credentials: Some(Credentials {
                user_name: "alice".to_owned(),
                password: "NEW-LINK-466".into(),
            }),
            headers: vec![Header {
                name: "Cookie".to_owned(),
                value: "session=NEW-LINK-COOKIE".into(),
            }],
            referrer: Some("https://example.com/page".to_owned()),
            ..spec()
        }
    }

    #[test]
    fn a_failed_download_continues_from_its_checkpoint_with_the_new_link() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (mut m, control) = open(&db, &MemoryKeychain::default());
        let id = expired(&mut m, &control, spec());
        let new = "https://example.com/files/a.zip?token=new";
        m.use_new_link(&id, new, T0 + 3).unwrap();
        m.pump(T0 + 4);
        let again = control.spec(TransferId(2));
        assert_eq!(again.urls, [new]);
        // The old tags are dropped: a new link may tag the same file anew (PO decision on #466).
        let expected = Checkpoint {
            etag: None,
            last_modified: None,
            ..checkpoint()
        };
        assert_eq!(
            again.resume,
            Some(Resume::NewLink {
                checkpoint: expected.clone()
            })
        );
        assert_eq!(db.checkpoint(&id), Ok(Some(Stored::Known(expected))));
        let stored = db.downloads().unwrap();
        assert_eq!(
            stored[0].source_url, new,
            "the new link is kept for later retries"
        );
        assert_eq!(m.get(&id).unwrap().source_url, new);
        assert_eq!(m.get(&id).unwrap().error, None);
    }

    #[test]
    fn a_paused_download_takes_a_new_link_too() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (mut m, control) = open(&db, &MemoryKeychain::default());
        let id = m.add(DownloadKind::Http, spec(), T0).unwrap();
        control.emit(TransferEvent::Checkpoint {
            id: TransferId(1),
            checkpoint: checkpoint(),
        });
        m.pump(T0 + 1);
        m.pause(&id).unwrap();
        m.pump(T0 + 2);
        m.use_new_link(&id, "https://example.com/files/a.zip?token=new", T0 + 3)
            .unwrap();
        m.pump(T0 + 4);
        assert!(matches!(
            control.spec(TransferId(2)).resume,
            Some(Resume::NewLink { .. })
        ));
    }

    #[test]
    fn the_login_stays_on_the_same_server() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keychain = MemoryKeychain::default();
        let (mut m, control) = open(&db, &keychain);
        let id = expired(&mut m, &control, with_login());
        m.remember_login(&id).unwrap();
        m.use_new_link(&id, "https://example.com/files/a.zip?token=new", T0 + 3)
            .unwrap();
        m.pump(T0 + 4);
        let again = control.spec(TransferId(2));
        assert_eq!(again.credentials, with_login().credentials);
        assert_eq!(again.headers, with_login().headers);
        assert_eq!(again.referrer, with_login().referrer);
        assert_eq!(keychain.ids(), std::slice::from_ref(&id));
    }

    #[test]
    fn another_server_gets_no_login_and_the_saved_one_is_deleted() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keychain = MemoryKeychain::default();
        let (mut m, control) = open(&db, &keychain);
        let id = expired(&mut m, &control, with_login());
        m.remember_login(&id).unwrap();
        m.use_new_link(&id, "https://mirror.other.net/a.zip", T0 + 3)
            .unwrap();
        m.pump(T0 + 4);
        let again = control.spec(TransferId(2));
        assert_eq!(again.credentials, None);
        assert_eq!(again.headers, Vec::new());
        assert_eq!(again.referrer, None);
        assert!(
            keychain.ids().is_empty(),
            "the old server's login is deleted"
        );
        // Another port is another server too.
        let (mut m, control) = open(&Arc::new(Database::open_in_memory().unwrap()), &keychain);
        let id = expired(&mut m, &control, with_login());
        m.use_new_link(&id, "https://example.com:8443/files/a.zip", T0 + 3)
            .unwrap();
        m.pump(T0 + 4);
        assert_eq!(control.spec(TransferId(2)).credentials, None);
    }

    #[test]
    fn the_new_link_is_checked_as_an_added_one_and_nothing_changes_when_it_is_refused() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (mut m, control) = open(&db, &MemoryKeychain::default());
        let id = expired(&mut m, &control, spec());
        for link in [
            "not a link",
            "https://user:pw@example.com/a.zip",
            "ftp://example.com/a.zip",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "https://example.com/a\nb.zip",
        ] {
            assert_eq!(
                m.use_new_link(&id, link, T0 + 3),
                Err(ErrorCode::InvalidUrl),
                "{link}"
            );
        }
        let long = format!(
            "https://example.com/{}",
            "a".repeat(crate::request::MAX_URL_BYTES)
        );
        assert_eq!(
            m.use_new_link(&id, &long, T0 + 3),
            Err(ErrorCode::InvalidUrl)
        );
        assert_eq!(status(&m, &id), DownloadStatus::Failed, "nothing changed");
        assert_eq!(m.get(&id).unwrap().source_url, OLD);
        assert_eq!(db.checkpoint(&id), Ok(Some(Stored::Known(checkpoint()))));
    }

    #[test]
    fn only_a_failed_or_paused_direct_download_takes_a_new_link() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (mut m, control) = open(&db, &MemoryKeychain::default());
        let running = m.add(DownloadKind::Http, spec(), T0).unwrap();
        control.progress(TransferId(1), 10, Some(4096));
        m.pump(T0 + 1);
        let new = "https://example.com/files/a.zip?token=new";
        assert_eq!(
            m.use_new_link(&running, new, T0 + 2),
            Err(ErrorCode::InvalidState)
        );
        control.complete(TransferId(1));
        m.pump(T0 + 3);
        assert_eq!(
            m.use_new_link(&running, new, T0 + 4),
            Err(ErrorCode::InvalidState)
        );
        assert_eq!(
            m.use_new_link("nope", new, T0 + 4),
            Err(ErrorCode::NotFound)
        );
    }
}
