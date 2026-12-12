//! Retries at the engine (#48): a download that still fails after its own retries is started
//! again, at most `download_retries` times, and its snapshots show Retrying and Stalled. In the
//! app's process only, with short waits; the child process uses the production policy, which
//! the contract doesn't carry (the values become settings in #30).

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use velocity_core::domain::{DownloadStatus, FailureClass};
use velocity_core::transfer::{
    Checkpoint, DirectTransfer, Limits, Resume, TransferEvent, TransferId, TransferSnapshot,
    TransferSpec, CHECKPOINT_FORMAT,
};
use velocity_test_http::{
    seeded_bytes, AnsweringLimit, FirstStatuses, Freeze, Outage, ServerOptions, TestServer, Trickle,
};
use velocity_transfer::engine::InProcessEngine;
use velocity_transfer::retry::RetryPolicy;

const WAIT: Duration = Duration::from_secs(30);

const FAST: RetryPolicy = RetryPolicy {
    first_wait: Duration::from_millis(50),
    max_wait: Duration::from_millis(200),
    first_throttled_wait: Duration::from_millis(100),
    throttled_wait: Duration::from_millis(100),
    max_retry_after: Duration::from_secs(600),
    failures_in_a_row: 5,
    stalled_after: Duration::from_millis(500),
    reset_after: Duration::from_secs(1),
    least_rate_bps: RetryPolicy::DEFAULT.least_rate_bps,
    download_retries: 2,
    first_download_wait: Duration::from_millis(200),
    first_throttled_download_wait: Duration::from_millis(300),
    max_download_wait: Duration::from_secs(15 * 60),
    // Only the counted restarts, unless a test rides an outage out (#317).
    ride_out: Duration::ZERO,
};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("v2-engine-retry-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn part_of(dest: &Path) -> PathBuf {
    let mut p = dest.as_os_str().to_owned();
    p.push(".vdmpart");
    PathBuf::from(p)
}

fn spec(url: String, destination: PathBuf, connections: u32) -> TransferSpec {
    TransferSpec {
        urls: vec![url],
        directory: destination.parent().expect("a folder").to_owned(),
        file_name: destination
            .file_name()
            .map(|n| n.to_string_lossy().into_owned()),
        credentials: None,
        headers: Vec::new(),
        referrer: None,
        user_agent: None,
        checksum: None,
        pieces: None,
        limits: Limits::default(),
        max_connections: connections,
        resume: None,
        require_encryption: false,
        ssh_key: None,
        trust: Default::default(),
    }
}

fn engine(policy: RetryPolicy) -> InProcessEngine {
    InProcessEngine::start_with(policy).expect("the engine starts")
}

/// Every snapshot of `id` until one satisfies `done`.
fn snapshots_until(
    events: &Receiver<TransferEvent>,
    id: TransferId,
    done: impl Fn(&TransferSnapshot) -> bool,
) -> Vec<TransferSnapshot> {
    let deadline = Instant::now() + WAIT;
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let TransferEvent::Changed { snapshot } =
            events.recv_timeout(left).expect("an event in time")
        {
            if snapshot.id == id {
                let stop = done(&snapshot);
                seen.push(snapshot);
                if stop {
                    return seen;
                }
            }
        }
    }
}

fn finished(s: &TransferSnapshot) -> bool {
    matches!(
        s.status,
        DownloadStatus::Completed | DownloadStatus::Failed | DownloadStatus::Removed
    )
}

const LEN: usize = 300_000;

fn serve(options: ServerOptions) -> (TestServer, Vec<u8>) {
    let data = seeded_bytes(LEN, 49);
    (
        TestServer::start(vec![("f.bin".into(), data.clone())], options),
        data,
    )
}

#[test]
fn a_server_that_refused_extra_requests_gets_no_more_from_later_downloads() {
    // proof.ovh.net blocks a client after a few refused requests (#247): once a server has
    // answered 429, the engine remembers how many requests it serves, and the next download from
    // it starts there instead of finding out again (PO decision on #247).
    let data = seeded_bytes(10_000_000, 247);
    let s = TestServer::start(
        vec![("f.bin".into(), data.clone())],
        ServerOptions {
            limit_answering: Some(AnsweringLimit {
                max: 1,
                status: 429,
                retry_after: Some("1".into()),
            }),
            throttle_bytes_per_sec: Some(4_000_000),
            ..ServerOptions::default()
        },
    );
    let dir = Dir::new("remembered");
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let first = dir.0.join("first.bin");
    let id = engine.add(spec(s.url("f.bin"), first.clone(), 8)).unwrap();
    assert_eq!(
        snapshots_until(&events, id, finished).pop().unwrap().status,
        DownloadStatus::Completed
    );
    assert!(std::fs::read(&first).unwrap() == data);
    let refused = s.counters().limited.len();
    assert!(
        refused <= 1,
        "the first download was refused {refused} times"
    );

    let second = dir.0.join("second.bin");
    let id = engine.add(spec(s.url("f.bin"), second.clone(), 8)).unwrap();
    assert_eq!(
        snapshots_until(&events, id, finished).pop().unwrap().status,
        DownloadStatus::Completed
    );
    assert!(std::fs::read(&second).unwrap() == data);
    assert_eq!(
        s.counters().limited.len(),
        refused,
        "the second download was refused"
    );
}

#[test]
fn every_retry_says_why() {
    // The field test saw retries 1 to 9 with no reason (#245): a request's retry inside a start
    // showed Retrying with an empty error, and only a restart of the whole download had one.
    let (s, data) = serve(ServerOptions {
        drop_first: 2,
        ..ServerOptions::default()
    });
    let dir = Dir::new("why");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let id = engine.add(spec(s.url("f.bin"), dest.clone(), 1)).unwrap();
    let seen = snapshots_until(&events, id, finished);
    assert_eq!(seen.last().unwrap().status, DownloadStatus::Completed);
    assert!(std::fs::read(&dest).unwrap() == data);
    let retrying: Vec<_> = seen
        .iter()
        .filter(|s| s.status == DownloadStatus::Retrying)
        .collect();
    assert!(!retrying.is_empty(), "no retry in {seen:?}");
    let mut messages = Vec::new();
    for s in retrying {
        let error = s
            .error
            .as_ref()
            .unwrap_or_else(|| panic!("a retry without a reason: {s:?}"));
        assert_eq!(error.class, FailureClass::Transient);
        if messages.last() != Some(&error.message) {
            messages.push(error.message.clone());
        }
    }
    // Each says which try comes next, of all the download makes: 5 in each of its 3 starts (#245;
    // one running count, PO decision on #597).
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(
        messages[0].ends_with(" Trying again (2 of 15)."),
        "{messages:?}"
    );
    assert!(
        messages[1].ends_with(" Trying again (3 of 15)."),
        "{messages:?}"
    );
}

#[test]
fn one_count_runs_on_across_the_restarts() {
    // #597 (campaign H67): two counters, a start's "Trying again (n of 5)" and the restart's
    // "Retrying automatically (n of 2)", so "2 of 2" was followed by "2 of 5". One count of
    // every try the download makes, across its starts (PO decision).
    let (s, _) = serve(ServerOptions {
        drop_first: 1000,
        ..ServerOptions::default()
    });
    let dir = Dir::new("one-count");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let id = engine.add(spec(s.url("f.bin"), dest.clone(), 1)).unwrap();
    let seen = snapshots_until(&events, id, finished);
    let mut messages: Vec<String> = Vec::new();
    for s in seen.iter().filter(|s| s.status == DownloadStatus::Retrying) {
        let m = s.error.as_ref().expect("a reason").message.clone();
        if messages.last() != Some(&m) {
            messages.push(m);
        }
    }
    let total = FAST.failures_in_a_row * (1 + FAST.download_retries);
    let expected: Vec<String> = (2..=total)
        .map(|n| format!("The connection was interrupted. Trying again ({n} of {total})."))
        .collect();
    assert_eq!(messages, expected);
    assert_eq!(seen.last().unwrap().status, DownloadStatus::Failed);
}

#[test]
fn a_server_that_is_never_reached_is_not_started_again() {
    // A host that didn't resolve was tried 14 times in 30 s: 5 tries in each of 3 starts (#245).
    // A start that never reached the server isn't started again (PO decision on #245): a refused
    // connection is tried 5 times, and the download fails.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let dir = Dir::new("unreachable");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let url = format!("http://127.0.0.1:{port}/f.bin");
    let id = engine.add(spec(url, dest.clone(), 4)).unwrap();
    let seen = snapshots_until(&events, id, finished);
    let last = seen.last().unwrap();
    assert_eq!(last.status, DownloadStatus::Failed);
    let error = last.error.as_ref().expect("an error");
    assert!(error.retryable, "the user may still retry by hand");
    let waits: Vec<_> = seen
        .iter()
        .filter(|s| s.status == DownloadStatus::Retrying)
        .map(|s| (s.retry_at_ms, s.error.as_ref().map(|e| e.message.clone())))
        .collect();
    assert!(
        waits
            .iter()
            // A restart would say the next start's first try: "Trying again (6 of 15)." (#597).
            .all(|(_, why)| !why.as_deref().unwrap_or("").contains("(6 of")),
        "started again: {waits:?}"
    );
    let mut times: Vec<_> = waits.iter().map(|(at, _)| *at).collect();
    times.dedup();
    assert_eq!(
        times.len(),
        FAST.failures_in_a_row as usize - 1,
        "one wait between each of the 5 tries: {waits:?}"
    );
    assert!(!dest.exists() && !part_of(&dest).exists());
}

#[test]
fn a_failed_download_is_started_again_and_finishes() {
    // The first run fails after its 5 tries; the restart gets through.
    let (s, data) = serve(ServerOptions {
        drop_first: FAST.failures_in_a_row,
        ..ServerOptions::default()
    });
    let dir = Dir::new("restart");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let id = engine.add(spec(s.url("f.bin"), dest.clone(), 4)).unwrap();
    let seen = snapshots_until(&events, id, finished);
    assert_eq!(seen.last().unwrap().status, DownloadStatus::Completed);
    assert!(std::fs::read(&dest).unwrap() == data);
    let waiting = seen
        .iter()
        .find(|s| {
            s.status == DownloadStatus::Retrying
                && s.error
                    .as_ref()
                    .is_some_and(|e| e.message.contains("Trying again (6 of 15)."))
        })
        .unwrap_or_else(|| panic!("a restart wait in {seen:?}"));
    assert_eq!(
        waiting.error.as_ref().unwrap().class,
        FailureClass::Transient
    );
    assert_eq!(
        seen.last().unwrap().error,
        None,
        "a finished download has no error"
    );
    assert_eq!(s.counters().gets, u64::from(FAST.failures_in_a_row) + 1);
}

#[test]
fn a_restart_after_a_503_waits_what_retry_after_asks() {
    // #597 (campaign C08): a server answering 503 with `Retry-After: 20` six times was waited for
    // 60 s between the starts, the policy's own wait for a throttling server, though each wait
    // within a start honoured the 20 s.
    let (s, data) = serve(ServerOptions {
        first_statuses: Some(FirstStatuses {
            status: 503,
            count: FAST.failures_in_a_row + 1,
            retry_after: Some("1".into()),
        }),
        ..ServerOptions::default()
    });
    let dir = Dir::new("restart-retry-after");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(RetryPolicy {
        // Far past what the server asks, so the test sees which one the restart waits.
        first_throttled_download_wait: Duration::from_secs(60),
        ..FAST
    });
    let events = engine.subscribe();
    let id = engine.add(spec(s.url("f.bin"), dest.clone(), 1)).unwrap();
    let (retry_at, seen_at, _) = wait_to_retry(&mut engine, &events, id, |s| {
        s.error
            .as_ref()
            .is_some_and(|e| e.message.contains("Trying again (6 of 15)."))
    });
    assert!(
        retry_at <= seen_at + 1_500,
        "the restart waits what the server asked (1 s), not 60 s: {} ms",
        retry_at.saturating_sub(seen_at)
    );
    drop(data);
}

#[test]
fn a_download_that_keeps_failing_fails_after_its_restarts() {
    let (s, _) = serve(ServerOptions {
        drop_first: 1000,
        ..ServerOptions::default()
    });
    let dir = Dir::new("keeps-failing");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let id = engine.add(spec(s.url("f.bin"), dest.clone(), 4)).unwrap();
    let last = snapshots_until(&events, id, finished).pop().unwrap();
    assert_eq!(last.status, DownloadStatus::Failed);
    let error = last.error.expect("an error");
    assert!(
        error.retryable,
        "the user may still retry by hand: {error:?}"
    );
    assert!(
        !error.message.contains("automatically"),
        "{}",
        error.message
    );
    // Three runs (the first and two restarts), each giving up after its 5 tries.
    let runs = 1 + u64::from(FAST.download_retries);
    assert_eq!(s.counters().gets, runs * u64::from(FAST.failures_in_a_row));
    assert!(!dest.exists() && !part_of(&dest).exists());
}

#[test]
fn a_permanent_failure_is_never_started_again() {
    let (s, _) = serve(ServerOptions::default());
    let dir = Dir::new("permanent");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let id = engine.add(spec(s.url("gone.bin"), dest, 4)).unwrap();
    let seen = snapshots_until(&events, id, finished);
    assert_eq!(seen.last().unwrap().status, DownloadStatus::Failed);
    assert!(
        seen.iter().all(|s| s.status != DownloadStatus::Retrying),
        "{seen:?}"
    );
    assert_eq!(s.counters().gets, 1);
}

#[test]
fn cancelling_while_waiting_to_start_again_removes_it() {
    let (s, _) = serve(ServerOptions {
        drop_first: 1000,
        ..ServerOptions::default()
    });
    let dir = Dir::new("cancel-restart");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(RetryPolicy {
        first_download_wait: Duration::from_secs(30),
        ..FAST
    });
    let events = engine.subscribe();
    let id = engine.add(spec(s.url("f.bin"), dest.clone(), 4)).unwrap();
    snapshots_until(&events, id, |s| {
        s.error
            .as_ref()
            .is_some_and(|e| e.message.contains("Trying again (6 of 15)."))
    });
    let asked = Instant::now();
    engine.cancel(id).expect("cancel");
    let last = snapshots_until(&events, id, finished).pop().unwrap();
    assert_eq!(last.status, DownloadStatus::Removed);
    assert!(
        asked.elapsed() < Duration::from_secs(3),
        "{:?}",
        asked.elapsed()
    );
    assert_eq!(s.counters().gets, u64::from(FAST.failures_in_a_row));
    assert!(!part_of(&dest).exists());
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    u64::try_from(since.as_millis()).unwrap()
}

/// The first snapshot showing Retrying with the next attempt's time, then cancels and returns
/// that time, when it was asked for, and the last snapshot.
fn wait_to_retry(
    engine: &mut InProcessEngine,
    events: &Receiver<TransferEvent>,
    id: TransferId,
    is_wait: impl Fn(&TransferSnapshot) -> bool,
) -> (u64, u64, TransferSnapshot) {
    let waiting = snapshots_until(events, id, |s| {
        s.status == DownloadStatus::Retrying && is_wait(s)
    })
    .pop()
    .unwrap();
    let seen_at = now_ms();
    let retry_at = waiting
        .retry_at_ms
        .unwrap_or_else(|| panic!("no retry time in {waiting:?}"));
    engine.cancel(id).expect("cancel");
    let last = snapshots_until(events, id, finished).pop().unwrap();
    (retry_at, seen_at, last)
}

#[test]
fn a_download_waiting_to_start_again_reports_when() {
    // #59: the list counts down to the restart.
    let (s, _) = serve(ServerOptions {
        drop_first: 1000,
        ..ServerOptions::default()
    });
    let dir = Dir::new("restart-time");
    let dest = dir.0.join("out.bin");
    let wait = Duration::from_secs(30);
    let mut engine = engine(RetryPolicy {
        first_download_wait: wait,
        ..FAST
    });
    let events = engine.subscribe();
    let id = engine.add(spec(s.url("f.bin"), dest, 4)).unwrap();
    let (retry_at, seen_at, last) = wait_to_retry(&mut engine, &events, id, |s| {
        s.error
            .as_ref()
            .is_some_and(|e| e.message.contains("Trying again (6 of 15)."))
    });
    let wait_ms = u64::try_from(wait.as_millis()).unwrap();
    assert!(
        retry_at > seen_at && retry_at <= seen_at + wait_ms,
        "retry at {retry_at}, seen at {seen_at}"
    );
    assert_eq!(last.status, DownloadStatus::Removed);
    assert_eq!(last.retry_at_ms, None, "only Retrying has a retry time");
}

#[test]
fn a_request_waiting_to_retry_reports_when() {
    // The first request fails, and its retry waits 20 s.
    let (s, _) = serve(ServerOptions {
        drop_first: 1,
        ..ServerOptions::default()
    });
    let dir = Dir::new("retry-time");
    let dest = dir.0.join("out.bin");
    let wait = Duration::from_secs(20);
    let mut engine = engine(RetryPolicy {
        first_wait: wait,
        max_wait: wait,
        ..FAST
    });
    let events = engine.subscribe();
    let id = engine.add(spec(s.url("f.bin"), dest, 4)).unwrap();
    let (retry_at, seen_at, last) = wait_to_retry(&mut engine, &events, id, |_| true);
    let wait_ms = u64::try_from(wait.as_millis()).unwrap();
    assert!(
        retry_at > seen_at && retry_at <= seen_at + wait_ms,
        "retry at {retry_at}, seen at {seen_at}"
    );
    assert_eq!(last.retry_at_ms, None);
}

#[test]
fn a_stall_shows_in_the_snapshot() {
    let dir = Dir::new("stall");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    // One connection, so a frozen segment stalls the whole download. The engine's probe is
    // 4 MiB, so the file is larger than that, for a later range to freeze.
    let big = seeded_bytes(8 << 20, 50);
    let s = TestServer::start(
        vec![("f.bin".into(), big.clone())],
        ServerOptions {
            freeze_later_range: Some(Freeze {
                after: 16 * 1024,
                hold: Duration::from_secs(20),
            }),
            ..ServerOptions::default()
        },
    );
    let id = engine.add(spec(s.url("f.bin"), dest.clone(), 1)).unwrap();
    let seen = snapshots_until(&events, id, finished);
    assert_eq!(seen.last().unwrap().status, DownloadStatus::Completed);
    assert!(std::fs::read(&dest).unwrap() == big);
    assert!(
        seen.iter().any(|s| s.status == DownloadStatus::Stalled),
        "{:?}",
        seen.iter().map(|s| s.status).collect::<Vec<_>>()
    );
    // #597 (campaign C09): the completed row kept "No data arrived for 30 s, so the connection
    // was reset".
    let errors: Vec<_> = seen.iter().filter_map(|s| s.error.as_ref()).collect();
    assert!(!errors.is_empty(), "the reset said why: {seen:?}");
    let last = seen.last().unwrap();
    assert_eq!(last.error, None, "a completed download has no error");
    assert_eq!(last.retry_at_ms, None);
}

#[test]
fn a_download_completed_after_a_reset_keeps_no_retry_message() {
    // #597 (campaign C09): stalled, reset after 30 s, retried and completed, the row still showed
    // "No data arrived for 30 s, so the connection was reset". Here a request that trickles is
    // reset, says why, and the download completes.
    let dir = Dir::new("reset-then-done");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let big = seeded_bytes(16 << 20, 5971);
    let s = TestServer::start(
        vec![("f.bin".into(), big.clone())],
        ServerOptions {
            trickle_first_later_range: Some(Trickle {
                bytes: 32,
                every: Duration::from_millis(100),
            }),
            ..ServerOptions::default()
        },
    );
    let id = engine.add(spec(s.url("f.bin"), dest.clone(), 1)).unwrap();
    let seen = snapshots_until(&events, id, finished);
    assert!(std::fs::read(&dest).unwrap() == big);
    let reasons: std::collections::BTreeSet<_> = seen
        .iter()
        .filter_map(|s| s.error.as_ref().map(|e| e.message.clone()))
        .collect();
    assert!(!reasons.is_empty(), "the reset said why");
    let last = seen.last().unwrap();
    assert_eq!(last.status, DownloadStatus::Completed);
    assert_eq!(
        last.error, None,
        "a completed download has no error; seen: {reasons:?}"
    );
    assert_eq!(last.retry_at_ms, None);
}

#[test]
fn a_download_that_fails_its_checksum_shows_every_byte_it_has() {
    // #597 (campaign C17): every byte arrived, the checksum didn't match, and the row showed 97.1%
    // of the file.
    let data = seeded_bytes(8 << 20, 5972);
    let s = TestServer::start(
        vec![("f.bin".into(), data.clone())],
        ServerOptions {
            throttle_bytes_per_sec: Some(16 << 20),
            ..ServerOptions::default()
        },
    );
    let dir = Dir::new("checksum-progress");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let id = engine
        .add(TransferSpec {
            checksum: Some(velocity_core::transfer::Checksum {
                algorithm: velocity_core::transfer::HashAlgorithm::Sha256,
                hex: "0".repeat(64),
            }),
            ..spec(s.url("f.bin"), dest.clone(), 4)
        })
        .unwrap();
    let last = snapshots_until(&events, id, finished).pop().unwrap();
    assert_eq!(last.status, DownloadStatus::Failed);
    assert!(
        last.error
            .as_ref()
            .is_some_and(|e| e.message.contains("checksum")),
        "{:?}",
        last.error
    );
    assert_eq!(
        (last.progress.completed_bytes, last.progress.total_bytes),
        (data.len() as u64, Some(data.len() as u64)),
        "every byte arrived"
    );
}

#[test]
fn a_resumed_download_whose_server_is_down_rides_the_outage_out() {
    // #597 (campaign C19): resumed while its server was stopped, a download was tried 11 times in
    // about 35 s, so a server down for a minute would fail it. Its server answered before, so a
    // refused connection is an outage, ridden out as one (#317), not a server never reached
    // (#245); it keeps its bytes (PO decision on #597: keep the 5 minutes).
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let dir = Dir::new("resumed-outage");
    let dest = dir.0.join("out.bin");
    let data = seeded_bytes(1 << 20, 597);
    let kept = 256u64 << 10;
    std::fs::write(part_of(&dest), &data[..kept as usize]).unwrap();
    let url = format!("http://127.0.0.1:{port}/f.bin");
    let checkpoint = Checkpoint {
        format: CHECKPOINT_FORMAT,
        source: Checkpoint::source_of(&url),
        total: data.len() as u64,
        etag: None,
        last_modified: None,
        content_encoding: None,
        durable: vec![(0, kept)],
    };
    let policy = RetryPolicy {
        ride_out: Duration::from_secs(3),
        ..FAST
    };
    let mut engine = engine(policy);
    let events = engine.subscribe();
    let id = engine
        .add(TransferSpec {
            resume: Some(Resume::Checkpoint { checkpoint }),
            ..spec(url, dest.clone(), 4)
        })
        .unwrap();
    let seen = snapshots_until(&events, id, finished);
    let messages: std::collections::BTreeSet<_> = seen
        .iter()
        .filter_map(|s| s.error.as_ref().map(|e| e.message.clone()))
        .collect();
    assert!(
        messages
            .iter()
            .any(|m| m.contains("Retrying automatically for up to 1 minute.")),
        "ridden out past the counted restarts: {messages:?}"
    );
    assert_eq!(seen.last().unwrap().status, DownloadStatus::Failed);
    assert_eq!(
        std::fs::metadata(part_of(&dest)).map(|m| m.len()).ok(),
        Some(kept),
        "its bytes are kept to resume from"
    );
}

#[test]
fn a_download_resumed_from_a_checkpoint_never_shows_less_than_it_resumed() {
    // #257: after a crash the app resumes from the saved checkpoint, and the engine's first
    // snapshot said "0 B of unknown size", which replaced the progress the app had saved.
    let dir = Dir::new("resumed-progress");
    let dest = dir.0.join("out.bin");
    let data = seeded_bytes(8 << 20, 257);
    let kept = 3u64 << 20;
    std::fs::write(part_of(&dest), &data[..kept as usize]).unwrap();
    let s = TestServer::start(
        vec![("f.bin".into(), data.clone())],
        ServerOptions::default(),
    );
    let url = s.url("f.bin");
    let checkpoint = Checkpoint {
        format: CHECKPOINT_FORMAT,
        source: Checkpoint::source_of(&url),
        total: data.len() as u64,
        etag: None,
        last_modified: None,
        content_encoding: None,
        durable: vec![(0, kept)],
    };
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let id = engine
        .add(TransferSpec {
            resume: Some(Resume::Checkpoint { checkpoint }),
            ..spec(url, dest.clone(), 4)
        })
        .unwrap();
    let seen = snapshots_until(&events, id, finished);
    assert_eq!(seen.last().unwrap().status, DownloadStatus::Completed);
    assert!(std::fs::read(&dest).unwrap() == data);
    for s in &seen {
        assert!(
            s.progress.completed_bytes >= kept && s.progress.total_bytes == Some(data.len() as u64),
            "{:?}: {} of {:?} bytes, resumed from {kept} of {}",
            s.status,
            s.progress.completed_bytes,
            s.progress.total_bytes,
            data.len()
        );
        assert_eq!(s.started_over, None, "nothing was dropped");
    }
}

#[test]
fn a_download_that_drops_its_bytes_says_why_in_its_snapshot() {
    // #257: a resume whose checkpoint can't be used starts again, and says so.
    let dir = Dir::new("says-why");
    let dest = dir.0.join("out.bin");
    let data = seeded_bytes(2 << 20, 2570);
    std::fs::write(part_of(&dest), &data[..1 << 20]).unwrap();
    let s = TestServer::start(
        vec![("f.bin".into(), data.clone())],
        ServerOptions::default(),
    );
    let url = s.url("f.bin");
    let checkpoint = Checkpoint {
        // Another format's: it can't be trusted.
        format: CHECKPOINT_FORMAT + 1,
        source: Checkpoint::source_of(&url),
        total: data.len() as u64,
        etag: None,
        last_modified: None,
        content_encoding: None,
        durable: vec![(0, 1 << 20)],
    };
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let id = engine
        .add(TransferSpec {
            resume: Some(Resume::Checkpoint { checkpoint }),
            ..spec(url, dest.clone(), 2)
        })
        .unwrap();
    let seen = snapshots_until(&events, id, finished);
    let last = seen.last().unwrap();
    assert_eq!(last.status, DownloadStatus::Completed);
    assert!(std::fs::read(&dest).unwrap() == data);
    assert_eq!(
        last.started_over.as_deref(),
        Some("The saved progress couldn't be used, so the download started again.")
    );
}

#[test]
fn a_retry_never_takes_progress_back() {
    // The field test saw 8.5 % become "0 B of unknown size" while a download retried (#245). A
    // range that freezes is reset and retried; the bytes already written stay counted.
    let dir = Dir::new("no-step-back");
    let dest = dir.0.join("out.bin");
    let mut engine = engine(FAST);
    let events = engine.subscribe();
    let big = seeded_bytes(8 << 20, 245);
    let s = TestServer::start(
        vec![("f.bin".into(), big.clone())],
        ServerOptions {
            freeze_later_range: Some(Freeze {
                after: 16 * 1024,
                hold: Duration::from_secs(20),
            }),
            ..ServerOptions::default()
        },
    );
    let id = engine.add(spec(s.url("f.bin"), dest.clone(), 2)).unwrap();
    let seen = snapshots_until(&events, id, finished);
    assert_eq!(seen.last().unwrap().status, DownloadStatus::Completed);
    assert!(std::fs::read(&dest).unwrap() == big);
    assert!(s.counters().frozen, "the range froze, so it was retried");
    let bytes: Vec<u64> = seen.iter().map(|s| s.progress.completed_bytes).collect();
    assert!(
        bytes.windows(2).all(|w| w[0] <= w[1]),
        "progress went back: {bytes:?}"
    );
}

/// Enough dropped requests that the restart, resumed from the checkpoint, fails too without a
/// byte, and the second restart gets through (#317: the bytes went when an attempt that resumed
/// failed before a checkpoint of its own).
const TWO_RESTARTS: u32 = 2 * FAST.failures_in_a_row;

/// A download that checkpointed, then lost the network for `drops` requests,
/// into `dest`, or into its folder with the name left to the server when `named` is false.
fn through_an_outage(
    dest: &Path,
    named: bool,
    policy: RetryPolicy,
    drops: u32,
) -> (Vec<TransferSnapshot>, TestServer, Vec<u8>) {
    let data = seeded_bytes(8 << 20, 317);
    let s = TestServer::start(
        vec![("f.bin".into(), data.clone())],
        ServerOptions {
            // 3 s at 1 MiB/s: past the engine's 2 s checkpoint cadence before the cut.
            throttle_bytes_per_sec: Some(1 << 20),
            outage: Some(Outage {
                after: 3 << 20,
                drops,
            }),
            ..ServerOptions::default()
        },
    );
    let mut engine = engine(policy);
    let events = engine.subscribe();
    let mut spec = spec(s.url("f.bin"), dest.to_owned(), 1);
    if !named {
        spec.file_name = None;
    }
    let id = engine.add(spec).unwrap();
    let seen = snapshots_until(&events, id, finished);
    (seen, s, data)
}

fn assert_kept_its_bytes(seen: &[TransferSnapshot], s: &TestServer, restart: &str) {
    assert!(s.counters().outage_began, "the outage happened");
    assert!(
        seen.iter().any(|s| s
            .error
            .as_ref()
            .is_some_and(|e| e.message.contains(restart))),
        "the engine restarted it ({restart}): {:?}, {} GETs",
        seen.iter()
            .filter_map(|s| s.error.as_ref().map(|e| e.message.clone()))
            .collect::<std::collections::BTreeSet<_>>(),
        s.counters().gets
    );
    assert_eq!(seen.last().unwrap().status, DownloadStatus::Completed);
    for snapshot in seen {
        assert_eq!(snapshot.started_over, None, "nothing was dropped");
    }
    let last = s.counters().ranges.last().cloned().flatten();
    assert!(
        last.as_deref().is_some_and(|r| !r.starts_with("bytes=0-")),
        "the restart resumed past byte 0: {:?}",
        s.counters().ranges
    );
}

#[test]
fn a_restart_after_an_outage_resumes_from_its_checkpoint() {
    // #317: a minute without network made the field test's download lose its part file and
    // start again from 0.
    let dir = Dir::new("outage-named");
    let dest = dir.0.join("out.bin");
    let (seen, s, data) = through_an_outage(&dest, true, FAST, TWO_RESTARTS);
    assert_kept_its_bytes(&seen, &s, "Trying again (11 of 15).");
    assert!(std::fs::read(&dest).unwrap() == data);
}

#[test]
fn a_restart_after_an_outage_resumes_from_its_checkpoint_when_the_server_named_the_file() {
    // #317: the app adds a link without a name, so the server's answer names the file.
    let dir = Dir::new("outage-unnamed");
    let dest = dir.0.join("f.bin");
    let (seen, s, data) = through_an_outage(&dest, false, FAST, TWO_RESTARTS);
    assert_kept_its_bytes(&seen, &s, "Trying again (11 of 15).");
    assert!(std::fs::read(&dest).unwrap() == data);
}

#[test]
fn an_outage_longer_than_the_counted_restarts_is_ridden_out() {
    // #317 (PO decision): a download keeps trying through about 5 minutes without network, past
    // its 2 counted restarts, and keeps its bytes.
    let dir = Dir::new("outage-ridden-out");
    let dest = dir.0.join("out.bin");
    let policy = RetryPolicy {
        ride_out: Duration::from_secs(20),
        ..FAST
    };
    let (seen, s, data) = through_an_outage(&dest, true, policy, 4 * FAST.failures_in_a_row);
    assert_kept_its_bytes(&seen, &s, "Retrying automatically for up to 1 minute.");
    assert!(std::fs::read(&dest).unwrap() == data);
}
