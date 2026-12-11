//! Retries, waits and stalls (#48) against the local test server: real libcurl, real sockets, real
//! files. The acceptance fixtures of #48, and report section 5.4's politeness and stall rows.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use velocity_core::domain::{DownloadStatus, FailureClass};
use velocity_core::transfer::TransferNote;
use velocity_curl::{CurlLoop, Libcurl, LoopOptions, RateLimit};
use velocity_test_http::{
    seeded_bytes, AnsweringLimit, FirstStatuses, Freeze, RequestPace, ServerOptions, TestServer,
    Trickle,
};
use velocity_transfer::download::{
    download_with, Cadence, Control, DiskOptions, DownloadError, DownloadOptions, DownloadReport,
    Mode,
};
use velocity_transfer::retry::RetryPolicy;
use velocity_transfer::scheduler::Sizes;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("v2-retries-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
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

fn curl_loop() -> CurlLoop {
    CurlLoop::start(
        &Libcurl::start().expect("libcurl starts"),
        LoopOptions::default(),
    )
    .expect("the loop starts")
}

/// Short waits, so the tests take seconds; `Retry-After` is honoured in full, as in production.
const FAST: RetryPolicy = RetryPolicy {
    first_wait: Duration::from_millis(100),
    max_wait: Duration::from_millis(800),
    throttled_wait: Duration::from_millis(200),
    max_retry_after: Duration::from_secs(600),
    failures_in_a_row: 5,
    stalled_after: Duration::from_millis(500),
    reset_after: Duration::from_secs(1),
    ..RetryPolicy::DEFAULT
};

const OPTIONS: DownloadOptions = DownloadOptions {
    disk: DiskOptions::DEFAULT,
    connections: 4,
    probe_bytes: 64 * 1024,
    leases: Sizes::DEFAULT,
    checkpoints: Cadence::DEFAULT,
    retry: FAST,
    adaptive: None,
};

const LEN: usize = 1_000_000;

fn serve(options: ServerOptions) -> (TestServer, Vec<u8>) {
    let data = seeded_bytes(LEN, 48);
    (
        TestServer::start(vec![("f.bin".into(), data.clone())], options),
        data,
    )
}

/// A control that records every status the download reports.
fn recording() -> (Control, Arc<Mutex<Vec<DownloadStatus>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = Arc::clone(&seen);
    let control =
        Control::default().with_status(move |status, _, _| s.lock().unwrap().push(status));
    (control, seen)
}

/// A control that records every note the download makes for the log (#604).
fn noting() -> (Control, Arc<Mutex<Vec<TransferNote>>>) {
    let notes = Arc::new(Mutex::new(Vec::new()));
    let n = Arc::clone(&notes);
    let control = Control::default().with_notes(move |note| n.lock().unwrap().push(note));
    (control, notes)
}

/// The host and port of `url`, as notes name a server.
fn host_of(url: &str) -> String {
    url.split("://")
        .nth(1)
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_owned()
}

fn run(
    url: &str,
    dest: &Path,
    options: DownloadOptions,
    control: &Control,
) -> Result<DownloadReport, DownloadError> {
    download_with(&curl_loop(), url, dest, options, control)
}

#[test]
fn a_429_with_retry_after_5_gets_no_request_before_5_s() {
    let (s, data) = serve(ServerOptions {
        first_statuses: Some(FirstStatuses {
            status: 429,
            count: 1,
            retry_after: Some("5".into()),
        }),
        ..ServerOptions::default()
    });
    let dir = Dir::new("retry-after");
    let dest = dir.file("out.bin");
    let (control, seen) = recording();
    run(&s.url("f.bin"), &dest, OPTIONS, &control).expect("the download succeeds after the wait");
    assert!(std::fs::read(&dest).unwrap() == data);
    let times = s.counters().request_times;
    let waited = times[1] - times[0];
    assert!(
        waited >= Duration::from_secs(5),
        "the retry came after {waited:?}"
    );
    // A wait of 30 s or less for a throttling server stays Downloading (#247, PO decision); it
    // showed Retrying before.
    assert!(
        !seen.lock().unwrap().contains(&DownloadStatus::Retrying),
        "{:?}",
        seen.lock().unwrap()
    );
}

#[test]
fn a_server_that_rate_limits_extra_requests_gets_no_new_ones_until_its_wait_is_over() {
    // proof.ovh.net answers 429 to range requests beyond the ones it is serving (#247). The
    // download keeps the request that works and finishes, instead of asking again and again.
    let (s, data) = serve(ServerOptions {
        limit_answering: Some(AnsweringLimit {
            max: 1,
            status: 429,
            retry_after: Some("1".into()),
        }),
        throttle_bytes_per_sec: Some(400_000),
        ..ServerOptions::default()
    });
    let dir = Dir::new("rate-limited");
    let dest = dir.file("out.bin");
    run(&s.url("f.bin"), &dest, OPTIONS, &Control::default())
        .expect("the download finishes on the request the server allows");
    assert!(std::fs::read(&dest).unwrap() == data);
    let limited = s.counters().limited;
    // The requests already sent when the first 429 came are refused too; after that, nothing more
    // goes to the server than it serves until the second it asked for has passed.
    // None at all, or one at the opening step (PO decision on #247).
    let Some(&first) = limited.first() else {
        return;
    };
    let later: Vec<_> = limited
        .iter()
        .map(|t| *t - first)
        .filter(|d| *d > Duration::from_millis(300))
        .collect();
    assert!(
        later.iter().all(|d| *d >= Duration::from_secs(1)),
        "429s at {:?} after the first",
        limited.iter().map(|t| *t - first).collect::<Vec<_>>()
    );
    assert!(limited.len() <= 1, "{} requests refused", limited.len());
}

#[test]
fn a_429_on_one_connection_leaves_the_rest_to_the_connection_that_works() {
    // #590 (campaign F06): a second connection was refused with 429 and `Retry-After`; the
    // download then stood still for the whole wait once the first connection's request ended,
    // though that connection worked. The refused request's bytes go to the one that works.
    let (s, data) = serve(ServerOptions {
        limit_answering: Some(AnsweringLimit {
            max: 1,
            status: 429,
            retry_after: Some("30".into()),
        }),
        throttle_bytes_per_sec: Some(1_000_000),
        ..ServerOptions::default()
    });
    let dir = Dir::new("one-429");
    let dest = dir.file("out.bin");
    let started = Instant::now();
    run(&s.url("f.bin"), &dest, OPTIONS, &Control::default())
        .expect("the download finishes on the connection the server allows");
    assert!(std::fs::read(&dest).unwrap() == data);
    assert!(
        !s.counters().limited.is_empty(),
        "the server did refuse one"
    );
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "no wait for the refused connection: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_reset_storm_backs_off_within_its_bounds_and_recovers() {
    let (s, data) = serve(ServerOptions {
        drop_first: 3,
        ..ServerOptions::default()
    });
    let dir = Dir::new("storm");
    let dest = dir.file("out.bin");
    run(&s.url("f.bin"), &dest, OPTIONS, &Control::default()).expect("the download recovers");
    assert!(std::fs::read(&dest).unwrap() == data);
    let c = s.counters();
    assert_eq!(c.dropped, 3);
    // Each retry waits at most its doubling bound (plus scheduling slack); full jitter may make
    // it shorter, which the policy's unit tests cover.
    for (i, gap) in c.request_times.windows(2).take(3).enumerate() {
        let bound = (FAST.first_wait * 2u32.pow(i as u32)).min(FAST.max_wait);
        let gap = gap[1] - gap[0];
        assert!(
            gap <= bound + Duration::from_millis(500),
            "retry {}: {gap:?}",
            i + 1
        );
    }
}

#[test]
fn a_reset_storm_that_does_not_end_fails_after_five_tries() {
    let (s, _) = serve(ServerOptions {
        drop_first: 1000,
        ..ServerOptions::default()
    });
    let dir = Dir::new("endless-storm");
    let dest = dir.file("out.bin");
    match run(&s.url("f.bin"), &dest, OPTIONS, &Control::default()) {
        Err(DownloadError::Transfer(e)) => {
            assert_eq!(e.class, FailureClass::Transient, "{e:?}");
            assert!(e.message.contains("interrupted"), "{}", e.message);
        }
        other => panic!("expected a transient failure, got {other:?}"),
    }
    assert_eq!(s.counters().gets, u64::from(FAST.failures_in_a_row));
    assert!(!dest.exists() && !part_of(&dest).exists());
}

#[test]
fn a_slow_but_healthy_server_is_never_reset() {
    // Report 5.4: 20 KiB/s, slow but steady. The server sends a 16 KiB piece every 0.8 s, so the
    // reset limit here (3 s) is well above the gaps; production waits 30 s.
    let small = seeded_bytes(80 * 1024, 48);
    let s = TestServer::start(
        vec![("f.bin".into(), small.clone())],
        ServerOptions {
            throttle_bytes_per_sec: Some(20 * 1024),
            ..ServerOptions::default()
        },
    );
    let dir = Dir::new("slow");
    let dest = dir.file("out.bin");
    let (control, seen) = recording();
    let options = DownloadOptions {
        probe_bytes: 1 << 20,
        retry: RetryPolicy {
            stalled_after: Duration::from_secs(2),
            reset_after: Duration::from_secs(3),
            ..FAST
        },
        ..OPTIONS
    };
    let report = run(&s.url("f.bin"), &dest, options, &control).expect("the download succeeds");
    assert!(std::fs::read(&dest).unwrap() == small);
    assert_eq!(s.counters().gets, 1, "one request, never reset");
    assert_eq!(report.wasted_bytes, 0);
    assert!(
        !seen.lock().unwrap().contains(&DownloadStatus::Stalled),
        "{:?}",
        seen.lock().unwrap()
    );
}

#[test]
fn a_frozen_connection_shows_stalled_then_is_reset_and_retried() {
    // Report 5.4: a frozen socket is reset (30 s in production; 1 s here), and its lease is
    // fetched again. A stall isn't a sign that ranges fail, so the download keeps its ranges.
    let (s, data) = serve(ServerOptions {
        freeze_later_range: Some(Freeze {
            after: 16 * 1024,
            hold: Duration::from_secs(20),
        }),
        ..ServerOptions::default()
    });
    let dir = Dir::new("frozen");
    let dest = dir.file("out.bin");
    let (control, seen) = recording();
    let options = DownloadOptions {
        connections: 1,
        ..OPTIONS
    };
    let started = Instant::now();
    let report = run(&s.url("f.bin"), &dest, options, &control).expect("the download recovers");
    assert!(std::fs::read(&dest).unwrap() == data);
    assert!(s.counters().frozen);
    assert_eq!(report.mode, Mode::Ranges);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    let seen = seen.lock().unwrap();
    let stalled = seen.iter().position(|s| *s == DownloadStatus::Stalled);
    let again = seen.iter().rposition(|s| *s == DownloadStatus::Downloading);
    assert!(
        matches!((stalled, again), (Some(a), Some(b)) if a < b),
        "Stalled, then Downloading again: {seen:?}"
    );
}

#[test]
fn a_connection_that_goes_silent_while_the_others_finish_shows_stalled_then_is_reset() {
    // #257: one of several connections stops sending while the rest finish their leases. Once
    // only the silent one is left, the download shows No data received (Stalled), and the request
    // is reset and fetched again; it never sits as Downloading at 0 B/s.
    let (s, data) = serve(ServerOptions {
        freeze_later_range: Some(Freeze {
            after: 16 * 1024,
            hold: Duration::from_secs(20),
        }),
        ..ServerOptions::default()
    });
    let dir = Dir::new("one-silent");
    let dest = dir.file("out.bin");
    let (control, seen) = recording();
    let options = DownloadOptions {
        connections: 4,
        ..OPTIONS
    };
    let started = Instant::now();
    let report = run(&s.url("f.bin"), &dest, options, &control).expect("the download recovers");
    assert!(std::fs::read(&dest).unwrap() == data);
    assert!(s.counters().frozen);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(report.fetches >= 3, "the frozen lease was fetched again");
    let seen = seen.lock().unwrap();
    let stalled = seen.iter().position(|s| *s == DownloadStatus::Stalled);
    let again = seen.iter().rposition(|s| *s == DownloadStatus::Downloading);
    assert!(
        matches!((stalled, again), (Some(a), Some(b)) if a < b),
        "Stalled, then Downloading again: {seen:?}"
    );
}

/// Runs the download on a thread of its own, and fails the test if it isn't done within `limit`:
/// a request that is never reset would otherwise hold the test for hours.
fn run_within(
    limit: Duration,
    url: String,
    dest: PathBuf,
    options: DownloadOptions,
    control: Control,
) -> Result<DownloadReport, DownloadError> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(run(&url, &dest, options, &control));
    });
    rx.recv_timeout(limit)
        .unwrap_or_else(|_| panic!("the download was still running after {limit:?}"))
}

#[test]
fn a_trickling_connection_shows_stalled_then_is_reset_and_retried() {
    // #292: 32 bytes every 100 ms is never silent for FAST's 500 ms, but at about 320 B/s it is
    // below the 1 KiB/s a request must keep up. It shows No data received (Stalled), is reset after
    // 1 s, and its lease is fetched again.
    let (s, data) = serve(ServerOptions {
        trickle_first_later_range: Some(Trickle {
            bytes: 32,
            every: Duration::from_millis(100),
        }),
        ..ServerOptions::default()
    });
    let dir = Dir::new("trickle");
    let dest = dir.file("out.bin");
    let (control, seen) = recording();
    let options = DownloadOptions {
        connections: 1,
        ..OPTIONS
    };
    let report = run_within(
        Duration::from_secs(20),
        s.url("f.bin"),
        dest.clone(),
        options,
        control,
    )
    .expect("the download recovers");
    assert!(std::fs::read(&dest).unwrap() == data);
    assert!(s.counters().trickled);
    assert_eq!(report.mode, Mode::Ranges);
    let seen = seen.lock().unwrap();
    let stalled = seen.iter().position(|s| *s == DownloadStatus::Stalled);
    let again = seen.iter().rposition(|s| *s == DownloadStatus::Downloading);
    assert!(
        matches!((stalled, again), (Some(a), Some(b)) if a < b),
        "Stalled, then Downloading again: {seen:?}"
    );
}

#[test]
fn a_download_held_back_by_a_speed_limit_is_never_reset_for_being_slow() {
    // #292: slow because the user limited it, not because of the server. Here every request is
    // below the floor (set at 10 MiB/s), and none is reset or shown as Stalled.
    let small = seeded_bytes(256 * 1024, 292);
    let s = TestServer::start(
        vec![("f.bin".into(), small.clone())],
        ServerOptions::default(),
    );
    let dir = Dir::new("limited");
    let dest = dir.file("out.bin");
    let (control, seen) = recording();
    let control = control.with_limits(vec![RateLimit::new(Some(64 * 1024))]);
    // The stall times are 2 s and 3 s, as for the slow server above: the limiter may hold a
    // request for about a second while the others take their turn, and with FAST's 0.5 s that
    // silence alone showed Stalled on a CI runner. Silence isn't what this tests; the floor is.
    let options = DownloadOptions {
        retry: RetryPolicy {
            least_rate_bps: 10 << 20,
            stalled_after: Duration::from_secs(2),
            reset_after: Duration::from_secs(3),
            ..FAST
        },
        ..OPTIONS
    };
    let report = run_within(
        Duration::from_secs(20),
        s.url("f.bin"),
        dest.clone(),
        options,
        control,
    )
    .expect("the download succeeds");
    assert!(std::fs::read(&dest).unwrap() == small);
    assert_eq!(s.counters().gets, u64::from(report.fetches), "none reset");
    assert!(
        !seen.lock().unwrap().contains(&DownloadStatus::Stalled),
        "{:?}",
        seen.lock().unwrap()
    );
}

#[test]
fn a_host_that_does_not_resolve_fails_as_transient() {
    let dir = Dir::new("dns");
    let dest = dir.file("out.bin");
    let options = DownloadOptions {
        retry: RetryPolicy {
            failures_in_a_row: 2,
            // The engine's own stall times, not FAST's 1 s: a name lookup counts as silence, and
            // on a loaded or WSL machine it can take longer than 1 s (a lookup took 2.2 s there).
            // With 1 s, the request was reset before the lookup failed (#46).
            stalled_after: RetryPolicy::DEFAULT.stalled_after,
            reset_after: RetryPolicy::DEFAULT.reset_after,
            ..FAST
        },
        ..OPTIONS
    };
    match run(
        "http://velocity-v2-test.invalid/f.bin",
        &dest,
        options,
        &Control::default(),
    ) {
        // It never reached the server, so the engine won't start it again (PO decision on #245).
        Err(DownloadError::Unreachable(e)) => {
            assert_eq!(e.class, FailureClass::Transient, "{e:?}");
            assert!(e.retryable);
            assert!(e.message.contains("could not be resolved"), "{}", e.message);
            // #609: with a route out, the name doesn't exist, and the download won't wait for the
            // network; without one, or when the route can't be read, it waits.
            let route_out = velocity_core::adapters::has_default_route().unwrap_or(false);
            assert_eq!(e.no_network, !route_out, "route out: {route_out}");
        }
        other => panic!("expected a transient failure, got {other:?}"),
    }
    assert!(!part_of(&dest).exists());
}

/// #587: a server that refuses the connection was reached, so the network works. The download
/// fails after its retries; it isn't marked as no network, which would make it wait forever.
#[test]
fn a_refused_connection_fails_without_being_marked_as_no_network() {
    // A port nobody listens on: bound, then let go.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let dir = Dir::new("refused");
    let dest = dir.file("out.bin");
    let options = DownloadOptions {
        retry: RetryPolicy {
            failures_in_a_row: 2,
            ..FAST
        },
        ..OPTIONS
    };
    match run(
        &format!("http://127.0.0.1:{port}/f.bin"),
        &dest,
        options,
        &Control::default(),
    ) {
        Err(DownloadError::Unreachable(e)) => {
            assert!(
                !e.no_network,
                "a refused connection isn't no network: {e:?}"
            );
            assert_eq!(e.class, FailureClass::Transient, "{e:?}");
        }
        other => panic!("expected an unreachable server, got {other:?}"),
    }
    assert!(!part_of(&dest).exists());
}

#[test]
fn a_404_is_permanent_with_its_message_and_never_retried() {
    let (s, _) = serve(ServerOptions::default());
    let dir = Dir::new("404");
    let dest = dir.file("out.bin");
    match run(&s.url("missing.bin"), &dest, OPTIONS, &Control::default()) {
        Err(DownloadError::Transfer(e)) => {
            assert_eq!(
                (e.class, e.http_status),
                (FailureClass::Permanent, Some(404))
            );
            assert!(!e.retryable);
            assert!(e.message.contains("not found"), "{}", e.message);
        }
        other => panic!("expected a permanent failure, got {other:?}"),
    }
    assert_eq!(s.counters().gets, 1);
    assert!(!part_of(&dest).exists());
}

#[test]
fn cancelling_during_a_retry_wait_ends_at_once() {
    let (s, _) = serve(ServerOptions {
        first_statuses: Some(FirstStatuses {
            status: 503,
            count: 1,
            retry_after: Some("30".into()),
        }),
        ..ServerOptions::default()
    });
    let dir = Dir::new("cancel-wait");
    let dest = dir.file("out.bin");
    let control = Control::default();
    let url = s.url("f.bin");
    let started = Instant::now();
    let result = std::thread::scope(|scope| {
        let download = scope.spawn(|| run(&url, &dest, OPTIONS, &control));
        std::thread::sleep(Duration::from_millis(500));
        control.cancel();
        download.join().unwrap()
    });
    assert!(
        matches!(result, Err(DownloadError::Cancelled)),
        "{result:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(s.counters().gets, 1, "no request after the cancel");
    assert!(!part_of(&dest).exists());
}

#[test]
fn after_a_429_for_asking_too_often_the_rest_comes_in_one_request() {
    // #247: proof.ovh.net answers 429 to a request that comes too soon after the last one. Each
    // 32 MiB lease was a request of its own, so every second one was refused, and after about 20
    // the server stopped accepting this computer. After the first 429 the rest is asked for once.
    let data = seeded_bytes(8 << 20, 247);
    let s = TestServer::start(
        vec![("f.bin".into(), data.clone())],
        ServerOptions {
            request_pace: Some(RequestPace {
                min_gap: Duration::from_secs(1),
            }),
            ..ServerOptions::default()
        },
    );
    let dir = Dir::new("request-pace");
    let dest = dir.file("out.bin");
    let options = DownloadOptions {
        connections: 1,
        leases: Sizes {
            max_lease: 1 << 20,
            ..Sizes::DEFAULT
        },
        retry: RetryPolicy {
            // Past the server's gap, so each wait is long enough.
            throttled_wait: Duration::from_millis(1100),
            ..FAST
        },
        ..OPTIONS
    };
    run(&s.url("f.bin"), &dest, options, &Control::default()).expect("it completes");
    assert!(std::fs::read(&dest).unwrap() == data);
    let c = s.counters();
    assert_eq!(
        c.limited.len(),
        1,
        "one 429, then one request for the rest: {:?}",
        c.ranges
    );
}

#[test]
fn a_server_known_to_throttle_is_asked_once_from_the_start() {
    // #247: the engine remembers a server that throttled; a later download from it starts by
    // asking once for the rest, so the server never has to refuse it.
    let data = seeded_bytes(8 << 20, 2470);
    let s = TestServer::start(
        vec![("f.bin".into(), data.clone())],
        ServerOptions {
            request_pace: Some(RequestPace {
                min_gap: Duration::from_secs(1),
            }),
            ..ServerOptions::default()
        },
    );
    let dir = Dir::new("known-throttler");
    let dest = dir.file("out.bin");
    let options = DownloadOptions {
        connections: 1,
        leases: Sizes {
            max_lease: 1 << 20,
            ..Sizes::DEFAULT
        },
        retry: RetryPolicy {
            throttled_wait: Duration::from_millis(1100),
            ..FAST
        },
        ..OPTIONS
    };
    let control = Control::default().with_throttled_to(Some(1));
    run(&s.url("f.bin"), &dest, options, &control).expect("it completes");
    assert!(std::fs::read(&dest).unwrap() == data);
    let c = s.counters();
    assert!(
        c.limited.len() <= 1,
        "asked once after the probe: {:?}",
        c.ranges
    );
}

#[test]
fn a_short_wait_for_a_throttling_server_isnt_shown_as_retrying() {
    // #247 (PO decision): a 429 that Apollo Download Manager handles within 30 s keeps the download Downloading,
    // with no error to read; only a longer wait shows.
    let data = seeded_bytes(4 << 20, 2471);
    let s = TestServer::start(
        vec![("f.bin".into(), data.clone())],
        ServerOptions {
            request_pace: Some(RequestPace {
                min_gap: Duration::from_secs(1),
            }),
            ..ServerOptions::default()
        },
    );
    let dir = Dir::new("quiet-throttle");
    let dest = dir.file("out.bin");
    let options = DownloadOptions {
        connections: 1,
        retry: RetryPolicy {
            throttled_wait: Duration::from_millis(1100),
            ..FAST
        },
        ..OPTIONS
    };
    let (control, seen) = recording();
    run(&s.url("f.bin"), &dest, options, &control).expect("it completes");
    assert!(std::fs::read(&dest).unwrap() == data);
    assert_eq!(s.counters().limited.len(), 1, "the server did throttle it");
    let seen = seen.lock().unwrap().clone();
    assert!(
        !seen.contains(&DownloadStatus::Retrying),
        "a 1 s wait for a throttling server isn't shown: {seen:?}"
    );
}

#[test]
fn a_short_wait_for_a_throttling_server_and_the_http_version_are_noted_for_the_log() {
    // #604 (PO decision): the row keeps showing Downloading, and the log says it waited, and
    // which HTTP version the server answered with.
    let (s, data) = serve(ServerOptions {
        first_statuses: Some(FirstStatuses {
            status: 429,
            count: 1,
            retry_after: Some("2".into()),
        }),
        ..ServerOptions::default()
    });
    let dir = Dir::new("noted-wait");
    let dest = dir.file("out.bin");
    let (control, notes) = noting();
    let url = s.url("f.bin");
    run(&url, &dest, OPTIONS, &control).expect("it completes");
    assert!(std::fs::read(&dest).unwrap() == data);
    let notes = notes.lock().unwrap().clone();
    let host = host_of(&url);
    assert_eq!(
        notes
            .iter()
            .filter(|n| matches!(n, TransferNote::QuietWait { .. }))
            .collect::<Vec<_>>(),
        [&TransferNote::QuietWait {
            host: host.clone(),
            wait_secs: 2
        }],
        "{notes:?}"
    );
    assert_eq!(
        notes
            .iter()
            .filter(|n| matches!(n, TransferNote::Protocol { .. }))
            .collect::<Vec<_>>(),
        [&TransferNote::Protocol { host, http2: false }],
        "once a run: {notes:?}"
    );
}

#[test]
fn a_429_on_one_connection_is_noted_as_fewer_connections() {
    // #604: the #590 case leaves no status to read; the log says the server asked to slow down.
    let (s, _) = serve(ServerOptions {
        limit_answering: Some(AnsweringLimit {
            max: 1,
            status: 429,
            retry_after: Some("30".into()),
        }),
        throttle_bytes_per_sec: Some(1_000_000),
        ..ServerOptions::default()
    });
    let dir = Dir::new("noted-fewer");
    let (control, notes) = noting();
    let url = s.url("f.bin");
    run(&url, &dir.file("out.bin"), OPTIONS, &control).expect("it completes");
    let notes = notes.lock().unwrap().clone();
    assert!(
        notes.contains(&TransferNote::FewerConnections {
            host: host_of(&url),
            connections: 1
        }),
        "{notes:?}"
    );
}

#[test]
fn a_request_retried_while_the_others_go_on_is_noted_for_the_log() {
    // #604: one connection goes silent and is reset while the others still bring bytes, so the
    // download never shows Retrying; the log says the request was tried again, and why.
    let (s, data) = serve(ServerOptions {
        freeze_later_range: Some(Freeze {
            after: 16 * 1024,
            hold: Duration::from_secs(20),
        }),
        throttle_bytes_per_sec: Some(100_000),
        ..ServerOptions::default()
    });
    let dir = Dir::new("noted-retry");
    let dest = dir.file("out.bin");
    let (control, notes) = noting();
    let url = s.url("f.bin");
    run(&url, &dest, OPTIONS, &control).expect("it completes");
    assert!(std::fs::read(&dest).unwrap() == data);
    let notes = notes.lock().unwrap().clone();
    assert!(
        notes.iter().any(|n| matches!(
            n,
            TransferNote::RequestRetry { host, message, .. }
                if *host == host_of(&url) && !message.is_empty()
        )),
        "{notes:?}"
    );
}
