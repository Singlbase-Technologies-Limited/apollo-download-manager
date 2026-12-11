//! The torrent engine in process (#62): one libtorrent session behind the [`TorrentEngine`]
//! contract. The torrent helper runs it as a child process (`crate::stdio`); tests run it in
//! process too. Only `velocity-lt` calls libtorrent; this module decides what reaches it and what
//! its state means in V2's types.
//!
//! - **Untrusted input:** a `.torrent` file is read within [`MAX_TORRENT_BYTES`] and checked with
//!   the core's parser, and a magnet link is parsed and passed on in its canonical form, before
//!   libtorrent sees either. Extra trackers are checked too.
//! - **Folders:** a torrent's folder must be an existing absolute folder, not a link.
//! - **Magnets:** a magnet's metadata comes from peers, so every magnet is added with nothing
//!   wanted. Its metadata is checked with the core's parser when it arrives; only then are its
//!   files wanted, or it waits for the user to choose them. Metadata that fails the check fails the
//!   torrent before any byte of it is written (libtorrent itself would rename unsafe names and go
//!   on).
//! - **File choice:** a torrent downloads exactly the files chosen, by their index in the torrent;
//!   padding files never. Choosing again adds or drops files; nothing on disk is deleted.
//! - **Completion:** a torrent whose wanted pieces have all passed their hash check has its files
//!   flushed first, then stops, and only then reports Completed.
//! - **Seeding:** a completed torrent seeds only under a [`SeedPolicy`] other than `Never` (the
//!   default, ADR-0005), until its first limit is reached, and only while the seeding queue gives
//!   it a slot ([`TorrentSettings::max_active_seeds`]). The limits count libtorrent's own seeding
//!   time and upload totals, which its resume data keeps across restarts.
//! - **Resume data:** libtorrent's resume data for each torrent is sent out in chunks when it
//!   changed (at most every [`RESUME_EVERY`]), when the torrent completes, and when asked. Added
//!   back, it is checked with the core's `check_resume_data` first, and libtorrent gets the
//!   metadata V2 checked, not the copy inside it.
//! - **Trackers and peers:** tracker URLs leave the helper redacted, and what trackers and peers
//!   say of themselves is cleaned before it is shown.
//! - **Files are never deleted** here: removing a torrent keeps its data.
//!
//! libtorrent has no push status, so a poller reads every torrent's state each [`POLL_INTERVAL`]
//! and sends a `changed` event when a snapshot differs from the last one sent.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::portmap::PortMapTracker;
use velocity_core::domain::{DownloadStatus, ErrorCode, FailureClass, Progress, TransferError};
use velocity_core::proxy::{Proxy, ProxyKind};
use velocity_core::seeding::{seed_queue_plan, SeedPolicy};
use velocity_core::torrent::{
    check_resume_data, check_tracker, file_priorities, parse_magnet, parse_metadata, parse_torrent,
    redact_tracker, TorrentFile, MAX_RESUME_BYTES, MAX_TORRENT_BYTES,
};
use velocity_core::torrent_engine::{
    Chunk, NetworkStatus, PeerStatus, TorrentEngine, TorrentEvent, TorrentId, TorrentSettings,
    TorrentSnapshot, TorrentSource, TorrentSpec, TrackerState, TrackerStatus, CHUNK_BYTES,
    MAX_RATE_LIMIT,
};
use velocity_lt::{
    state, AddParams, FileEntry, PeerEntry, Session, SessionConfig, TorrentStatus, TrackerEntry,
    UniquePtr,
};

/// How often the poller reads libtorrent's state. A starting value, not a measured one.
pub const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// How often a torrent's resume data is sent at most while it changes. A starting value, not a
/// measured one: a crash loses at most this much of the record of what was downloaded.
pub const RESUME_EVERY: Duration = Duration::from_secs(10);

/// The Azureus-style peer-id prefix: `-VD0100-` for version 0.1.0 (PO decision on #62; V1 used
/// `-VL`, which V2 doesn't reuse).
pub fn peer_fingerprint(version: &str) -> String {
    let digit = |s: Option<&str>| {
        s.and_then(|s| s.parse::<u32>().ok())
            .and_then(|n| char::from_digit(n, 10))
            .unwrap_or('0')
    };
    let mut it = version.split('.');
    let (a, b, c) = (digit(it.next()), digit(it.next()), digit(it.next()));
    format!("-VD{a}{b}{c}0-")
}

/// The user agent trackers see: `Apollo Download Manager/0.2.0 libtorrent/2.0.15.0`.
pub fn user_agent() -> String {
    format!(
        "Apollo Download Manager/{} libtorrent/{}",
        env!("CARGO_PKG_VERSION"),
        velocity_lt::version()
    )
}

/// The port to listen on for the settings' `listen_port`: that port, or for 0 a free one picked
/// now. One port for every interface: libtorrent given port 0 would pick one per interface, and
/// the port reported to the app and to peers would then be only one of them.
fn listening_port(asked: u16) -> u16 {
    if asked != 0 {
        return asked;
    }
    // A port the system has free for UDP, let go at once, and kept only if TCP can have it too
    // (#438): Windows reserves port ranges per protocol, and libtorrent listens on both (TCP, and
    // UDP for uTP), so a port free for one only leaves it unable to listen at all. Should another
    // program take the port meanwhile, libtorrent says so as a listen error.
    let ipv6 = std::net::TcpListener::bind(("::", 0)).is_ok();
    pick_port(
        || {
            std::net::UdpSocket::bind(("0.0.0.0", 0))
                .and_then(|s| s.local_addr())
                .ok()
                .map(|a| a.port())
        },
        |port| opens_for_tcp_and_udp(port, ipv6),
        PORT_TRIES,
    )
}

/// A port free now for TCP and UDP on every interface, as port 0 ("any") picks: for tests that
/// start their own libtorrent sessions (#438). 0 if none was found.
pub fn free_listen_port() -> u16 {
    listening_port(0)
}

/// How many free ports `listening_port` tries before it gives up with 0. Windows hands out free
/// ports in order, and a reserved range is 100 ports, sometimes a few in a row.
const PORT_TRIES: usize = 400;

/// The first port `candidate` offers that `usable` accepts, within `tries` offers; 0 if none.
fn pick_port(
    mut candidate: impl FnMut() -> Option<u16>,
    usable: impl Fn(u16) -> bool,
    tries: usize,
) -> u16 {
    (0..tries)
        .map_while(|_| candidate())
        .find(|&port| port != 0 && usable(port))
        .unwrap_or(0)
}

/// Whether `port` can be opened now for TCP and UDP on every interface, IPv6 too when `ipv6`:
/// the sockets libtorrent will open on it.
fn opens_for_tcp_and_udp(port: u16, ipv6: bool) -> bool {
    let both = |host: &str| {
        std::net::TcpListener::bind((host, port)).is_ok()
            && std::net::UdpSocket::bind((host, port)).is_ok()
    };
    both("0.0.0.0") && (!ipv6 || both("::"))
}

/// The session's settings: listening on `port` on every interface, router port mapping only when
/// the user turned it on, and the global limits. With a proxy (#192, PO decision), nothing goes
/// around it: peers, trackers and their names go through it, local peer discovery and port
/// mapping are off, and the DHT is on only through SOCKS5, which carries it. An HTTPS proxy,
/// which libtorrent can't use, turns all of them off and sets no proxy: the app starts no torrent
/// meanwhile.
/// The chosen adapter's id when it isn't among `adapters` connected (#471); `None` for any.
fn adapter_missing(
    chosen: Option<&str>,
    adapters: &[velocity_core::adapters::NetworkAdapter],
) -> Option<String> {
    let id = chosen?;
    (!adapters.iter().any(|a| a.id == id && a.up)).then(|| id.to_owned())
}

fn session_config(settings: &TorrentSettings, port: u16, proxy: Option<&Proxy>) -> SessionConfig {
    let kind = proxy.map(|p| p.kind);
    let direct = kind.is_none();
    let (proxy_type, host, proxy_port, user, password) = match proxy {
        Some(p) if matches!(p.kind, ProxyKind::Http | ProxyKind::Socks5) => (
            if p.kind == ProxyKind::Http { 1 } else { 2 },
            p.host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
            p.port,
            p.login
                .as_ref()
                .map(|l| l.user_name.clone())
                .unwrap_or_default(),
            p.login
                .as_ref()
                .map(|l| l.password.expose().to_owned())
                .unwrap_or_default(),
        ),
        _ => (0, String::new(), 0, String::new(), String::new()),
    };
    // One adapter (#471): listened on and connected through, and no other, even while it is
    // missing. libtorrent binds Windows adapters by GUID, Linux ones by name.
    let (listen_interfaces, outgoing_interfaces) = match &settings.network_adapter {
        Some(adapter) => (format!("{adapter}:{port}"), adapter.clone()),
        None => (format!("0.0.0.0:{port},[::]:{port}"), String::new()),
    };
    SessionConfig {
        listen_interfaces,
        outgoing_interfaces,
        enable_dht: settings.dht && (direct || kind == Some(ProxyKind::Socks5)),
        enable_lsd: settings.local_peer_discovery && direct,
        enable_upnp: settings.port_mapping && direct,
        enable_natpmp: settings.port_mapping && direct,
        dht_bootstrap_nodes: settings.dht_bootstrap_nodes.join(","),
        user_agent: user_agent(),
        peer_fingerprint: peer_fingerprint(env!("CARGO_PKG_VERSION")),
        upload_rate_limit: rate(settings.upload_limit),
        download_rate_limit: rate(settings.download_limit),
        connections_limit: 0,
        proxy_type,
        proxy_host: host,
        proxy_port,
        proxy_username: user,
        proxy_password: password,
    }
}

/// `config` with every network contact switched off (#521, PO decision): no listen socket, so no
/// DHT, uTP or tracker traffic (libtorrent: "If no listen ports are configured … networking will
/// be disabled"), and DHT, local peer discovery and port mapping off, so no bootstrap name is
/// looked up either. The session runs so until the first torrent is added.
fn offline(config: SessionConfig) -> SessionConfig {
    SessionConfig {
        listen_interfaces: String::new(),
        enable_dht: false,
        enable_lsd: false,
        enable_upnp: false,
        enable_natpmp: false,
        ..config
    }
}

/// A torrent's trackers, then the settings' extra ones it hasn't. A private torrent gets only its
/// own: an extra tracker would learn its info hash and the user's address (#377).
fn with_extra(own: &[String], extra: &[String], private: bool) -> Vec<String> {
    let mut all = own.to_vec();
    if private {
        return all;
    }
    for tracker in extra {
        if !all.contains(tracker) {
            all.push(tracker.clone());
        }
    }
    all
}

/// A limit in bytes per second as libtorrent takes it; 0 for none.
fn rate(limit: u64) -> i32 {
    i32::try_from(limit).unwrap_or(i32::MAX)
}

/// Untrusted text from a tracker or a peer: without control characters, at most `max`
/// characters.
fn clean_text(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

/// One tracker as the user sees it: its URL redacted, and its message cleaned of control
/// characters and of the URL itself.
fn tracker_status(t: &TrackerEntry) -> TrackerStatus {
    let url = redact_tracker(&t.url);
    let state = if t.working {
        TrackerState::Working
    } else if t.updating {
        TrackerState::Updating
    } else if t.fails > 0 {
        TrackerState::Error
    } else {
        TrackerState::NotContacted
    };
    let message = clean_text(&t.message.replace(t.url.as_str(), &url), 300);
    let count = |n: i32| u32::try_from(n).ok();
    TrackerStatus {
        url,
        tier: t.tier,
        state,
        message: (!message.is_empty()).then_some(message),
        fails: u32::from(t.fails),
        next_announce_secs: u64::try_from(t.next_announce_secs).ok(),
        seeds: count(t.scrape_complete),
        peers: count(t.scrape_incomplete),
    }
}

/// One peer as the user sees it; what it says of itself is untrusted.
fn peer_status(p: &PeerEntry) -> PeerStatus {
    let progress = if p.progress.is_finite() {
        p.progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    PeerStatus {
        ip: p.ip.clone(),
        port: p.port,
        download_speed_bps: u64::try_from(p.download_rate).unwrap_or(0),
        upload_speed_bps: u64::try_from(p.upload_rate).unwrap_or(0),
        seed: p.seed,
        progress_permille: (progress * 1000.0).round() as u16,
        client: clean_text(&p.client, 64),
    }
}

/// Where a torrent is on its way to Completed, and after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Finish {
    /// Still downloading, or paused.
    No,
    /// Every wanted piece passed its check; its files are being flushed.
    Flushing,
    /// Flushed and stopped: Completed.
    Done,
    /// Complete and uploading under its policy, since `since` (the engine's clock).
    Seeding { since: u64 },
    /// Complete and allowed to seed, stopped until the seeding queue gives it a slot. In the queue
    /// since `since`.
    SeedQueued { since: u64 },
    /// Complete and allowed to seed, paused by the user.
    SeedPaused,
}

impl Finish {
    /// Flushed: the download is complete, whether it seeds or not.
    fn complete(self) -> bool {
        !matches!(self, Finish::No | Finish::Flushing)
    }

    /// Complete, with seeding still allowed by its policy.
    fn may_seed(self) -> bool {
        matches!(
            self,
            Finish::Seeding { .. } | Finish::SeedQueued { .. } | Finish::SeedPaused
        )
    }
}

/// What V2 knows of a torrent's files, which decides what it may download.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    /// A magnet whose metadata hasn't arrived, or hasn't been checked yet: nothing is wanted.
    Unchecked,
    /// The files are known; nothing is wanted until [`TorrentEngine::set_files`] chooses.
    Choosing,
    /// The files are known and chosen.
    Wanted,
    /// The metadata failed V2's check, with why: nothing was downloaded.
    Refused(String),
}

/// The priorities that want every file but the padding.
fn every_file(files: &[TorrentFile]) -> Vec<u32> {
    files.iter().filter(|f| !f.pad).map(|f| f.index).collect()
}

/// What the poller does next for one torrent on its way to Completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Wait,
    /// Write out what libtorrent still has queued for the torrent's files.
    Flush,
    /// Stop the torrent; the seeding queue starts it again if its policy lets it seed.
    Stop,
}

/// The next step towards Completed, and where the torrent is once it is done. `finished`: every
/// wanted piece passed its hash check, without an error. `flushed`: libtorrent said, in this poll,
/// that the torrent's files are flushed. A torrent is completed only after a flush that started
/// once it had finished.
fn next_step(finish: Finish, finished: bool, flushed: bool) -> (Finish, Step) {
    match finish {
        Finish::No if finished => (Finish::Flushing, Step::Flush),
        Finish::Flushing if flushed => (Finish::Done, Step::Stop),
        other => (other, Step::Wait),
    }
}

/// The V2 state of one torrent from libtorrent's.
fn snapshot_of(id: TorrentId, s: &TorrentStatus, finish: Finish, phase: &Phase) -> TorrentSnapshot {
    // A refusal is in the app's own words; libtorrent's error gets plain ones, its text behind them
    // (#252).
    let failure = match phase {
        Phase::Refused(why) => Some(TransferError::new(FailureClass::Permanent, None, why)),
        _ => (!s.error.is_empty()).then(|| {
            TransferError::new(FailureClass::Permanent, None, torrent_failure(&s.error))
                .with_detail(s.error.clone())
        }),
    };
    let status = if failure.is_some() {
        DownloadStatus::Failed
    } else if let Finish::Seeding { .. } = finish {
        DownloadStatus::Seeding
    } else if finish == Finish::SeedPaused {
        DownloadStatus::Paused
    } else if finish.complete() {
        DownloadStatus::Completed
    } else if finish == Finish::Flushing {
        DownloadStatus::Verifying
    } else if s.paused {
        DownloadStatus::Paused
    } else if *phase == Phase::Unchecked {
        DownloadStatus::FetchingMetadata
    } else if *phase == Phase::Choosing {
        DownloadStatus::ChoosingFiles
    } else {
        match s.state {
            state::CHECKING_FILES | state::CHECKING_RESUME_DATA => DownloadStatus::Verifying,
            state::DOWNLOADING_METADATA => DownloadStatus::FetchingMetadata,
            state::DOWNLOADING => DownloadStatus::Downloading,
            // Finished but not yet flushed: the poller starts the flush.
            state::FINISHED | state::SEEDING => DownloadStatus::Verifying,
            _ => DownloadStatus::Queued,
        }
    };
    let bytes = |n: i64| u64::try_from(n).unwrap_or(0);
    let count = |n: i32| u32::try_from(n).unwrap_or(0);
    let text = |t: &str| (!t.is_empty()).then(|| t.to_owned());
    // Stopped after completing, it moves nothing, though libtorrent's averaged rates take a while
    // to fall.
    let stopped = finish.complete() && !matches!(finish, Finish::Seeding { .. });
    let speed = |rate: i64| if stopped { 0 } else { bytes(rate) };
    TorrentSnapshot {
        id,
        status,
        name: text(&s.name),
        info_hash_v1: text(&s.info_hash_v1),
        info_hash_v2: text(&s.info_hash_v2),
        progress: Progress {
            completed_bytes: bytes(s.total_wanted_done),
            // Unknown until the files are known and chosen.
            total_bytes: (*phase == Phase::Wanted || finish.complete())
                .then(|| bytes(s.total_wanted)),
            download_speed_bps: speed(s.download_rate),
            upload_speed_bps: speed(s.upload_rate),
            connections: count(s.num_peers),
            connection_detail: None,
        },
        peers: count(s.num_peers),
        seeds: count(s.num_seeds),
        uploaded_bytes: bytes(s.all_time_upload),
        seeding_secs: bytes(s.seeding_secs),
        seed_queued: failure.is_none() && matches!(finish, Finish::SeedQueued { .. }),
        error: failure,
    }
}

/// libtorrent's error text, lower case, and what it means in plain words: the causes a user can
/// act on, in the system's own wording on Linux and on Windows (libtorrent passes the OS's message
/// on). Anything else gets a general sentence; the text itself is the error's detail.
const TORRENT_FAILURES: &[(&str, &str)] = &[
    (
        "no space left",
        "There is not enough disk space. Free some space, then retry.",
    ),
    (
        "not enough space",
        "There is not enough disk space. Free some space, then retry.",
    ),
    (
        "permission denied",
        "Apollo Download Manager isn't allowed to write to the torrent's folder.",
    ),
    (
        "access is denied",
        "Apollo Download Manager isn't allowed to write to the torrent's folder.",
    ),
    (
        "no such file",
        "A file or folder of the torrent is no longer there.",
    ),
    (
        "cannot find the",
        "A file or folder of the torrent is no longer there.",
    ),
];

/// The plain words for libtorrent's error `text` (#252).
fn torrent_failure(text: &str) -> &'static str {
    let lower = text.to_lowercase();
    TORRENT_FAILURES
        .iter()
        .find(|(words, _)| lower.contains(words))
        .map_or("The torrent stopped because of an error.", |&(_, plain)| {
            plain
        })
}

/// Reads a `.torrent` file of at most [`MAX_TORRENT_BYTES`].
fn read_torrent_file(path: &Path) -> Result<Vec<u8>, ErrorCode> {
    let file = std::fs::File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ErrorCode::NotFound,
        std::io::ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
        _ => ErrorCode::Io,
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_TORRENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ErrorCode::Io)?;
    if bytes.len() > MAX_TORRENT_BYTES {
        return Err(ErrorCode::InvalidInput);
    }
    Ok(bytes)
}

/// The folder a torrent's files go in: an existing absolute folder, not a link, as text.
fn check_directory(directory: &Path) -> Result<String, ErrorCode> {
    if !directory.is_absolute() {
        return Err(ErrorCode::InvalidPath);
    }
    let meta = std::fs::symlink_metadata(directory).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ErrorCode::DestinationMissing,
        std::io::ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
        _ => ErrorCode::Io,
    })?;
    if !meta.is_dir() {
        return Err(ErrorCode::InvalidPath);
    }
    directory
        .to_str()
        .map(str::to_owned)
        .ok_or(ErrorCode::InvalidPath)
}

/// The bytes of the wanted files (priority above 0, padding never), and of those received: a
/// partial choice's progress. libtorrent's own counts are whole pieces, and a v1 piece spans files.
fn wanted_bytes(entries: &[FileEntry]) -> (u64, u64) {
    entries
        .iter()
        .filter(|f| f.priority > 0 && !f.pad)
        .fold((0, 0), |(done, total), f| {
            let size = u64::try_from(f.size).unwrap_or(0);
            let got = u64::try_from(f.done).unwrap_or(0).min(size);
            (done + got, total + size)
        })
}

/// The files of a completed torrent to mark as from the internet (#469): the wanted, whole,
/// non-padding files whose path, as libtorrent reports it, is inside the torrent's `folder` and
/// reached through plain folders only. A name from the torrent's metadata never leads the mark
/// outside the folder or through a link; `mark_from_internet` then refuses anything that isn't a
/// plain file.
fn finished_files(folder: &Path, entries: &[FileEntry]) -> Vec<PathBuf> {
    entries
        .iter()
        .filter(|f| f.priority > 0 && !f.pad && f.size >= 0 && f.done >= f.size)
        .map(|f| PathBuf::from(&f.path))
        .filter(|path| velocity_core::fs_safety::reached_through_plain_folders(folder, path))
        .collect()
}

struct Torrent {
    /// libtorrent's id for it, through the bridge; `None` while it is added again (`readd`).
    lt: Option<u64>,
    finish: Finish,
    phase: Phase,
    /// The torrent's files, once checked; for a magnet, from its metadata.
    files: Option<Vec<TorrentFile>>,
    /// Some files are wanted and others not: progress is counted per file.
    partial: bool,
    /// For a magnet: wait for the user's choice once the metadata is checked.
    choose_after_metadata: bool,
    /// When it stops seeding once complete.
    seeding: SeedPolicy,
    /// How it is added: its folder, trackers, pause and peer exchange, without metadata.
    base: AddParams,
    /// The metadata V2 checked (a `.torrent` file, or a magnet's `d4:info…e`), to add the torrent
    /// again with new files: after Choosing files, and when a completed torrent gets more files.
    metadata: Option<Vec<u8>>,
    /// The parameters to add it again with, while libtorrent still removes it. A torrent that
    /// wanted nothing has dropped its peers; added again, it finds them as any new one does.
    readd: Option<AddParams>,
    /// The last snapshot sent.
    last: Option<TorrentSnapshot>,
    /// When its resume data was last asked for.
    resume_asked: Option<Instant>,
    /// Paused by the user, or added paused: it doesn't start seeding by itself on completing.
    user_paused: bool,
    /// Its own trackers, without the settings' extra ones: all a private torrent may use (#377).
    own_trackers: Vec<String>,
    /// Its files' first and last pieces come first (#470).
    ends_first: bool,
    /// The libtorrent id they were put first for: a torrent added again gets them again.
    ends_applied: Option<u64>,
}

struct State {
    next_id: u64,
    settings: TorrentSettings,
    torrents: BTreeMap<TorrentId, Torrent>,
    subscribers: Vec<Sender<TorrentEvent>>,
    /// Resume data uploaded for the next [`TorrentSource::Resume`], and its announced size.
    upload: Vec<u8>,
    upload_total: u64,
    /// The port asked of libtorrent: the settings' port, or the one picked for 0.
    port: u16,
    /// Why libtorrent couldn't listen, since the port last changed: a later success on another
    /// interface doesn't hide it, since peers on the failed one can't connect.
    listen_error: Option<String>,
    portmap: PortMapTracker,
    /// The user's proxy (#192), applied with every change of the settings.
    proxy: Option<Proxy>,
    /// Whether the session's networking is on: off until the first torrent is added or restored,
    /// then on until the helper stops (#521).
    online: bool,
    /// Whether libtorrent's DHT ran at the last poll (#559).
    dht_running: bool,
}

impl State {
    /// The session's configuration for the current settings, proxy and port.
    fn config(&self) -> SessionConfig {
        self.config_for(&self.settings, self.port, self.proxy.as_ref())
    }

    /// The session's configuration for `settings`, `port` and `proxy`, offline until the first
    /// torrent (#521).
    fn config_for(
        &self,
        settings: &TorrentSettings,
        port: u16,
        proxy: Option<&Proxy>,
    ) -> SessionConfig {
        let config = session_config(settings, port, proxy);
        if self.online {
            config
        } else {
            offline(config)
        }
    }
}

impl State {
    fn emit(&mut self, event: TorrentEvent) {
        self.subscribers.retain(|s| s.send(event.clone()).is_ok());
    }
}

struct Shared {
    session: UniquePtr<Session>,
    state: Mutex<State>,
    stop: AtomicBool,
    /// Orders when torrents started seeding or joined the seeding queue.
    clock: AtomicU64,
}

/// What one poll reads of a torrent before talking to libtorrent.
struct Seen {
    id: TorrentId,
    lt: Option<u64>,
    finish: Finish,
    phase: Phase,
    partial: bool,
    readd: Option<AddParams>,
    choose_after_metadata: bool,
    seeding: SeedPolicy,
    base: AddParams,
    resume_asked: Option<Instant>,
    user_paused: bool,
    /// Its own trackers, without the settings' extra ones: all a private torrent may use (#377).
    own_trackers: Vec<String>,
    ends_first: bool,
    ends_applied: Option<u64>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Notes whether the user paused `id`.
    fn set_user_paused(&self, id: TorrentId, paused: bool) {
        if let Some(t) = self.state().torrents.get_mut(&id) {
            t.user_paused = paused;
        }
    }

    /// Sets `id`'s place after completion, if it is still `lt`.
    fn set_finish(&self, id: TorrentId, lt: u64, finish: Finish) {
        let mut state = self.state();
        if let Some(t) = state.torrents.get_mut(&id) {
            if t.lt == Some(lt) {
                t.finish = finish;
            }
        }
    }

    /// libtorrent's id for `id`. `InvalidState` for the moment it is added again.
    fn lt_of(&self, id: TorrentId) -> Result<(u64, Finish), ErrorCode> {
        let state = self.state();
        let torrent = state.torrents.get(&id).ok_or(ErrorCode::NotFound)?;
        Ok((torrent.lt.ok_or(ErrorCode::InvalidState)?, torrent.finish))
    }

    /// One poll: adds again the torrents that wait for it, checks magnets' metadata, reads every
    /// torrent's state, moves finished torrents towards Completed, and sends a `changed` event for
    /// each snapshot that changed. libtorrent is called with no lock held.
    fn poll(&self) {
        let alerts = self.session.pop_alerts();
        self.note_network(&alerts);
        let torrents: Vec<Seen> = self
            .state()
            .torrents
            .iter()
            .map(|(id, t)| Seen {
                id: *id,
                lt: t.lt,
                finish: t.finish,
                phase: t.phase.clone(),
                partial: t.partial,
                readd: t.readd.clone(),
                choose_after_metadata: t.choose_after_metadata,
                seeding: t.seeding,
                base: t.base.clone(),
                resume_asked: t.resume_asked,
                user_paused: t.user_paused,
                own_trackers: t.own_trackers.clone(),
                ends_first: t.ends_first,
                ends_applied: t.ends_applied,
            })
            .collect();
        self.send_resume_data(&alerts);
        self.send_moves(&alerts);
        self.announce_when_the_dht_starts(&torrents);
        for seen in torrents {
            if let Some(params) = &seen.readd {
                self.add_again(seen.id, params);
                continue;
            }
            let Some(lt) = seen.lt else { continue };
            self.poll_one(&seen, lt, &alerts);
        }
        self.run_seed_queue();
    }

    /// Asks the DHT for every torrent's peers when it starts (#559). libtorrent starts it only once
    /// its bootstrap nodes' names are resolved, which is after the first torrent is added (#521),
    /// and doesn't then announce the torrents it already has: the first would wait for its turn,
    /// 15 minutes with one torrent. Also when the DHT is switched back on, or a new proxy or
    /// bootstrap list restarts it. Torrents added once it runs, libtorrent announces itself.
    fn announce_when_the_dht_starts(&self, torrents: &[Seen]) {
        let running = self.session.is_dht_running();
        let started = {
            let mut state = self.state();
            let started = running && !state.dht_running;
            state.dht_running = running;
            started
        };
        if !started {
            return;
        }
        for lt in torrents.iter().filter_map(|t| t.lt) {
            // Removed meanwhile: nothing to announce.
            let _ = self.session.force_dht_announce(lt);
        }
    }

    /// Notes what libtorrent says about listening and port mapping.
    fn note_network(&self, alerts: &[velocity_lt::AlertEntry]) {
        let mut state = self.state();
        for alert in alerts {
            let port = u16::try_from(alert.port).unwrap_or(0);
            match alert.kind.as_str() {
                "listen_failed" => {
                    state.listen_error =
                        Some(format!("port {port}: {}", clean_text(&alert.message, 300)));
                }
                "portmap" => state.portmap.on_mapped(&alert.transport, port),
                "portmap_error" => state
                    .portmap
                    .on_error(&alert.transport, &clean_text(&alert.message, 300)),
                _ => {}
            }
        }
    }

    /// Sends the resume data libtorrent saved, in chunks, for the torrents still here.
    fn send_resume_data(&self, alerts: &[velocity_lt::AlertEntry]) {
        let mut state = self.state();
        for alert in alerts {
            let saved = match alert.kind.as_str() {
                "save_resume_data" => true,
                "save_resume_data_failed" => false,
                _ => continue,
            };
            let Some(id) = state
                .torrents
                .iter()
                .find(|(_, t)| t.lt == Some(alert.id))
                .map(|(id, _)| *id)
            else {
                // Removed, or added again meanwhile.
                continue;
            };
            if !saved {
                eprintln!(
                    "the resume data of torrent {} couldn't be saved: {}",
                    id.0, alert.message
                );
                continue;
            }
            let mut offset = 0;
            while offset < alert.data.len() {
                let chunk = Chunk::of(&alert.data, offset as u64, CHUNK_BYTES);
                offset += CHUNK_BYTES;
                state.emit(TorrentEvent::ResumeData { id, chunk });
            }
        }
    }

    /// Reports how the moves libtorrent finished went (#366). A moved torrent is added again,
    /// if ever, from its new folder, and its resume data, which holds the folder, is saved now.
    fn send_moves(&self, alerts: &[velocity_lt::AlertEntry]) {
        for alert in alerts {
            let moved = match alert.kind.as_str() {
                "storage_moved" => true,
                "storage_moved_failed" => false,
                _ => continue,
            };
            let found = {
                let mut state = self.state();
                let found = state
                    .torrents
                    .iter_mut()
                    .find(|(_, t)| t.lt == Some(alert.id))
                    .map(|(id, t)| {
                        if moved {
                            t.base.save_path = alert.message.clone();
                        }
                        *id
                    });
                if let Some(id) = found {
                    state.emit(if moved {
                        TorrentEvent::Moved {
                            id,
                            directory: PathBuf::from(&alert.message),
                        }
                    } else {
                        TorrentEvent::MoveFailed {
                            id,
                            message: clean_text(&alert.message, 300),
                        }
                    });
                }
                found
            };
            if let (true, Some(id)) = (moved, found) {
                self.ask_resume(id, alert.id);
            }
        }
    }

    /// Asks libtorrent for `lt`'s resume data, and notes when.
    fn ask_resume(&self, id: TorrentId, lt: u64) -> bool {
        if self.session.request_resume_data(lt).is_err() {
            return false;
        }
        if let Some(t) = self.state().torrents.get_mut(&id) {
            t.resume_asked = Some(Instant::now());
        }
        true
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    /// Starts queued torrents in free seeding slots, oldest in the queue first, and sends the
    /// newest seeders back to the queue when there are more than the limit.
    fn run_seed_queue(&self) {
        let (plan, lts) = {
            let state = self.state();
            let mut seeding = Vec::new();
            let mut queued = Vec::new();
            let mut lts = BTreeMap::new();
            for (id, t) in &state.torrents {
                let Some(lt) = t.lt else { continue };
                match t.finish {
                    Finish::Seeding { since } => seeding.push((*id, since)),
                    Finish::SeedQueued { since } => queued.push((*id, since)),
                    _ => continue,
                }
                lts.insert(*id, lt);
            }
            let plan = seed_queue_plan(state.settings.max_active_seeds, &seeding, &queued);
            (plan, lts)
        };
        for (ids, start) in [(plan.start, true), (plan.demote, false)] {
            for id in ids {
                let lt = lts[&id];
                let called = if start {
                    self.session.resume(lt)
                } else {
                    self.session.pause(lt)
                };
                // Refused: the next poll plans again.
                if called.is_err() {
                    continue;
                }
                let since = self.tick();
                let mut state = self.state();
                let Some(t) = state.torrents.get_mut(&id) else {
                    continue;
                };
                match (t.finish, start) {
                    (Finish::SeedQueued { .. }, true) if t.lt == Some(lt) => {
                        t.finish = Finish::Seeding { since }
                    }
                    (Finish::Seeding { .. }, false) if t.lt == Some(lt) => {
                        t.finish = Finish::SeedQueued { since }
                    }
                    // Changed meanwhile, by the user: theirs stands.
                    _ => {}
                }
            }
        }
    }

    /// Adds a torrent again once libtorrent has let go of it.
    fn add_again(&self, id: TorrentId, params: &AddParams) {
        let added = self.session.add(params);
        let mut state = self.state();
        let Some(torrent) = state.torrents.get_mut(&id) else {
            // Removed meanwhile: so is the new one.
            drop(state);
            if let Ok(lt) = added {
                self.session.remove(lt);
            }
            return;
        };
        match added {
            Ok(lt) => {
                torrent.lt = Some(lt);
                torrent.readd = None;
            }
            // The old one is still going away: the next poll tries again.
            Err(e) if e.what() == velocity_lt::DUPLICATE_TORRENT => {}
            Err(e) => {
                torrent.readd = None;
                torrent.phase =
                    Phase::Refused(format!("the torrent couldn't be added again: {}", e.what()));
            }
        }
    }

    fn poll_one(&self, seen: &Seen, lt: u64, alerts: &[velocity_lt::AlertEntry]) {
        let mut finish = seen.finish;
        let mut phase = seen.phase.clone();
        let flushed = alerts
            .iter()
            .any(|a| a.kind == "cache_flushed" && a.id == lt);
        let Ok(status) = self.session.status(lt) else {
            return;
        };
        let mut checked = None;
        let mut readd = None;
        if phase == Phase::Unchecked && status.has_metadata {
            match self.check_metadata(lt) {
                Ok((files, bytes, private)) => {
                    // Its metadata says it's private: from now on, only its own trackers (#377).
                    let trackers = if private {
                        seen.own_trackers.clone()
                    } else {
                        seen.base.trackers.clone()
                    };
                    if seen.choose_after_metadata {
                        phase = Phase::Choosing;
                    } else {
                        let priorities =
                            file_priorities(&files, &every_file(&files)).unwrap_or_default();
                        readd = Some(AddParams {
                            torrent: bytes.clone(),
                            file_priorities: priorities,
                            trackers: trackers.clone(),
                            ..seen.base.clone()
                        });
                        phase = Phase::Wanted;
                    }
                    checked = Some((files, bytes, trackers));
                }
                Err(why) => {
                    // Nothing was wanted, so nothing was written; stop it talking to peers.
                    let _ = self.session.pause(lt);
                    phase = Phase::Refused(why);
                }
            }
        }
        // With nothing wanted, libtorrent calls a torrent finished: only a chosen one is, and only
        // by a status read after it was chosen, so not in the poll that chose its files.
        let finished = seen.phase == Phase::Wanted
            && phase == Phase::Wanted
            && status.is_finished
            && status.error.is_empty();
        let (next, step) = next_step(finish, finished, flushed);
        let done = match step {
            Step::Wait => true,
            Step::Flush => self.session.flush(lt).is_ok(),
            Step::Stop => self.session.pause(lt).is_ok(),
        };
        // A step libtorrent refused is tried again at the next poll.
        if done {
            finish = next;
        }
        let partial = if seen.partial && phase == Phase::Wanted {
            self.session
                .files(lt)
                .ok()
                .map(|entries| wanted_bytes(&entries))
        } else {
            None
        };
        // Just completed and stopped: it joins the seeding queue if its policy lets it seed, or
        // stays paused if the user paused it.
        if finish == Finish::Done
            && seen.finish != Finish::Done
            && seen.seeding != (SeedPolicy::Never {})
        {
            finish = if seen.user_paused {
                Finish::SeedPaused
            } else {
                Finish::SeedQueued { since: self.tick() }
            };
        }
        if finish.may_seed() {
            let wanted = partial.map_or(
                u64::try_from(status.total_wanted).unwrap_or(0),
                |(_, total)| total,
            );
            let seeded = Duration::from_secs(u64::try_from(status.seeding_secs).unwrap_or(0));
            let uploaded = u64::try_from(status.all_time_upload).unwrap_or(0);
            if seen.seeding.done(seeded, uploaded, wanted) {
                // A seeding torrent that libtorrent didn't stop is tried again at the next poll.
                let stopped =
                    !matches!(finish, Finish::Seeding { .. }) || self.session.pause(lt).is_ok();
                if stopped {
                    finish = Finish::Done;
                }
            }
        }
        // Its files' ends first (#470), once its files are wanted and known, before it is done.
        let ends_applied = if seen.ends_first
            && seen.ends_applied != Some(lt)
            && phase == Phase::Wanted
            && status.has_metadata
            && !finish.complete()
            && self.session.set_file_ends_first(lt, true).is_ok()
        {
            Some(lt)
        } else {
            seen.ends_applied
        };
        // Just completed: its files are marked before anyone hears it completed (#469).
        let completed = finish.complete() && !seen.finish.complete();
        if completed {
            self.mark_downloaded(seen.id, lt, Path::new(&seen.base.save_path));
        }
        let mut snapshot = snapshot_of(seen.id, &status, finish, &phase);
        if let Some((done, total)) = partial {
            snapshot.progress.completed_bytes = done;
            snapshot.progress.total_bytes = Some(total);
        }
        let mut state = self.state();
        let Some(torrent) = state.torrents.get_mut(&seen.id) else {
            // Removed meanwhile.
            return;
        };
        // A choice, a pause or a policy made meanwhile changed the torrent: the next poll starts
        // from it.
        if torrent.phase != seen.phase
            || torrent.lt != Some(lt)
            || torrent.finish != seen.finish
            || torrent.seeding != seen.seeding
        {
            return;
        }
        torrent.phase = phase;
        torrent.finish = finish;
        torrent.ends_applied = ends_applied;
        if let Some((files, bytes, trackers)) = checked {
            torrent.files = Some(files);
            torrent.metadata = Some(bytes);
            // Choosing files, or more files later, adds it again with these.
            torrent.base.trackers = trackers;
        }
        if readd.is_some() {
            // Out of the session now; the next poll adds it again with its files wanted.
            torrent.lt = None;
            torrent.readd = readd;
        }
        let removed = torrent.lt.is_none();
        if torrent.last.as_ref() != Some(&snapshot) {
            torrent.last = Some(snapshot.clone());
            state.emit(TorrentEvent::Changed {
                snapshot: Box::new(snapshot),
            });
        }
        drop(state);
        if removed {
            self.session.remove(lt);
            return;
        }
        // Without metadata there is nothing to add it back from: a magnet is added again by its
        // link.
        let due = seen
            .resume_asked
            .is_none_or(|asked| asked.elapsed() >= RESUME_EVERY);
        if status.has_metadata && ((status.need_save_resume && due) || completed) {
            self.ask_resume(seen.id, lt);
        }
    }

    /// Marks a just completed torrent's files as from the internet (#469), as browsers mark their
    /// downloads, so SmartScreen and Office's protected view still warn before one opens. A
    /// torrent has no web address to name, so the mark gives the zone only. A file system without
    /// streams (FAT32, exFAT) can't hold the mark: the torrent stays completed, and the helper's
    /// log says so. Does nothing outside Windows.
    fn mark_downloaded(&self, id: TorrentId, lt: u64, folder: &Path) {
        if !cfg!(windows) {
            return;
        }
        let entries = match self.session.files(lt) {
            Ok(entries) => entries,
            Err(e) => {
                eprintln!(
                    "WARN the files of torrent {} couldn't be listed to mark them as downloaded from the internet: {}",
                    id.0,
                    e.what()
                );
                return;
            }
        };
        for path in finished_files(folder, &entries) {
            if let Err(e) = velocity_core::fs_safety::mark_from_internet(&path, None) {
                eprintln!(
                    "WARN {} couldn't be marked as downloaded from the internet: {e}",
                    path.display()
                );
            }
        }
    }

    /// Checks a magnet's metadata, now that libtorrent has it. Returns its files, its bytes and
    /// whether it is private, or why the metadata is refused.
    fn check_metadata(&self, lt: u64) -> Result<(Vec<TorrentFile>, Vec<u8>, bool), String> {
        let bytes = self
            .session
            .metadata(lt)
            .map_err(|e| format!("the torrent's metadata couldn't be read: {}", e.what()))?;
        let meta = parse_metadata(&bytes).map_err(|e| e.to_string())?;
        let listed = self
            .session
            .files(lt)
            .map_err(|e| format!("the torrent's files couldn't be read: {}", e.what()))?;
        if listed.len() != meta.files.len() {
            return Err(
                "libtorrent lists the torrent's files differently from its metadata.".into(),
            );
        }
        Ok((meta.files, bytes, meta.private))
    }
}

/// A torrent as `snapshot` reads it: its id, libtorrent's id, where it is, and its last snapshot.
type Listed = (
    TorrentId,
    Option<u64>,
    Finish,
    Phase,
    Option<TorrentSnapshot>,
);

/// The torrent engine, with its poller running.
pub struct LtEngine {
    shared: Arc<Shared>,
    poller: Option<JoinHandle<()>>,
}

impl LtEngine {
    /// Starts a session with `settings`; its torrent ids start at `first_id`.
    pub fn start(first_id: u64, settings: TorrentSettings) -> Result<Self, String> {
        // Port mapping starts with the networking, at the first torrent (#521).
        let mut portmap = PortMapTracker::default();
        portmap.reset(false, Instant::now());
        let port = listening_port(settings.listen_port);
        let session = velocity_lt::new_session(&offline(session_config(&settings, port, None)))
            .map_err(|e| format!("starting libtorrent: {}", e.what()))?;
        let shared = Arc::new(Shared {
            session,
            state: Mutex::new(State {
                next_id: first_id.max(1),
                settings,
                torrents: BTreeMap::new(),
                subscribers: Vec::new(),
                upload: Vec::new(),
                upload_total: 0,
                port,
                listen_error: None,
                portmap,
                proxy: None,
                online: false,
                dht_running: false,
            }),
            stop: AtomicBool::new(false),
            clock: AtomicU64::new(0),
        });
        let polled = Arc::clone(&shared);
        let poller = thread::Builder::new()
            .name("velocity-torrent-poller".into())
            .spawn(move || {
                while !polled.stop.load(Ordering::Relaxed) {
                    polled.poll();
                    thread::sleep(POLL_INTERVAL);
                }
            })
            .map_err(|e| format!("starting the poller: {e}"))?;
        Ok(LtEngine {
            shared,
            poller: Some(poller),
        })
    }

    /// Switches the session's networking on for the first torrent (#521); nothing once it's on.
    fn go_online(&mut self) -> Result<(), ErrorCode> {
        let config = {
            let mut state = self.shared.state();
            if state.online {
                return Ok(());
            }
            state.online = true;
            state.config()
        };
        if let Err(e) = self.shared.session.apply_config(&config) {
            self.shared.state().online = false;
            eprintln!("switching the torrent networking on: {}", e.what());
            return Err(ErrorCode::Internal);
        }
        let mut state = self.shared.state();
        let mapping = state.settings.port_mapping;
        state.portmap.reset(mapping, Instant::now());
        Ok(())
    }

    /// The TCP port libtorrent listens on, 0 before it listens.
    pub fn listen_port(&self) -> u16 {
        self.shared.session.listen_port()
    }

    /// Adds a torrent under the next id, or under `given` when an earlier engine gave it that id.
    fn add_as(
        &mut self,
        spec: TorrentSpec,
        given: Option<TorrentId>,
    ) -> Result<TorrentId, ErrorCode> {
        if let Some(id) = given {
            let state = self.shared.state();
            if id.0 == 0 || id.0 >= state.next_id || state.torrents.contains_key(&id) {
                return Err(ErrorCode::InvalidInput);
            }
        }
        let save_path = check_directory(&spec.directory)?;
        for tracker in &spec.trackers {
            check_tracker(tracker).map_err(|e| e.code())?;
        }
        if spec.choose_files && spec.files.is_some() {
            return Err(ErrorCode::InvalidInput);
        }
        spec.seeding.check()?;
        if spec.upload_limit > MAX_RATE_LIMIT || spec.download_limit > MAX_RATE_LIMIT {
            return Err(ErrorCode::InvalidInput);
        }
        self.go_online()?;
        let settings = self.shared.state().settings.clone();
        let mut base = AddParams {
            save_path,
            paused: spec.paused,
            // A magnet doesn't say whether it's private: it gets the extra trackers until its
            // metadata does (#377).
            trackers: with_extra(&spec.trackers, &settings.extra_trackers, false),
            disable_pex: !settings.peer_exchange,
            upload_limit: rate(spec.upload_limit),
            download_limit: rate(spec.download_limit),
            max_connections: i32::try_from(settings.max_peers_per_torrent).unwrap_or(i32::MAX),
            // In order (#470): kept in `base`, so adding it again keeps it.
            sequential: spec.in_order,
            ..Default::default()
        };
        let mut own_trackers = spec.trackers.clone();
        let (first, phase, files, partial, metadata) = match &spec.source {
            TorrentSource::File { path } => {
                let bytes = read_torrent_file(path)?;
                let meta = parse_torrent(&bytes).map_err(|e| e.code())?;
                base.trackers = with_extra(&spec.trackers, &settings.extra_trackers, meta.private);
                let all = every_file(&meta.files);
                let (priorities, phase, partial) = if spec.choose_files {
                    (vec![0; meta.files.len()], Phase::Choosing, false)
                } else {
                    let wanted = spec.files.clone().unwrap_or_else(|| all.clone());
                    let priorities = file_priorities(&meta.files, &wanted).map_err(|e| e.code())?;
                    (priorities, Phase::Wanted, wanted.len() < all.len())
                };
                let first = AddParams {
                    torrent: bytes.clone(),
                    file_priorities: priorities,
                    ..base.clone()
                };
                (first, phase, Some(meta.files), partial, Some(bytes))
            }
            TorrentSource::Resume {} => {
                let bytes = {
                    let mut state = self.shared.state();
                    let complete =
                        !state.upload.is_empty() && state.upload.len() as u64 == state.upload_total;
                    let bytes = std::mem::take(&mut state.upload);
                    state.upload_total = 0;
                    if !complete {
                        return Err(ErrorCode::InvalidInput);
                    }
                    bytes
                };
                // The resume data holds the choice; there is none to wait for.
                if spec.choose_files {
                    return Err(ErrorCode::InvalidInput);
                }
                let checked = check_resume_data(&bytes).map_err(|e| e.code())?;
                base.trackers = with_extra(
                    &spec.trackers,
                    &settings.extra_trackers,
                    checked.meta.private,
                );
                let priorities = match &spec.files {
                    Some(wanted) => {
                        file_priorities(&checked.meta.files, wanted).map_err(|e| e.code())?
                    }
                    // The resume data's own choice.
                    None => Vec::new(),
                };
                let first = AddParams {
                    torrent: checked.metadata.clone(),
                    resume_data: bytes,
                    file_priorities: priorities,
                    ..base.clone()
                };
                // Its phase is known once libtorrent has read the choice.
                (
                    first,
                    Phase::Wanted,
                    Some(checked.meta.files),
                    false,
                    Some(checked.metadata),
                )
            }
            TorrentSource::Magnet { uri } => {
                // Its files are chosen once its metadata is known and checked.
                if spec.files.is_some() {
                    return Err(ErrorCode::InvalidInput);
                }
                let magnet = parse_magnet(uri).map_err(|e| e.code())?;
                // Added again from its metadata later: keep the link's trackers for then.
                for tracker in &magnet.trackers {
                    if !base.trackers.contains(tracker) {
                        base.trackers.push(tracker.clone());
                    }
                    if !own_trackers.contains(tracker) {
                        own_trackers.push(tracker.clone());
                    }
                }
                let first = AddParams {
                    magnet: magnet.canonical_uri(),
                    // It wants nothing until its metadata is checked.
                    dont_download: true,
                    ..base.clone()
                };
                (first, Phase::Unchecked, None, false, None)
            }
        };
        let lt = self.shared.session.add(&first).map_err(|e| {
            if e.what() == velocity_lt::DUPLICATE_TORRENT {
                ErrorCode::FileExists
            } else {
                ErrorCode::InvalidInput
            }
        })?;
        let (phase, partial) = if let TorrentSource::Resume {} = spec.source {
            // From the files libtorrent wants now: none chosen means Choosing files.
            let entries = self.shared.session.files(lt).unwrap_or_default();
            let all = entries.iter().filter(|f| !f.pad).count();
            let wanted = entries.iter().filter(|f| !f.pad && f.priority > 0).count();
            if wanted == 0 && all > 0 {
                (Phase::Choosing, false)
            } else {
                (Phase::Wanted, wanted < all)
            }
        } else {
            (phase, partial)
        };
        let mut state = self.shared.state();
        let id = match given {
            // Given meanwhile to another torrent: this one goes.
            Some(id) if state.torrents.contains_key(&id) => {
                drop(state);
                self.shared.session.remove(lt);
                return Err(ErrorCode::InvalidInput);
            }
            Some(id) => id,
            None => {
                state.next_id += 1;
                TorrentId(state.next_id - 1)
            }
        };
        state.torrents.insert(
            id,
            Torrent {
                lt: Some(lt),
                finish: Finish::No,
                phase,
                files,
                partial,
                choose_after_metadata: spec.choose_files,
                seeding: spec.seeding,
                base,
                metadata,
                readd: None,
                last: None,
                resume_asked: None,
                user_paused: spec.paused,
                own_trackers,
                ends_first: spec.ends_first,
                ends_applied: None,
            },
        );
        Ok(id)
    }
}

impl TorrentEngine for LtEngine {
    fn version(&self) -> Result<String, ErrorCode> {
        Ok(velocity_lt::version())
    }

    fn set_settings(&mut self, settings: TorrentSettings) -> Result<(), ErrorCode> {
        settings.check()?;
        let (moved, rebound, port) = {
            let state = self.shared.state();
            let moved = state.settings.listen_port != settings.listen_port;
            // Another adapter: connections already open on the old one close too (#560).
            let rebound = state.settings.network_adapter != settings.network_adapter;
            // Another setting changed: a random port picked before stays.
            let port = if moved {
                listening_port(settings.listen_port)
            } else {
                state.port
            };
            (moved, rebound, port)
        };
        let config = {
            let state = self.shared.state();
            state.config_for(&settings, port, state.proxy.as_ref())
        };
        self.shared
            .session
            .apply_config(&config)
            .map_err(|_| ErrorCode::InvalidInput)?;
        if rebound {
            self.shared
                .session
                .reconnect_peers()
                .map_err(|_| ErrorCode::Internal)?;
        }
        let mut state = self.shared.state();
        state.port = port;
        let old = &state.settings;
        let mapping = moved || old.port_mapping != settings.port_mapping;
        if moved {
            state.listen_error = None;
        }
        if mapping {
            let on = settings.port_mapping && state.online;
            state.portmap.reset(on, Instant::now());
        }
        state.settings = settings;
        Ok(())
    }

    fn set_proxy(&mut self, proxy: Option<Proxy>) -> Result<(), ErrorCode> {
        if let Some(proxy) = &proxy {
            proxy.check()?;
        }
        let config = {
            let state = self.shared.state();
            state.config_for(&state.settings, state.port, proxy.as_ref())
        };
        self.shared
            .session
            .apply_config(&config)
            .map_err(|_| ErrorCode::InvalidInput)?;
        self.shared.state().proxy = proxy;
        Ok(())
    }

    fn add(&mut self, spec: TorrentSpec) -> Result<TorrentId, ErrorCode> {
        self.add_as(spec, None)
    }

    fn restore(&mut self, id: TorrentId, spec: TorrentSpec) -> Result<(), ErrorCode> {
        self.add_as(spec, Some(id)).map(|_| ())
    }

    fn pause(&mut self, id: TorrentId) -> Result<(), ErrorCode> {
        match self.shared.lt_of(id)? {
            (_, Finish::Done) => Err(ErrorCode::InvalidState),
            (lt, finish) => {
                self.shared
                    .session
                    .pause(lt)
                    .map_err(|_| ErrorCode::NotFound)?;
                self.shared.set_user_paused(id, true);
                if finish.may_seed() {
                    self.shared.set_finish(id, lt, Finish::SeedPaused);
                }
                Ok(())
            }
        }
    }

    fn resume(&mut self, id: TorrentId) -> Result<(), ErrorCode> {
        let resumed = match self.shared.lt_of(id)? {
            // A completed torrent seeds again through `set_seeding`.
            (_, Finish::Done) => Err(ErrorCode::InvalidState),
            // Back in the seeding queue, which starts it when a slot is free.
            (lt, Finish::SeedPaused) => {
                let since = self.shared.tick();
                self.shared.set_finish(id, lt, Finish::SeedQueued { since });
                Ok(())
            }
            (_, Finish::Seeding { .. } | Finish::SeedQueued { .. }) => Ok(()),
            (lt, _) => self
                .shared
                .session
                .resume(lt)
                .map_err(|_| ErrorCode::NotFound),
        };
        if resumed.is_ok() {
            self.shared.set_user_paused(id, false);
        }
        resumed
    }

    fn remove(&mut self, id: TorrentId) -> Result<(), ErrorCode> {
        let lt = {
            let mut state = self.shared.state();
            let torrent = state.torrents.remove(&id).ok_or(ErrorCode::NotFound)?;
            state.emit(TorrentEvent::Removed { id });
            torrent.lt
        };
        // The bridge never deletes files.
        if let Some(lt) = lt {
            self.shared.session.remove(lt);
        }
        Ok(())
    }

    fn move_storage(&mut self, id: TorrentId, directory: PathBuf) -> Result<(), ErrorCode> {
        // The same checks as a new torrent's folder: absolute, there, and a folder.
        let save_path = check_directory(&directory)?;
        let lt = {
            let state = self.shared.state();
            let torrent = state.torrents.get(&id).ok_or(ErrorCode::NotFound)?;
            match (torrent.lt, &torrent.files, &torrent.readd) {
                (Some(lt), Some(_), None) => lt,
                _ => return Err(ErrorCode::InvalidState),
            }
        };
        // libtorrent moves it in the background, never over a taken name; `storage_moved` or
        // `storage_moved_failed` follows ([`Shared::send_moves`]).
        self.shared
            .session
            .move_storage(lt, &save_path)
            .map_err(|_| ErrorCode::InvalidState)
    }

    fn set_files(&mut self, id: TorrentId, wanted: Vec<u32>) -> Result<(), ErrorCode> {
        let (lt, files, phase, finish) = {
            let state = self.shared.state();
            let torrent = state.torrents.get(&id).ok_or(ErrorCode::NotFound)?;
            match (&torrent.phase, &torrent.files, torrent.lt) {
                (Phase::Choosing | Phase::Wanted, Some(files), Some(lt)) => {
                    (lt, files.clone(), torrent.phase.clone(), torrent.finish)
                }
                _ => return Err(ErrorCode::InvalidState),
            }
        };
        let priorities = file_priorities(&files, &wanted).map_err(|e| e.code())?;
        let partial = wanted.len() < every_file(&files).len();
        // A torrent that wanted nothing, or that completed and stopped, has dropped its peers: it
        // goes out of the session and comes back with its files, and finds peers as a new one
        // does. libtorrent checks the files already on disk then.
        if phase == Phase::Choosing || finish.complete() {
            {
                let mut state = self.shared.state();
                let torrent = state.torrents.get_mut(&id).ok_or(ErrorCode::NotFound)?;
                if torrent.phase != phase || torrent.lt != Some(lt) {
                    return Err(ErrorCode::InvalidState);
                }
                let metadata = torrent.metadata.clone().ok_or(ErrorCode::InvalidState)?;
                torrent.readd = Some(AddParams {
                    torrent: metadata,
                    file_priorities: priorities,
                    ..torrent.base.clone()
                });
                torrent.lt = None;
                torrent.phase = Phase::Wanted;
                torrent.finish = Finish::No;
                torrent.partial = partial;
            }
            self.shared.session.remove(lt);
            return Ok(());
        }
        self.shared
            .session
            .set_file_priorities(lt, &priorities)
            .map_err(|_| ErrorCode::NotFound)?;
        let mut state = self.shared.state();
        if let Some(torrent) = state.torrents.get_mut(&id) {
            torrent.partial = partial;
        }
        Ok(())
    }

    fn metadata(&self, id: TorrentId, offset: u64) -> Result<Chunk, ErrorCode> {
        let (lt, _) = self.shared.lt_of(id)?;
        let bytes = self
            .shared
            .session
            .metadata(lt)
            .map_err(|_| ErrorCode::InvalidState)?;
        Ok(Chunk::of(&bytes, offset, CHUNK_BYTES))
    }

    fn set_seeding(&mut self, id: TorrentId, seeding: SeedPolicy) -> Result<(), ErrorCode> {
        seeding.check()?;
        let since = self.shared.tick();
        let mut state = self.shared.state();
        let torrent = state.torrents.get_mut(&id).ok_or(ErrorCode::NotFound)?;
        torrent.seeding = seeding;
        // A completed torrent may seed again: the poller checks the new policy before the queue
        // starts it. One seeding under a policy now met is stopped by the poller.
        if torrent.finish == Finish::Done && seeding != (SeedPolicy::Never {}) {
            torrent.finish = Finish::SeedQueued { since };
        }
        Ok(())
    }

    fn upload(&mut self, chunk: Chunk) -> Result<(), ErrorCode> {
        let bytes = chunk.bytes().map_err(|_| ErrorCode::InvalidInput)?;
        let mut state = self.shared.state();
        if chunk.offset == 0 {
            state.upload.clear();
            state.upload_total = chunk.total;
        }
        let fits = chunk.total <= MAX_RESUME_BYTES as u64
            && chunk.total == state.upload_total
            && chunk.offset == state.upload.len() as u64
            && (state.upload.len() + bytes.len()) as u64 <= chunk.total;
        if !fits {
            state.upload = Vec::new();
            state.upload_total = 0;
            return Err(ErrorCode::InvalidInput);
        }
        state.upload.extend(bytes);
        Ok(())
    }

    fn save_resume(&mut self) -> Result<Vec<TorrentId>, ErrorCode> {
        let torrents: Vec<(TorrentId, u64)> = self
            .shared
            .state()
            .torrents
            .iter()
            .filter_map(|(id, t)| t.lt.map(|lt| (*id, lt)))
            .collect();
        Ok(torrents
            .into_iter()
            .filter(|(_, lt)| {
                self.shared
                    .session
                    .status(*lt)
                    .is_ok_and(|s| s.has_metadata)
            })
            .filter(|(id, lt)| self.shared.ask_resume(*id, *lt))
            .map(|(id, _)| id)
            .collect())
    }

    fn set_limits(&mut self, id: TorrentId, upload: u64, download: u64) -> Result<(), ErrorCode> {
        if upload > MAX_RATE_LIMIT || download > MAX_RATE_LIMIT {
            return Err(ErrorCode::InvalidInput);
        }
        let (lt, _) = self.shared.lt_of(id)?;
        self.shared
            .session
            .set_limits(lt, rate(upload), rate(download))
            .map_err(|_| ErrorCode::NotFound)?;
        // Kept for when the torrent is added again.
        if let Some(t) = self.shared.state().torrents.get_mut(&id) {
            t.base.upload_limit = rate(upload);
            t.base.download_limit = rate(download);
        }
        Ok(())
    }

    fn set_order(
        &mut self,
        id: TorrentId,
        in_order: bool,
        ends_first: bool,
    ) -> Result<(), ErrorCode> {
        let (lt, _) = self.shared.lt_of(id)?;
        self.shared
            .session
            .set_sequential(lt, in_order)
            .map_err(|_| ErrorCode::NotFound)?;
        if !ends_first {
            // Back to the files' priorities; without metadata there is nothing to put back.
            let _ = self.shared.session.set_file_ends_first(lt, false);
        }
        // Kept for when it is added again; the poll puts the ends first.
        if let Some(t) = self.shared.state().torrents.get_mut(&id) {
            t.base.sequential = in_order;
            t.ends_first = ends_first;
            t.ends_applied = None;
        }
        Ok(())
    }

    fn trackers(&self, id: TorrentId) -> Result<Vec<TrackerStatus>, ErrorCode> {
        let (lt, _) = self.shared.lt_of(id)?;
        let entries = self
            .shared
            .session
            .trackers(lt)
            .map_err(|_| ErrorCode::NotFound)?;
        Ok(entries.iter().map(tracker_status).collect())
    }

    fn reannounce(&mut self, id: TorrentId) -> Result<(), ErrorCode> {
        let (lt, _) = self.shared.lt_of(id)?;
        self.shared
            .session
            .force_reannounce(lt)
            .map_err(|_| ErrorCode::NotFound)
    }

    fn peers(&self, id: TorrentId) -> Result<Vec<PeerStatus>, ErrorCode> {
        let (lt, _) = self.shared.lt_of(id)?;
        let entries = self
            .shared
            .session
            .peers(lt)
            .map_err(|_| ErrorCode::NotFound)?;
        Ok(entries.iter().map(peer_status).collect())
    }

    fn network(&self) -> Result<NetworkStatus, ErrorCode> {
        let listen_port = self.shared.session.listen_port();
        let state = self.shared.state();
        // libtorrent moves on to the next free port when the one asked is taken; that stays,
        // and is said (PO decision on #62).
        let moved = (listen_port != 0 && listen_port != state.port).then(|| {
            format!(
                "port {} couldn't be opened; listening on {listen_port}",
                state.port
            )
        });
        let listen_error = state.listen_error.clone().or(moved);
        let port_mapping = state.portmap.state(Instant::now());
        let chosen = state.settings.network_adapter.clone();
        // The adapters are the system's to list, with no lock held.
        drop(state);
        let adapters = match &chosen {
            Some(_) => velocity_core::adapters::network_adapters().unwrap_or_default(),
            None => Vec::new(),
        };
        Ok(NetworkStatus {
            listen_port,
            listen_error,
            port_mapping,
            adapter_missing: adapter_missing(chosen.as_deref(), &adapters),
        })
    }

    fn snapshot(&self) -> Result<Vec<TorrentSnapshot>, ErrorCode> {
        let torrents: Vec<Listed> = self
            .shared
            .state()
            .torrents
            .iter()
            .map(|(id, t)| (*id, t.lt, t.finish, t.phase.clone(), t.last.clone()))
            .collect();
        Ok(torrents
            .into_iter()
            .filter_map(|(id, lt, finish, phase, last)| match lt {
                Some(lt) => {
                    let status = self.shared.session.status(lt).ok()?;
                    Some(snapshot_of(id, &status, finish, &phase))
                }
                // Being added again: its last state stands.
                None => last,
            })
            .collect())
    }

    fn subscribe(&mut self) -> Receiver<TorrentEvent> {
        let (tx, rx) = channel();
        self.shared.state().subscribers.push(tx);
        rx
    }
}

impl Drop for LtEngine {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(poller) = self.poller.take() {
            let _ = poller.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Port 0 ("any") picks a port libtorrent can open for TCP and for UDP (uTP), on IPv4 and,
    /// where this computer has it, IPv6 (#438). Windows reserves port ranges per protocol: a free
    /// TCP port can be a reserved UDP one, and libtorrent then can't listen at all.
    #[test]
    fn a_port_picked_for_any_can_be_opened_for_tcp_and_udp() {
        let ipv6 = std::net::TcpListener::bind(("::", 0)).is_ok();
        for _ in 0..500 {
            let port = listening_port(0);
            assert_ne!(port, 0);
            assert!(
                std::net::TcpListener::bind(("0.0.0.0", port)).is_ok()
                    && std::net::UdpSocket::bind(("0.0.0.0", port)).is_ok(),
                "port {port} can't be opened for both TCP and UDP on IPv4"
            );
            if ipv6 {
                assert!(
                    std::net::TcpListener::bind(("::", port)).is_ok()
                        && std::net::UdpSocket::bind(("::", port)).is_ok(),
                    "port {port} can't be opened for both TCP and UDP on IPv6"
                );
            }
        }
    }

    /// The choice itself, with made-up candidates: a port that can't be opened for both is
    /// passed over, and after `tries` misses it gives up with 0 (#438).
    #[test]
    fn a_candidate_that_cant_be_opened_for_both_is_passed_over() {
        let mut offered = vec![56754, 56755, 50100].into_iter();
        let reserved_for_udp = |p: u16| (56700..56800).contains(&p);
        assert_eq!(
            pick_port(|| offered.next(), |p| !reserved_for_udp(p), 8),
            50100
        );
        let mut never = std::iter::repeat(56754_u16);
        assert_eq!(pick_port(|| never.next(), |p| !reserved_for_udp(p), 8), 0);
        assert_eq!(pick_port(|| None, |_| true, 8), 0);
    }

    #[test]
    fn a_private_torrent_gets_only_its_own_trackers() {
        let own = vec!["http://own.test/announce".to_owned()];
        let extra = vec![
            "udp://extra.test:1".to_owned(),
            "http://own.test/announce".to_owned(),
        ];
        assert_eq!(
            with_extra(&own, &extra, false),
            vec!["http://own.test/announce", "udp://extra.test:1"]
        );
        assert_eq!(with_extra(&own, &extra, true), own);
    }

    fn status(state: u8) -> TorrentStatus {
        TorrentStatus {
            state,
            has_metadata: true,
            total_wanted: 100,
            total_wanted_done: 40,
            download_rate: 7,
            num_peers: 2,
            num_seeds: 1,
            name: "album".into(),
            info_hash_v1: "a".repeat(40),
            ..Default::default()
        }
    }

    /// V1's `session_settings_follow_the_user_settings`, with V2's port.
    #[test]
    fn the_session_follows_the_settings() {
        let c = session_config(&TorrentSettings::default(), 6890, None);
        assert_eq!(c.listen_interfaces, "0.0.0.0:6890,[::]:6890");
        assert!(!c.enable_upnp && !c.enable_natpmp, "port mapping is opt-in");
        assert_eq!((c.upload_rate_limit, c.download_rate_limit), (0, 0));
        assert_eq!(c.dht_bootstrap_nodes, "", "libtorrent's own default nodes");
        let c = session_config(
            &TorrentSettings {
                dht_bootstrap_nodes: vec!["a.test:1".into(), "[2001:db8::1]:2".into()],
                ..TorrentSettings::default()
            },
            6890,
            None,
        );
        assert_eq!(c.dht_bootstrap_nodes, "a.test:1,[2001:db8::1]:2");
        let c = session_config(
            &TorrentSettings {
                listen_port: 0,
                port_mapping: true,
                dht: false,
                upload_limit: 262_144,
                download_limit: 1024,
                ..TorrentSettings::default()
            },
            41_000,
            None,
        );
        // A random port is picked first, and is the same on every interface.
        assert_eq!(c.listen_interfaces, "0.0.0.0:41000,[::]:41000");
        assert!(c.enable_upnp && c.enable_natpmp && !c.enable_dht);
        assert_eq!(
            (c.upload_rate_limit, c.download_rate_limit),
            (262_144, 1024)
        );
        assert_eq!(c.outgoing_interfaces, "", "any adapter");
    }

    /// #521 (PO decision): until a torrent is added, the session listens nowhere and starts no
    /// DHT, local peer discovery or port mapping, so the app contacts nothing for torrents.
    #[test]
    fn a_session_without_torrents_has_no_networking() {
        let settings = TorrentSettings {
            local_peer_discovery: true,
            port_mapping: true,
            ..TorrentSettings::default()
        };
        let c = offline(session_config(&settings, 6890, None));
        assert_eq!(c.listen_interfaces, "", "no listen socket");
        assert!(!c.enable_dht && !c.enable_lsd && !c.enable_upnp && !c.enable_natpmp);
        // The rest stays as set, ready for the first torrent.
        assert_eq!(c.user_agent, user_agent());
        assert_eq!(c.dht_bootstrap_nodes, "");
    }

    /// One network adapter (#471): torrents listen and connect through it only.
    #[test]
    fn a_chosen_adapter_is_the_only_one_listened_on_and_connected_through() {
        let c = session_config(
            &TorrentSettings {
                network_adapter: Some("{921A8483-F16D-4CC1-959B-8A85B6BFEC1C}".into()),
                ..TorrentSettings::default()
            },
            6890,
            None,
        );
        assert_eq!(
            c.listen_interfaces,
            "{921A8483-F16D-4CC1-959B-8A85B6BFEC1C}:6890"
        );
        assert_eq!(
            c.outgoing_interfaces,
            "{921A8483-F16D-4CC1-959B-8A85B6BFEC1C}"
        );
    }

    /// The status says when the chosen adapter is gone or not connected (#471): libtorrent then
    /// listens nowhere and says nothing itself.
    #[test]
    fn a_chosen_adapter_that_is_gone_or_down_is_reported() {
        let adapter = |id: &str, up: bool| velocity_core::adapters::NetworkAdapter {
            id: id.into(),
            name: id.into(),
            up,
        };
        let list = [adapter("tun0", true), adapter("wg0", false)];
        assert_eq!(adapter_missing(None, &list), None, "any adapter");
        assert_eq!(adapter_missing(Some("tun0"), &list), None);
        assert_eq!(
            adapter_missing(Some("wg0"), &list),
            Some("wg0".to_owned()),
            "not connected"
        );
        assert_eq!(
            adapter_missing(Some("tap9"), &list),
            Some("tap9".to_owned()),
            "gone"
        );
    }

    #[test]
    fn a_random_port_is_one_free_port_picked_up_front() {
        assert_eq!(listening_port(6890), 6890);
        let picked = listening_port(0);
        assert_ne!(picked, 0);
        // Free when picked: something can listen on it on every interface.
        assert!(std::net::TcpListener::bind(("0.0.0.0", picked)).is_ok());
    }

    /// V1's `tracker_errors_are_shown…` shows a tracker redacted, with its message; untrusted
    /// text is cleaned.
    #[test]
    fn a_tracker_is_shown_redacted_with_its_state_and_a_clean_message() {
        let url = "http://t.test:2710/a1b2c3secret/announce";
        let entry = |working, updating, fails, message: &str| TrackerEntry {
            url: url.into(),
            tier: 1,
            working,
            updating,
            fails,
            message: message.into(),
            next_announce_secs: 30,
            scrape_complete: 4,
            scrape_incomplete: -1,
        };
        let failing = tracker_status(&entry(false, false, 2, &format!("{url} offline\n\u{7}")));
        assert_eq!(failing.url, "http://t.test:2710/…");
        assert_eq!(failing.state, TrackerState::Error);
        assert_eq!(failing.fails, 2);
        let message = failing.message.unwrap();
        assert!(!message.contains("secret"), "{message}");
        assert!(!message.chars().any(char::is_control), "{message:?}");
        assert!(message.contains("offline"), "{message}");
        assert_eq!((failing.seeds, failing.peers), (Some(4), None));
        assert_eq!(failing.next_announce_secs, Some(30));
        assert_eq!(
            tracker_status(&entry(true, false, 0, "")).state,
            TrackerState::Working
        );
        assert_eq!(tracker_status(&entry(true, false, 0, "")).message, None);
        assert_eq!(
            tracker_status(&entry(false, true, 0, "")).state,
            TrackerState::Updating
        );
        assert_eq!(
            tracker_status(&entry(false, false, 0, "")).state,
            TrackerState::NotContacted
        );
        let unscheduled = TrackerEntry {
            next_announce_secs: -1,
            ..entry(true, false, 0, "")
        };
        assert_eq!(tracker_status(&unscheduled).next_announce_secs, None);
        // A long message is cut.
        let long = tracker_status(&entry(false, false, 1, &"x".repeat(5000)));
        assert!(long.message.unwrap().chars().count() <= 300);
    }

    #[test]
    fn a_peer_is_shown_with_what_it_says_of_itself_cleaned() {
        let p = peer_status(&PeerEntry {
            ip: "127.0.0.1".into(),
            port: 6890,
            download_rate: 10,
            upload_rate: -1,
            seed: true,
            am_choking: false,
            peer_choking: false,
            progress: 0.5004,
            client: format!("evil\u{1b}[31m{}", "z".repeat(200)),
        });
        assert_eq!((p.ip.as_str(), p.port), ("127.0.0.1", 6890));
        assert_eq!((p.download_speed_bps, p.upload_speed_bps), (10, 0));
        assert!(p.seed);
        assert_eq!(p.progress_permille, 500);
        assert!(!p.client.chars().any(char::is_control), "{:?}", p.client);
        assert!(p.client.chars().count() <= 64);
        // Progress outside 0 to 1 is untrusted too.
        let odd = peer_status(&PeerEntry {
            progress: f32::NAN,
            ..Default::default()
        });
        assert_eq!(odd.progress_permille, 0);
        let over = peer_status(&PeerEntry {
            progress: 7.0,
            ..Default::default()
        });
        assert_eq!(over.progress_permille, 1000);
    }

    #[test]
    fn the_peer_id_prefix_is_v2s_own() {
        assert_eq!(peer_fingerprint("0.1.0"), "-VD0100-");
        assert_eq!(peer_fingerprint("1.2.3"), "-VD1230-");
        // A part with two digits doesn't fit Azureus style; it becomes 0, as in V1.
        assert_eq!(peer_fingerprint("10.0.1"), "-VD0010-");
        assert_eq!(peer_fingerprint("x"), "-VD0000-");
        assert!(user_agent().starts_with("Apollo Download Manager/"));
    }

    #[test]
    fn libtorrent_states_map_to_v2_statuses() {
        let id = TorrentId(1);
        let cases = [
            (state::CHECKING_FILES, DownloadStatus::Verifying),
            (state::CHECKING_RESUME_DATA, DownloadStatus::Verifying),
            (
                state::DOWNLOADING_METADATA,
                DownloadStatus::FetchingMetadata,
            ),
            (state::DOWNLOADING, DownloadStatus::Downloading),
            (state::FINISHED, DownloadStatus::Verifying),
            (state::SEEDING, DownloadStatus::Verifying),
        ];
        for (state, want) in cases {
            assert_eq!(
                snapshot_of(id, &status(state), Finish::No, &Phase::Wanted).status,
                want,
                "{state}"
            );
        }
        let paused = TorrentStatus {
            paused: true,
            ..status(state::DOWNLOADING)
        };
        assert_eq!(
            snapshot_of(id, &paused, Finish::No, &Phase::Wanted).status,
            DownloadStatus::Paused
        );
        // Completed only once flushed and stopped, whatever libtorrent says about pausing.
        assert_eq!(
            snapshot_of(
                id,
                &status(state::SEEDING),
                Finish::Flushing,
                &Phase::Wanted
            )
            .status,
            DownloadStatus::Verifying
        );
        assert_eq!(
            snapshot_of(id, &paused, Finish::Done, &Phase::Wanted).status,
            DownloadStatus::Completed
        );
    }

    /// Flush before complete: a finished torrent is flushed first, stopped only once libtorrent
    /// says the flush is done, and never completed straight away.
    #[test]
    fn a_finished_torrent_is_flushed_before_it_completes() {
        assert_eq!(
            next_step(Finish::No, false, false),
            (Finish::No, Step::Wait)
        );
        assert_eq!(
            next_step(Finish::No, true, false),
            (Finish::Flushing, Step::Flush)
        );
        // The flush alert can come in the same poll that sees the torrent finished: it is for an
        // earlier flush, if any, so the torrent still flushes first.
        assert_eq!(
            next_step(Finish::No, true, true),
            (Finish::Flushing, Step::Flush)
        );
        assert_eq!(
            next_step(Finish::Flushing, true, false),
            (Finish::Flushing, Step::Wait)
        );
        assert_eq!(
            next_step(Finish::Flushing, true, true),
            (Finish::Done, Step::Stop)
        );
        assert_eq!(
            next_step(Finish::Done, true, true),
            (Finish::Done, Step::Wait)
        );
    }

    /// File choice and magnets (#62): what V2 knows of the files decides the status.
    #[test]
    fn the_files_phase_decides_metadata_choosing_and_refused_statuses() {
        let id = TorrentId(1);
        let downloading = status(state::DOWNLOADING);
        let s = snapshot_of(id, &downloading, Finish::No, &Phase::Unchecked);
        assert_eq!(
            s.status,
            DownloadStatus::FetchingMetadata,
            "until it is checked"
        );
        let s = snapshot_of(id, &downloading, Finish::No, &Phase::Choosing);
        assert_eq!(s.status, DownloadStatus::ChoosingFiles);
        assert_eq!(s.progress.total_bytes, None, "nothing chosen yet");
        let s = snapshot_of(
            id,
            &downloading,
            Finish::No,
            &Phase::Refused("unsafe".into()),
        );
        assert_eq!(s.status, DownloadStatus::Failed);
        let refusal = s.error.unwrap();
        assert_eq!(refusal.message, "unsafe");
        assert_eq!(refusal.detail, None, "a refusal is in the app's own words");
        // A pause shows as such in every phase but a refusal.
        let paused = TorrentStatus {
            paused: true,
            ..status(state::DOWNLOADING)
        };
        for phase in [Phase::Unchecked, Phase::Choosing, Phase::Wanted] {
            let s = snapshot_of(id, &paused, Finish::No, &phase);
            assert_eq!(s.status, DownloadStatus::Paused, "{phase:?}");
        }
    }

    /// A partial choice counts only the wanted files' bytes, never a whole v1 piece's.
    #[test]
    fn a_partial_choice_counts_only_the_wanted_files() {
        let f = |size: i64, done: i64, priority: u8, pad: bool| FileEntry {
            path: String::new(),
            size,
            done,
            priority,
            pad,
        };
        let entries = [
            f(100, 100, 4, false),
            f(50, 50, 0, false),
            f(10, 0, 4, true),
            f(70, 30, 4, false),
        ];
        assert_eq!(wanted_bytes(&entries), (130, 170));
        // libtorrent's counts are untrusted: more done than the file holds counts as the file.
        assert_eq!(wanted_bytes(&[f(10, 99, 4, false)]), (10, 10));
    }

    #[test]
    fn every_file_but_the_padding_is_wanted_by_default() {
        let f = |index: u32, pad: bool| TorrentFile {
            index,
            path: vec![format!("f{index}")],
            length: 1,
            pad,
        };
        assert_eq!(every_file(&[f(1, false), f(2, true), f(3, false)]), [1, 3]);
    }

    #[test]
    fn an_error_fails_the_torrent_in_plain_words_with_libtorrent_s_text_behind_them() {
        // #252: known causes in plain words, in Linux's and Windows' wording; libtorrent's own
        // text goes to the detail.
        for (raw, plain) in [
            ("No space left on device", "There is not enough disk space."),
            (
                "There is not enough space on the disk.",
                "There is not enough disk space.",
            ),
            ("Permission denied", "isn't allowed to write"),
            ("Access is denied.", "isn't allowed to write"),
            ("No such file or directory", "is no longer there"),
            (
                "The system cannot find the path specified.",
                "is no longer there",
            ),
            (
                "torrent file has an unexpected bencoding",
                "The torrent stopped because of an error.",
            ),
        ] {
            let failed = TorrentStatus {
                error: raw.into(),
                ..status(state::DOWNLOADING)
            };
            let s = snapshot_of(TorrentId(1), &failed, Finish::Done, &Phase::Wanted);
            assert_eq!(s.status, DownloadStatus::Failed, "{raw}");
            let error = s.error.unwrap();
            assert!(error.message.contains(plain), "{raw}: {}", error.message);
            assert_eq!(error.detail.as_deref(), Some(raw));
            assert!(!error.retryable, "{raw}");
        }
    }

    #[test]
    fn a_snapshot_carries_progress_names_and_hashes() {
        let s = snapshot_of(
            TorrentId(4),
            &status(state::DOWNLOADING),
            Finish::No,
            &Phase::Wanted,
        );
        assert_eq!(s.name.as_deref(), Some("album"));
        assert_eq!(s.info_hash_v1.as_deref(), Some("a".repeat(40).as_str()));
        assert_eq!(s.info_hash_v2, None, "no v2 hash is made up");
        assert_eq!(s.progress.completed_bytes, 40);
        assert_eq!(s.progress.total_bytes, Some(100));
        assert_eq!((s.peers, s.seeds, s.progress.connections), (2, 1, 2));
        let magnet = TorrentStatus {
            has_metadata: false,
            name: String::new(),
            ..status(state::DOWNLOADING_METADATA)
        };
        let s = snapshot_of(TorrentId(4), &magnet, Finish::No, &Phase::Unchecked);
        assert_eq!((s.name, s.progress.total_bytes), (None, None));
    }

    /// Seeding (#62): what each place after completion shows, with libtorrent's totals.
    #[test]
    fn a_completed_torrent_shows_its_seeding_and_no_stale_speeds() {
        let s = TorrentStatus {
            upload_rate: 50,
            download_rate: 3,
            all_time_upload: 300,
            seeding_secs: 9,
            ..status(state::SEEDING)
        };
        let at = |finish| snapshot_of(TorrentId(1), &s, finish, &Phase::Wanted);
        let seeding = at(Finish::Seeding { since: 0 });
        assert_eq!(seeding.status, DownloadStatus::Seeding);
        assert_eq!(seeding.progress.upload_speed_bps, 50);
        assert_eq!((seeding.uploaded_bytes, seeding.seeding_secs), (300, 9));
        assert!(!seeding.seed_queued);
        let queued = at(Finish::SeedQueued { since: 0 });
        assert_eq!(
            (queued.status, queued.seed_queued),
            (DownloadStatus::Completed, true)
        );
        assert_eq!(at(Finish::SeedPaused).status, DownloadStatus::Paused);
        assert_eq!(at(Finish::Done).status, DownloadStatus::Completed);
        // Stopped, libtorrent's averaged rates still fall for a while: a stopped torrent moves
        // nothing, so it shows no speed.
        for stopped in [
            Finish::Done,
            Finish::SeedQueued { since: 0 },
            Finish::SeedPaused,
        ] {
            let p = at(stopped).progress;
            assert_eq!(
                (p.upload_speed_bps, p.download_speed_bps),
                (0, 0),
                "{stopped:?}"
            );
            // Its totals stay.
            assert_eq!(at(stopped).uploaded_bytes, 300);
        }
    }

    #[test]
    fn a_folder_must_exist_be_absolute_and_not_a_link() {
        assert_eq!(
            check_directory(Path::new("relative")),
            Err(ErrorCode::InvalidPath)
        );
        let dir = std::env::temp_dir().join(format!("v2-torrent-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(check_directory(&dir), Err(ErrorCode::DestinationMissing));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(check_directory(&dir).is_ok());
        let file = dir.join("f");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(check_directory(&file), Err(ErrorCode::InvalidPath));
        // Creating a link needs extra rights on Windows, so this part runs on Unix.
        #[cfg(unix)]
        {
            let link = dir.join("link");
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            assert_eq!(check_directory(&link), Err(ErrorCode::InvalidPath));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_oversized_torrent_file_is_refused_unread() {
        let dir = std::env::temp_dir().join(format!("v2-torrent-big-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.torrent");
        std::fs::write(&big, vec![b'd'; MAX_TORRENT_BYTES + 1]).unwrap();
        assert_eq!(read_torrent_file(&big), Err(ErrorCode::InvalidInput));
        assert_eq!(
            read_torrent_file(&dir.join("none")),
            Err(ErrorCode::NotFound)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Mark of the Web (#469): only the whole, wanted files a torrent has inside its folder are
    /// marked, reached through plain folders; libtorrent's paths are checked like any other.
    #[test]
    fn only_a_torrents_whole_wanted_files_inside_its_folder_are_marked() {
        let dir = std::env::temp_dir().join(format!("v2-torrent-mark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("t/sub")).unwrap();
        let entry = |path: PathBuf, done: i64, priority: u8, pad: bool| FileEntry {
            path: path.to_string_lossy().into_owned(),
            size: 4,
            done,
            priority,
            pad,
        };
        let entries = vec![
            entry(dir.join("t/a.bin"), 4, 4, false),
            entry(dir.join("t/sub/b.bin"), 4, 1, false),
            entry(dir.join("t/skipped.bin"), 4, 0, false),
            entry(dir.join("t/partial.bin"), 2, 4, false),
            entry(dir.join("t/.pad/0"), 4, 4, true),
            entry(dir.join("t/../../outside.bin"), 4, 4, false),
            entry(std::env::temp_dir().join("elsewhere.bin"), 4, 4, false),
        ];
        // Creating a link needs extra rights on Windows, so this part runs on Unix.
        #[cfg(unix)]
        let entries = {
            std::os::unix::fs::symlink(std::env::temp_dir(), dir.join("t/link")).unwrap();
            [entries, vec![entry(dir.join("t/link/c.bin"), 4, 4, false)]].concat()
        };
        assert_eq!(
            finished_files(&dir, &entries),
            [dir.join("t/a.bin"), dir.join("t/sub/b.bin")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
