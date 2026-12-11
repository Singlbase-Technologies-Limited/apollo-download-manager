//! Connection counts (#47) against the local test server: real libcurl, real sockets, real files.
//! The server counts the responses it sends at once, which is what a connection count means to a
//! server.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use velocity_curl::{CurlLoop, Libcurl, LoopOptions};
use velocity_test_http::timeline::Timeline;
use velocity_test_http::{seeded_bytes, ServerOptions, TestServer};
use velocity_transfer::adaptive::{AdaptivePolicy, Tuning};
use velocity_transfer::download::{
    download_with, Cadence, Control, DiskOptions, DownloadOptions, DownloadReport,
};
use velocity_transfer::retry::RetryPolicy;
use velocity_transfer::scheduler::Sizes;

const MIB: usize = 1 << 20;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("v2-connections-{name}-{}", std::process::id()));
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

fn curl_loop() -> Arc<CurlLoop> {
    Arc::new(
        CurlLoop::start(
            &Libcurl::start().expect("libcurl starts"),
            LoopOptions::default(),
        )
        .expect("the loop starts"),
    )
}

/// These tests measure speed, and on a 2-vCPU machine running them at once stretched the ramp's
/// windows from 1 s to almost 3 s (#154). Each holds this for its whole run, so they run one at a
/// time; a failed one doesn't block the rest.
static SERIAL: Mutex<()> = Mutex::new(());

fn one_at_a_time() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Polls `done` every 20 ms; panics with `what` after `timeout`.
fn wait_until(timeout: Duration, what: &str, done: impl Fn() -> bool) {
    wait_until_showing(timeout, what, None, done);
}

/// [`wait_until`], with what `timeline` saw in the message when it times out (#257).
fn wait_until_showing(
    timeout: Duration,
    what: &str,
    timeline: Option<&Timeline>,
    done: impl Fn() -> bool,
) {
    let deadline = Instant::now() + timeout;
    while !done() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting until {what}{}",
            timeline.map_or(String::new(), |t| format!(":\n{}", t.text()))
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What `control`'s download runs, every 500 ms: what a ramp test shows when it fails on a runner
/// where it passes locally (#257).
fn ramp_timeline(control: &Arc<Control>) -> Timeline {
    let control = Arc::clone(control);
    Timeline::start(Duration::from_millis(500), move || {
        let now = control.connections_now();
        format!("{} running, tuned {:?}", now.active, now.tuned)
    })
}

/// [`ramp_timeline`], with the speeds since the line before: written to disk, from `written`, the
/// bytes written so far, and sent by the server, from `sent` (#390, #394). A failure shows
/// whether a count the ramp judged slower really was, and whether the disk or the whole run
/// stalled.
fn ramp_timeline_with_speed(
    control: &Arc<Control>,
    written: &Arc<AtomicU64>,
    sent: impl Fn() -> u64 + Send + 'static,
) -> Timeline {
    let (control, written) = (Arc::clone(control), Arc::clone(written));
    let last = Mutex::new((Instant::now(), 0u64, 0u64));
    Timeline::start(Duration::from_millis(500), move || {
        let now = control.connections_now();
        let (bytes, out) = (written.load(Ordering::Acquire), sent());
        let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed = last.0.elapsed().as_secs_f64().max(f64::EPSILON);
        let speed = |to: u64, from: u64| to.saturating_sub(from) as f64 / elapsed / MIB as f64;
        let (wrote, served) = (speed(bytes, last.1), speed(out, last.2));
        *last = (Instant::now(), bytes, out);
        format!(
            "{} running, tuned {:?}, written {wrote:.2} MiB/s, sent {served:.2} MiB/s",
            now.active, now.tuned
        )
    })
}

#[test]
fn the_connection_count_follows_live_changes_without_a_restart() {
    let _serial = one_at_a_time();
    // 1 MiB/s per connection, so a 16 MiB file is still running while the count changes.
    let data = seeded_bytes(16 * MIB, 47);
    let server = TestServer::start(
        vec![("f.bin".into(), data.clone())],
        ServerOptions {
            throttle_bytes_per_sec: Some(MIB as u64),
            ..ServerOptions::default()
        },
    );
    let dir = Dir::new("live");
    let dest = dir.0.join("f.bin");
    let options = DownloadOptions {
        disk: DiskOptions::DEFAULT,
        connections: 1,
        probe_bytes: 64 * 1024,
        leases: Sizes::DEFAULT,
        checkpoints: Cadence::DEFAULT,
        retry: RetryPolicy::DEFAULT,
        adaptive: None,
    };
    let (lp, control) = (curl_loop(), Arc::new(Control::default()));
    let (url, d, c, l) = (
        server.url("f.bin"),
        dest.clone(),
        Arc::clone(&control),
        Arc::clone(&lp),
    );
    let download = std::thread::spawn(move || download_with(&l, &url, &d, options, &c));
    let answering = || server.counters().answering;

    // The probe, then one range at a time.
    wait_until(Duration::from_secs(10), "a range follows the probe", || {
        server.counters().gets >= 2
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        server.counters().peak_answering,
        1,
        "one connection at first"
    );

    control.set_connections(4);
    wait_until(Duration::from_secs(5), "4 responses run at once", || {
        answering() == 4
    });

    control.set_connections(1);
    wait_until(Duration::from_secs(5), "only 1 response runs", || {
        answering() == 1
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(answering(), 1, "the lower count holds");

    control.set_connections(8);
    let report = download.join().unwrap().expect("the download completes");
    assert!(
        std::fs::read(&dest).unwrap() == data,
        "the file is the source"
    );
    let c = server.counters();
    assert!(
        c.peak_answering <= 8,
        "never more than asked: {}",
        c.peak_answering
    );
    let from_zero = c
        .ranges
        .iter()
        .filter(|r| r.as_deref().is_some_and(|r| r.starts_with("bytes=0-")))
        .count();
    assert_eq!(from_zero, 1, "only the probe asked for byte 0: no restart");
    assert_eq!(report.wasted_bytes, 0, "no byte was dropped");
}

/// A download of `data` from a server throttled per connection, run on its own thread.
fn start_throttled(
    data: &[u8],
    rate: u64,
    options: DownloadOptions,
    control: &Arc<Control>,
    name: &str,
) -> (TestServer, Dir, std::thread::JoinHandle<()>) {
    let server = TestServer::start(
        vec![("f.bin".into(), data.to_vec())],
        ServerOptions {
            throttle_bytes_per_sec: Some(rate),
            ..ServerOptions::default()
        },
    );
    let dir = Dir::new(name);
    let (lp, url, dest, c) = (
        curl_loop(),
        server.url("f.bin"),
        dir.0.join("f.bin"),
        Arc::clone(control),
    );
    let download = std::thread::spawn(move || {
        download_with(&lp, &url, &dest, options, &c).expect("the download completes");
    });
    (server, dir, download)
}

const EIGHT: DownloadOptions = DownloadOptions {
    disk: DiskOptions::DEFAULT,
    connections: 8,
    probe_bytes: 64 * 1024,
    leases: Sizes::DEFAULT,
    checkpoints: Cadence::DEFAULT,
    retry: RetryPolicy::DEFAULT,
    adaptive: None,
};

#[test]
fn the_downloader_reports_its_requests_and_when_the_file_is_too_small_for_more() {
    let _serial = one_at_a_time();
    // 2 MiB in 8 leases of about 256 KiB, at 256 KiB/s each: once the first ends, the rest is
    // too small to split (a split needs twice the 1 MiB minimum).
    let control = Arc::new(Control::default());
    let (_server, _dir, download) = start_throttled(
        &seeded_bytes(2 * MIB, 48),
        256 * 1024,
        EIGHT,
        &control,
        "report",
    );
    wait_until(Duration::from_secs(5), "8 requests run", || {
        control.connections_now().active == 8
    });
    wait_until(
        Duration::from_secs(10),
        "the file is too small for more",
        || {
            let now = control.connections_now();
            now.file_bound && now.active < 8
        },
    );
    assert_eq!(control.connections_now().throttled_to, None);
    download.join().unwrap();
}

#[test]
fn the_engine_allowance_holds_a_download_below_its_ask() {
    let _serial = one_at_a_time();
    let control = Arc::new(Control::default());
    control.allow(2);
    let (server, _dir, download) = start_throttled(
        &seeded_bytes(16 * MIB, 49),
        MIB as u64,
        EIGHT,
        &control,
        "allow",
    );
    wait_until(Duration::from_secs(5), "2 responses run", || {
        server.counters().answering == 2
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        server.counters().peak_answering,
        2,
        "never more than allowed"
    );
    control.allow(4);
    wait_until(Duration::from_secs(5), "4 responses run", || {
        server.counters().answering == 4
    });
    control.allow(8);
    download.join().unwrap();
}

/// Eight connections asked for, with the engine's adaptive ramp (#47).
const ADAPTIVE: DownloadOptions = DownloadOptions {
    // The engine's own policy, with its 2 s windows. Shorter ones, 500 ms and then 1 s, misjudged
    // gains on loaded machines: a flat 5th connection once measured as a 10% gain (#154).
    adaptive: Some(AdaptivePolicy::DEFAULT),
    ..EIGHT
};

/// A server throttled per connection and, optionally, for all connections together.
fn throttled_server(data: &[u8], per_connection: u64, total: Option<u64>) -> TestServer {
    TestServer::start(
        vec![("f.bin".into(), data.to_vec())],
        ServerOptions {
            throttle_bytes_per_sec: Some(per_connection),
            throttle_total_bytes_per_sec: total,
            ..ServerOptions::default()
        },
    )
}

/// Runs a download of `server`'s file on its own thread.
fn run(
    server: &TestServer,
    dir: &Dir,
    options: DownloadOptions,
    control: &Arc<Control>,
) -> std::thread::JoinHandle<(PathBuf, DownloadReport)> {
    let (lp, url, dest, c) = (
        curl_loop(),
        server.url("f.bin"),
        dir.0.join("f.bin"),
        Arc::clone(control),
    );
    std::thread::spawn(move || {
        let report = download_with(&lp, &url, &dest, options, &c).expect("the download completes");
        (dest, report)
    })
}

#[test]
fn adaptive_connections_start_with_all_asked_for_and_keep_each_that_helps() {
    let _serial = one_at_a_time();
    // Per-connection throttle: every connection adds 1 MiB/s, so losing one of the 4 asked for
    // costs 25%, well clear of the 10% threshold and of measurement noise on a loaded machine.
    // The ramp judges the 4th twice (#281): 4, then 3, the 4th back, 3 again, and it keeps 4, at
    // about 19 s on a desktop (#457). The throttle, not the machine, sets the download's length:
    // 256 MiB, about 66 s, so it still runs when CI's slower runners stretch the ramp's windows
    // (#154). 64 MiB ended at 18.5 s, before the decision, and CI's Windows runs timed out.
    let data = seeded_bytes(256 * MIB, 52);
    let server = throttled_server(&data, MIB as u64, None);
    let dir = Dir::new("start-at-four");
    let control = Arc::new(Control::default());
    let four = DownloadOptions {
        connections: 4,
        ..ADAPTIVE
    };
    let timeline = ramp_timeline(&control);
    let download = run(&server, &dir, four, &control);
    // All 4 from the start (PO decision on #221). #47's climb took at least 6 s to reach them.
    wait_until(Duration::from_secs(5), "4 responses run", || {
        server.counters().answering == 4
    });
    let trying_three = || control.connections_now().tuned == Some((3, Tuning::RampingUp));
    let four_settled =
        || control.connections_now().tuned.is_none() && server.counters().answering == 4;
    // Each step in turn (#281): after 2 windows it tries 3; the 4th, which helped, comes back and
    // is measured afresh; it tries 3 again; the second loss keeps the 4th.
    for (what, done) in [
        (
            "it tries without the 4th",
            &trying_three as &dyn Fn() -> bool,
        ),
        ("the 4th comes back", &four_settled),
        ("it judges the 4th again", &trying_three),
        ("it keeps the 4 asked for", &four_settled),
    ] {
        wait_until_showing(Duration::from_secs(40), what, Some(&timeline), done);
    }
    // Kept for good: no third try.
    std::thread::sleep(Duration::from_secs(5));
    assert!(four_settled(), "it still keeps 4:\n{}", timeline.text());
    let (dest, report) = download.join().unwrap();
    // Counted by the engine: the server may count a stopped request's tail as one more (#154).
    assert_eq!(report.peak_requests, 4, "never more than asked");
    assert!(
        std::fs::read(dest).unwrap() == data,
        "the file is the source"
    );
}

#[test]
fn adaptive_connections_stop_below_the_cap_when_more_stop_helping() {
    let _serial = one_at_a_time();
    // Per-IP throttle: 1 MiB/s per connection but 1.5 MiB/s in all, so 2 connections fill it and
    // more bring nothing. 4 asked for: the ramp starts at 4 (#221), drops to 3, 2 and 1, brings
    // the 2nd back, since 1 loses a third of the speed, and judges it again (#281). Each count
    // takes 2 windows, so it decides at about 26 s, after a first window that isn't measured;
    // 64 MiB, about 45 s, so the download is still running then, however slowly a loaded machine
    // lets it measure (#154).
    let data = seeded_bytes(64 * MIB, 53);
    let server = throttled_server(&data, MIB as u64, Some(3 * MIB as u64 / 2));
    let dir = Dir::new("per-ip");
    let control = Arc::new(Control::default());
    let four = DownloadOptions {
        connections: 4,
        ..ADAPTIVE
    };
    let timeline = ramp_timeline(&control);
    let started = Instant::now();
    let download = run(&server, &dir, four, &control);
    wait_until_showing(
        Duration::from_secs(60),
        "more connections stop helping",
        Some(&timeline),
        || matches!(control.connections_now().tuned, Some((_, Tuning::NoGain))),
    );
    // Noise only ever keeps a connection (#221): a count noisy twice, once judged again (#281),
    // stops the ramp above 2, at 3. It never loses the 2 that help.
    let settled = started.elapsed();
    let (kept, _) = control.connections_now().tuned.unwrap();
    assert!(
        (2..=3).contains(&kept),
        "kept {kept}: the 2 that help, or one more after a noisy count:\n{}",
        timeline.text()
    );
    let (dest, report) = download.join().unwrap();
    // Counted by the engine over the whole download: the server may count a stopped request's
    // tail as one more (#154).
    let peak = report.peak_requests;
    eprintln!(
        "per-IP: kept {kept} connections, at most {peak} requests at once, settled after {:.1} s",
        settled.as_secs_f64()
    );
    assert!(peak <= 4, "{peak} requests at once, never more than asked");
    assert!(
        std::fs::read(dest).unwrap() == data,
        "the file is the source"
    );
}

/// #325: a download from a server whose count is remembered starts there. The per-IP server gives
/// no more after 2: remembered at 2 with 4 asked for, it never runs 4, tries one more once, and
/// keeps 2 (or 3 after a noisy count, as above).
#[test]
fn a_remembered_count_starts_the_download_there_and_one_more_is_tried_once() {
    let _serial = one_at_a_time();
    let data = seeded_bytes(64 * MIB, 54);
    let server = throttled_server(&data, MIB as u64, Some(3 * MIB as u64 / 2));
    let dir = Dir::new("remembered");
    let control = Arc::new(Control::default().with_start_connections(Some(2)));
    let four = DownloadOptions {
        connections: 4,
        ..ADAPTIVE
    };
    let timeline = ramp_timeline(&control);
    let started = Instant::now();
    let download = run(&server, &dir, four, &control);
    wait_until(Duration::from_secs(5), "2 responses run", || {
        server.counters().answering == 2
    });
    wait_until_showing(
        Duration::from_secs(60),
        "it settles",
        Some(&timeline),
        || matches!(control.connections_now().tuned, Some((_, Tuning::NoGain))),
    );
    let settled = started.elapsed();
    let (kept, _) = control.connections_now().tuned.unwrap();
    assert!(
        (2..=3).contains(&kept),
        "kept {kept}:
{}",
        timeline.text()
    );
    let (dest, report) = download.join().unwrap();
    let peak = report.peak_requests;
    eprintln!(
        "remembered at 2: kept {kept} connections, at most {peak} requests at once, settled after {:.1} s",
        settled.as_secs_f64()
    );
    assert!(
        peak <= 3,
        "{peak} requests at once: it started at 2 and tried one more"
    );
    assert!(
        std::fs::read(dest).unwrap() == data,
        "the file is the source"
    );
}

#[test]
fn under_a_one_mib_limit_eight_connections_come_down_to_one() {
    let _serial = one_at_a_time();
    // #602 (field case H22): 8 asked for, limited to 1 MiB/s. The 8 reach the limit, so the ramp
    // goes straight to one, kept once one still reaches it: about 12 s. Halving 8, 4, 2, 1 took
    // about 24 s (#278). 48 MiB lasts about 48 s, room for a slow window measured again.
    let data = seeded_bytes(48 * MIB, 55);
    let server = TestServer::start(
        vec![("f.bin".into(), data.clone())],
        ServerOptions::default(),
    );
    let dir = Dir::new("limited-eight");
    let written = Arc::new(AtomicU64::new(0));
    let progress = Arc::clone(&written);
    let control = Arc::new(
        Control::with_progress(move |bytes, _| progress.store(bytes, Ordering::Release))
            .with_limits(vec![velocity_curl::RateLimit::new(Some(MIB as u64))]),
    );
    let timeline = ramp_timeline_with_speed(&control, &written, server.sent_bytes());
    let download = run(&server, &dir, ADAPTIVE, &control);
    wait_until_showing(
        Duration::from_secs(40),
        "the limit holds it to one connection",
        Some(&timeline),
        || {
            let now = control.connections_now();
            now.active == 1 && matches!(now.tuned, Some((1, Tuning::SpeedLimit)))
        },
    );
    let (dest, _) = download.join().unwrap();
    assert!(
        std::fs::read(dest).unwrap() == data,
        "the file is the source"
    );
}

#[test]
fn under_a_speed_limit_a_download_keeps_only_the_connections_the_limit_needs() {
    let _serial = one_at_a_time();
    // #278: a download limited to 2 MiB/s from a server that isn't throttled. One loopback
    // connection carries far more, so every count gives the limit's speed: the ramp goes straight
    // to one (#602) and names the limit. On a busy runner one window can look slow, and one is
    // measured again before it settles (#378), so the file outlasts that: 80 MiB at 2 MiB/s,
    // about 40 s.
    let data = seeded_bytes(80 * MIB, 54);
    let server = TestServer::start(
        vec![("f.bin".into(), data.clone())],
        ServerOptions::default(),
    );
    let dir = Dir::new("limited");
    let written = Arc::new(AtomicU64::new(0));
    let progress = Arc::clone(&written);
    let control = Arc::new(
        Control::with_progress(move |bytes, _| progress.store(bytes, Ordering::Release))
            .with_limits(vec![velocity_curl::RateLimit::new(Some(2 * MIB as u64))]),
    );
    let four = DownloadOptions {
        connections: 4,
        ..ADAPTIVE
    };
    let timeline = ramp_timeline_with_speed(&control, &written, server.sent_bytes());
    let download = run(&server, &dir, four, &control);
    wait_until_showing(
        Duration::from_secs(40),
        "the limit holds it to fewer connections",
        Some(&timeline),
        || {
            matches!(
                control.connections_now().tuned,
                Some((_, Tuning::SpeedLimit))
            )
        },
    );
    let (kept, _) = control.connections_now().tuned.unwrap();
    assert_eq!(
        kept,
        1,
        "one connection carries the limit:\n{}",
        timeline.text()
    );
    let (dest, _) = download.join().unwrap();
    assert!(
        std::fs::read(dest).unwrap() == data,
        "the file is the source"
    );
}
