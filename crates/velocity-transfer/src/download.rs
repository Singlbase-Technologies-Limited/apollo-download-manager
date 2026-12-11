//! The downloader (#37, #41): one file over HTTP(S), with a probe that is also the first segment
//! and decides between ranges, sequential ranges and one stream (docs/ENGINE_INTERNALS.md), static
//! parallel segments when ranges work, retries with waits and stall detection (#48), and a finish
//! that never replaces an existing file. Every answer after the first must be about the same file
//! (#45): a changed file starts the download over once. Connections are adaptive (#47), and a
//! checksum or trusted piece hashes are checked before the file is renamed into place (#46).
//!
//! The byte rules (`.claude/rules/transfer-engine.md`, research report sections 5.1 and 5.2):
//! - a byte is accepted only from the segment that owns it, at its own offset, once;
//! - a response that isn't exactly what was asked for is aborted before any body byte is written;
//! - every received byte is either written or counted as wasted;
//! - the file is renamed into place only after its coverage is complete and synced to disk.
//!
//! The retry rules (#48, [`RetryPolicy`]): a failure worth retrying frees its connection for a
//! wait, then a new lease takes the rest; the download fails after too many failures in a row
//! with no new byte; a stall counts only time without bytes from the network, never time spent
//! waiting for the disk.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use velocity_core::domain::{DownloadStatus, FailureClass, SourceUse, TransferError, Verification};
use velocity_core::naming::{
    file_name_from_content_disposition, file_name_from_url, free_file_name, with_extension_for,
    FALLBACK_FILE_NAME, PART_FILE_SUFFIX,
};
use velocity_core::transfer::{
    Checkpoint, Checksum, HashAlgorithm, PieceHashes, Preallocation, Resume, TransferNote,
    CHECKPOINT_FORMAT,
};
use velocity_curl::{
    Fetch, FetchError, FetchEvent, FetchLimit, FetchRequest, Gate, RateLimit, RequestOptions,
    ResponseHead, Transport,
};

/// Starts a fetch on whichever transport carries the download (#53): libcurl's loop, or SFTP.
fn fetch_on(
    lp: &dyn Transport,
    request: FetchRequest,
    gate: impl Fn(&ResponseHead) -> Gate + Send + 'static,
) -> Fetch {
    lp.fetch(request, Box::new(gate))
}

use crate::adaptive::{AdaptivePolicy, Ramp, Tuning};
use crate::engine::host_of;
use crate::failure::{self, fetch_failure};
use crate::files;
use crate::integrity::{HashFrontier, PieceCheck};
use crate::probe::{
    check_continuation, check_segment, classify_probe, is_multipart, Continuation, ProbeOutcome,
    SegmentRejection,
};
use crate::retry::{self, RetryPolicy};
use crate::scheduler::{Assignment, Coverage, Lease, LeaseId, Scheduler, Sizes};
use crate::sources::{self, Admission, SourceId, SourceNews, SourceReport, Sources};
use crate::validator::Representation;

/// How often a waiting download checks whether it was cancelled.
const CANCEL_CHECK: Duration = Duration::from_millis(100);
/// Anomalous answers in a row before ranges stop for a download, and the rest comes as one stream
/// (report section 5.1, step 7: "two consecutive anomalies"). A request that brings good bytes
/// clears the count (#333).
const MAX_ANOMALIES: u32 = 2;
/// How many times a bad piece is fetched again before the download fails (PO decision on #46).
const PIECE_REFETCHES: u32 = 2;
/// A wait a throttling server asked for that is at most this long isn't shown as Retrying
/// (#247, PO decision).
const QUIET_THROTTLE: Duration = Duration::from_secs(30);
/// The longest a download with mirrors goes without saying how its sources served it (#564): the
/// details panel's figures are this old at most.
const SOURCES_EVERY: Duration = Duration::from_secs(1);

/// Called with the bytes written so far and the total, once known.
type ProgressFn = Box<dyn Fn(u64, Option<u64>) + Send + Sync>;
/// Called with each checkpoint, after the part file was synced.
type CheckpointFn = Box<dyn Fn(Checkpoint) + Send + Sync>;
/// Called when the download starts waiting to retry, with when it tries again, stalls, or
/// receives bytes again.
type StatusFn =
    Box<dyn Fn(DownloadStatus, Option<SystemTime>, Option<&TransferError>) + Send + Sync>;
/// Called with the name a download into a folder chose, once its part file has it (#40).
type NamedFn = Box<dyn Fn(&str) + Send + Sync>;
/// Called with the file's media type, once the server answered with the file (#54).
type TypedFn = Box<dyn Fn(&str) + Send + Sync>;
/// Called with why the download dropped the bytes it had and started again (#257).
type StartOverFn = Box<dyn Fn(&str) + Send + Sync>;
/// Called with the mirrors the server announced (#324).
type AnnouncedFn = Box<dyn Fn(&[String]) + Send + Sync>;
/// Called with each note for the app's log (#604).
type NoteFn = Box<dyn Fn(TransferNote) + Send + Sync>;
/// Called with how each source of a download with mirrors served it (#564).
type SourcesFn = Box<dyn Fn(Vec<SourceUse>) + Send + Sync>;

/// Why a download dropped the bytes it had and started again, as the user is told (#257).
/// Why a new link the user gave was refused (#466): it points to another file than the one
/// downloading. Every byte so far is kept.
pub const NEW_LINK_OTHER_FILE: &str = "The new link is for another file: its size isn't the one \
    this download had. Nothing was changed. Use another link, or start it as a new download.";

pub mod started_over {
    /// Another version of the file: its bytes are never mixed with the old ones (#45).
    pub const CHANGED: &str = "The file on the server changed, so the download started again.";
    /// The server now applies another `Content-Encoding`, so the old bytes don't line up (#45).
    pub const ENCODING_CHANGED: &str =
        "The server changed how it sends the file, so the download started again.";
    /// The checkpoint isn't this download's, or is damaged, so its bytes can't be trusted (#43).
    pub const UNUSABLE_CHECKPOINT: &str =
        "The saved progress couldn't be used, so the download started again.";
    /// A part file with no checkpoint: nothing proves which of its bytes are on disk (#43).
    pub const NO_CHECKPOINT: &str =
        "There was no saved progress for the unfinished file, so the download started again.";
    /// The checkpoint was saved, but its part file is gone.
    pub const PART_FILE_GONE: &str = "The unfinished file was gone, so the download started again.";
    /// A piece failed its hash, and the server can't send it alone (#46).
    pub const BAD_PIECE_WITHOUT_RANGES: &str = "Part of the file failed its check, and the server \
        can't send parts alone, so the download started again.";
    /// The first source failed after it sent bytes, and another took over (#55).
    pub const SOURCE_FAILED: &str =
        "The first source failed, so the download started again from another.";
    /// A mirror sent a file that failed the whole-file checksum, and another took over (#589).
    pub const WRONG_FILE: &str =
        "A mirror sent a file that doesn't match the checksum, so the download started again from another.";
}

/// Lets a caller follow, pause and stop a running download (the engine, #37, #43).
#[derive(Default)]
pub struct Control {
    cancelled: AtomicBool,
    paused: AtomicBool,
    progress: Option<ProgressFn>,
    checkpoints: Option<CheckpointFn>,
    status: Option<StatusFn>,
    /// The status and retry time last passed to `status`, so each change is reported once.
    shown: Mutex<Option<(DownloadStatus, Option<SystemTime>)>>,
    /// The speed limits every request of the download draws from (#49).
    limits: Vec<RateLimit>,
    /// The most bytes one of its requests held for the writer (#49); shared with the forwarders.
    peak_buffered: Arc<AtomicU64>,
    /// The most requests it had open at once (#154).
    peak_requests: AtomicU32,
    /// The connections asked for while the download runs (#47). 0 until
    /// [`Control::set_connections`] is called; [`DownloadOptions::connections`] applies until then.
    connections: AtomicU32,
    /// The most connections the engine's budget allows it (#47); 0 for no limit.
    allowed: AtomicU32,
    /// What the download runs now, for the engine to report (#47).
    active: AtomicU32,
    /// The most connections a throttling server left it; 0 when none did.
    throttled_to: AtomicU32,
    /// The tries the download's earlier starts made, so this start's count goes on from them
    /// (PO decision on #597).
    earlier_tries: AtomicU32,
    /// What the last throttling answer's `Retry-After` asked, for the engine's wait before it
    /// starts the download again (#597).
    asked_wait: Arc<Mutex<Option<Duration>>>,
    /// The count an earlier download from the server settled at (#325); 0 when none is known.
    start_connections: AtomicU32,
    /// The rest of the file was too small to split for another connection.
    file_bound: AtomicBool,
    /// The server sends the file as one stream, without byte ranges (#274).
    single_stream: AtomicBool,
    /// The adaptive ramp's count, when it is below what the download may use, and why.
    tuned: Mutex<Option<(u32, Tuning)>>,
    /// The requests go on connections of their own, not as HTTP/2 streams of one (#47).
    own_connections: AtomicBool,
    /// What every request of the download carries (#40): user agent, referrer, custom headers
    /// and login, the last two only for the first URL's origin.
    request: Arc<RequestOptions>,
    named: Option<NamedFn>,
    typed: Option<TypedFn>,
    started_over: Option<StartOverFn>,
    announced: Option<AnnouncedFn>,
    notes: Option<NoteFn>,
    sources: Option<SourcesFn>,
    /// When the sources were last reported, so a fast download doesn't report them on every event.
    sources_at: Mutex<Option<Instant>>,
    /// The host of the download's link, which its notes name (#604).
    host: OnceLock<String>,
    /// The end of the quiet wait last noted, so a wait reported again isn't noted twice.
    quiet_until: Mutex<Option<Instant>>,
    /// The HTTP version was noted: once a run is enough.
    protocol_noted: AtomicBool,
    /// Counts the network changes the app reported (#583), shared by the engine's downloads.
    network: Arc<AtomicU64>,
}

/// Gives a request what every request of its download carries: its speed limits (#49) and its
/// request options (#40).
trait ForDownload {
    fn with_control(self, control: &Control) -> FetchRequest;
}

impl ForDownload for FetchRequest {
    fn with_control(self, control: &Control) -> FetchRequest {
        self.limited(&control.limits)
            .with_options(Arc::clone(&control.request))
    }
}

/// Where a download's file goes (#40).
#[derive(Clone, Copy, Debug)]
pub enum Target<'a> {
    /// This path.
    File(&'a Path),
    /// A new file in this folder, named from the server's first answer: its `Content-Disposition`,
    /// else the final URL, sanitised and made free (`a (1).zip`) if taken.
    Folder(&'a Path),
}

/// The connections a download runs now, and what of its own holds it back (#47).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionsNow {
    /// Requests open now, including ones being stopped.
    pub active: u32,
    /// The most connections a throttling server left it (#48).
    pub throttled_to: Option<u32>,
    /// The rest of the file is too small to split between more connections.
    pub file_bound: bool,
    /// The adaptive ramp's count, when it is below what the download may use, and why.
    pub tuned: Option<(u32, Tuning)>,
    /// The server sends the file as one stream, without byte ranges (#274).
    pub single_stream: bool,
}

impl Control {
    /// `progress` is called with the bytes written so far and the total, once known.
    pub fn with_progress(progress: impl Fn(u64, Option<u64>) + Send + Sync + 'static) -> Self {
        Control {
            progress: Some(Box::new(progress)),
            ..Control::default()
        }
    }

    /// `checkpoint` is called with each checkpoint, after the part file was synced (#43).
    pub fn with_checkpoints(
        mut self,
        checkpoint: impl Fn(Checkpoint) + Send + Sync + 'static,
    ) -> Self {
        self.checkpoints = Some(Box::new(checkpoint));
        self
    }

    /// `status` is called with [`DownloadStatus::Retrying`] and when the next attempt starts
    /// while the download waits to retry (#59), [`DownloadStatus::Stalled`] when no byte has come
    /// from the network for a while, and [`DownloadStatus::Downloading`] when bytes come again
    /// (#48). The time is `None` for every status but Retrying, and so is the failure the
    /// download retries after (#245).
    pub fn with_status(
        mut self,
        status: impl Fn(DownloadStatus, Option<SystemTime>, Option<&TransferError>)
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.status = Some(Box::new(status));
        self
    }

    /// `limits` are the speed limits every request of the download draws from, such as its own
    /// and the global one (#49).
    pub fn with_limits(mut self, limits: Vec<RateLimit>) -> Self {
        self.limits = limits;
        self
    }

    /// `network` counts the network changes the app reports (#583): a wait to retry after a
    /// failure for want of a network ends when it changes.
    pub fn with_network(mut self, network: Arc<AtomicU64>) -> Self {
        self.network = network;
        self
    }

    /// How many network changes were reported so far.
    fn network_changes(&self) -> u64 {
        self.network.load(Ordering::Acquire)
    }

    /// `options` go with every request of the download (#40).
    pub fn with_request(mut self, options: RequestOptions) -> Self {
        self.request = Arc::new(options);
        self
    }

    /// The most connections the server is known to serve this client, from an earlier download
    /// it throttled (#247); `None` when it isn't known to throttle.
    /// Sets the tries the download's earlier starts made: this start counts on from them (#597).
    pub fn set_earlier_tries(&self, tries: u32) {
        self.earlier_tries.store(tries, Ordering::Release);
    }

    /// What the last throttling answer's `Retry-After` asked, if it asked anything (#597).
    pub fn asked_wait(&self) -> Option<Duration> {
        *self.asked_wait.lock().expect("the asked wait lock")
    }

    pub fn with_throttled_to(self, connections: Option<u32>) -> Self {
        self.throttled_to
            .store(connections.unwrap_or(0), Ordering::Release);
        self
    }

    /// The count an earlier download from the same server settled at (#325): the adaptive ramp
    /// starts there instead of at every connection it may use.
    pub fn with_start_connections(self, connections: Option<u32>) -> Self {
        self.start_connections
            .store(connections.unwrap_or(0), Ordering::Release);
        self
    }

    /// `named` is called with the name a download into a folder chose ([`Target::Folder`]), once
    /// its part file has it (#40).
    pub fn with_naming(mut self, named: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.named = Some(Box::new(named));
        self
    }

    /// `typed` is called with the file's media type ([`media_type`]), once the server answered
    /// with the file, when it gave a valid one (#54).
    pub fn with_content_type(mut self, typed: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.typed = Some(Box::new(typed));
        self
    }

    /// `announced` is called with the mirrors the server named in `Link: rel=duplicate` headers
    /// (RFC 6249), checked and best first, once it answered with the file, when it named any
    /// (#324). The download doesn't use them: the user chooses.
    pub fn with_announced_mirrors(
        mut self,
        announced: impl Fn(&[String]) + Send + Sync + 'static,
    ) -> Self {
        self.announced = Some(Box::new(announced));
        self
    }

    /// `started_over` is called with why, each time the download drops bytes it had and starts
    /// again (#257). A start that drops nothing isn't reported.
    pub fn with_start_over(mut self, started_over: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.started_over = Some(Box::new(started_over));
        self
    }

    /// `note` is called with what the download goes through that its status doesn't show, for the
    /// app's log (#604).
    pub fn with_notes(mut self, note: impl Fn(TransferNote) + Send + Sync + 'static) -> Self {
        self.notes = Some(Box::new(note));
        self
    }

    /// `sources` is called with how each source of a download with mirrors served it, at most
    /// every [`SOURCES_EVERY`], when one joins or is dropped, and when its ranges end (#564).
    pub fn with_sources(
        mut self,
        sources: impl Fn(Vec<SourceUse>) + Send + Sync + 'static,
    ) -> Self {
        self.sources = Some(Box::new(sources));
        self
    }

    /// Passes `note` on for the log.
    fn note(&self, note: TransferNote) {
        if let Some(notes) = &self.notes {
            notes(note);
        }
    }

    /// The host the download's notes name.
    fn host(&self) -> String {
        self.host.get().cloned().unwrap_or_default()
    }

    /// Notes the HTTP version of the first answer that has a body, once a run.
    fn note_protocol(&self, host: &str, http2: bool) {
        if !self.protocol_noted.swap(true, Ordering::AcqRel) {
            self.note(TransferNote::Protocol {
                host: host.to_owned(),
                http2,
            });
        }
    }

    /// Tells the caller the download dropped the bytes it had, and why.
    fn started_over(&self, why: &str) {
        if let Some(started_over) = &self.started_over {
            started_over(why);
        }
    }

    /// Stops the download and keeps its part file: it ends with [`DownloadError::Paused`], after a
    /// last checkpoint when it has ranges to resume from.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Stops the download; it ends with [`DownloadError::Cancelled`] and removes its part file.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Changes the connections the download uses, at least 1, while it runs and without
    /// restarting it (#47).
    pub fn set_connections(&self, connections: u32) {
        self.connections
            .store(connections.max(1), Ordering::Release);
    }

    /// The connections asked for: the last [`Control::set_connections`], or `initial`.
    fn connections(&self, initial: u32) -> u32 {
        match self.connections.load(Ordering::Acquire) {
            0 => initial.max(1),
            n => n,
        }
    }

    /// Caps the connections at what the engine's budget allows, at least 1, while the download
    /// runs (#47).
    pub fn allow(&self, connections: u32) {
        self.allowed.store(connections.max(1), Ordering::Release);
    }

    /// The engine's cap from [`Control::allow`]; no limit until it is called.
    fn allowed(&self) -> u32 {
        match self.allowed.load(Ordering::Acquire) {
            0 => u32::MAX,
            n => n,
        }
    }

    /// Records the requests open now, and whether the file is too small for more.
    fn running(&self, active: u32, file_bound: bool) {
        self.active.store(active, Ordering::Release);
        self.peak_requests.fetch_max(active, Ordering::AcqRel);
        self.file_bound.store(file_bound, Ordering::Release);
    }

    /// Records the adaptive ramp's count when it is below what the download may use.
    fn tune(&self, tuned: Option<(u32, Tuning)>) {
        *self.tuned.lock().expect("the tuning lock") = tuned;
    }

    /// What the download runs now (#47).
    pub fn connections_now(&self) -> ConnectionsNow {
        ConnectionsNow {
            active: self.active.load(Ordering::Acquire),
            throttled_to: match self.throttled_to.load(Ordering::Acquire) {
                0 => None,
                n => Some(n),
            },
            file_bound: self.file_bound.load(Ordering::Acquire),
            tuned: *self.tuned.lock().expect("the tuning lock"),
            single_stream: self.single_stream.load(Ordering::Acquire),
        }
    }

    /// The server sends the file as one stream, without byte ranges (#274).
    fn one_stream(&self) {
        self.single_stream.store(true, Ordering::Release);
    }

    /// Reports progress. Bytes arriving also mean the download is downloading again, unless it
    /// shows Stalled: a few bytes don't end a stall, a request that moves again does
    /// ([`Control::moving`], #292).
    fn report(&self, written: u64, total: Option<u64>) {
        if !self.stalled() {
            self.show(DownloadStatus::Downloading);
        }
        if let Some(p) = &self.progress {
            p(written, total);
        }
    }

    /// A request brings enough again: the download is downloading (#292).
    fn moving(&self) {
        self.show(DownloadStatus::Downloading);
    }

    /// Whether Stalled was the status reported last.
    fn stalled(&self) -> bool {
        matches!(
            *self.shown.lock().expect("the status lock"),
            Some((DownloadStatus::Stalled, _))
        )
    }

    /// Records how many bytes a finished request held for the writer at most.
    fn note_buffered(&self, fetch: &Fetch) {
        note_peak(&self.peak_buffered, fetch);
    }

    /// Reports `status`, if it isn't the one reported last.
    fn show(&self, status: DownloadStatus) {
        self.report_status(status, None, None);
    }

    /// Reports Retrying until `at`, the next attempt (#59), after `why` (#245), unless that was
    /// reported last. A short wait a throttling server asked for stays Downloading, with nothing
    /// to read: Apollo Download Manager handles it (#247, PO decision).
    fn retrying_until(&self, at: Instant, why: Option<&TransferError>) {
        let left = at.saturating_duration_since(Instant::now());
        if why.is_some_and(|w| w.class == FailureClass::Throttled) && left <= QUIET_THROTTLE {
            self.show(DownloadStatus::Downloading);
            // Nothing on the row, but the log says it waited (PO decision on #604).
            let mut noted = self.quiet_until.lock().expect("the quiet wait lock");
            if *noted != Some(at) {
                *noted = Some(at);
                self.note(TransferNote::QuietWait {
                    host: self.host(),
                    wait_secs: left.as_secs_f64().round().max(1.0) as u64,
                });
            }
            return;
        }
        self.report_status(
            DownloadStatus::Retrying,
            Some(SystemTime::now() + left),
            why,
        );
    }

    fn report_status(
        &self,
        status: DownloadStatus,
        retry_at: Option<SystemTime>,
        why: Option<&TransferError>,
    ) {
        let Some(s) = &self.status else { return };
        let now = Some((status, retry_at));
        let changed = {
            let mut shown = self.shown.lock().expect("the status lock");
            std::mem::replace(&mut *shown, now) != now
        };
        // Called outside the lock, so a callback may take its time.
        if changed {
            s(status, retry_at, why);
        }
    }

    fn checkpoint(&self, checkpoint: Checkpoint) {
        if let Some(c) = &self.checkpoints {
            c(checkpoint);
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DownloadOptions {
    /// Connections for a server that honours ranges: the probe, then up to this many segments at
    /// once (at least 1).
    pub connections: u32,
    /// The probe's size (the report's hypothesis S = 4 MiB; a starting value for #47 to tune).
    pub probe_bytes: u64,
    /// Lease and split sizes for the range scheduler (#42); [`Sizes::DEFAULT`] outside tests.
    pub leases: Sizes,
    /// How often a checkpoint is taken (#43); [`Cadence::DEFAULT`] outside tests.
    pub checkpoints: Cadence,
    /// When to retry, wait and give up (#48); [`RetryPolicy::DEFAULT`] outside tests.
    pub retry: RetryPolicy,
    /// Adaptive connections (#47): start with one and add while each helps, up to `connections`.
    /// `None` uses `connections` from the start, as the CLI does to compare fixed counts.
    pub adaptive: Option<AdaptivePolicy>,
    /// How room is made for the file, and how much each connection may queue (#30);
    /// [`DiskOptions::DEFAULT`] unless the user set them.
    pub disk: DiskOptions,
}

/// How a download makes room for its file and buffers its writes (#30; V1's `file_allocation`
/// and `disk_cache_mib`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskOptions {
    pub preallocation: Preallocation,
    /// How many fetch events each segment may have waiting for the writer; each holds at most the
    /// libcurl layer's per-fetch buffer (1 MiB by default), so this bounds the queue's memory.
    pub queued_per_segment: usize,
}

impl DiskOptions {
    /// The engine's choices before #30: sparse part files, and two waiting events a segment.
    pub const DEFAULT: DiskOptions = DiskOptions {
        preallocation: Preallocation::Sparse,
        queued_per_segment: 2,
    };
}

impl DownloadOptions {
    /// These options for FTP (#51): one connection, and one stream to the end of the file. The
    /// probe asks for the whole file, so a download that isn't cut is one transfer; whatever a cut
    /// or a resume leaves is one lease to the end, so one `REST`. FTP opens a control and a data
    /// connection per transfer, so more connections wait until #77 measures that they help (PO
    /// decision on #51).
    pub fn one_connection(self) -> Self {
        DownloadOptions {
            connections: 1,
            probe_bytes: u64::MAX,
            leases: Sizes {
                max_lease: u64::MAX,
                ..self.leases
            },
            adaptive: None,
            ..self
        }
    }
}

/// How often the part file is synced and a checkpoint taken: after this many new bytes or this
/// much time, whichever comes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cadence {
    pub bytes: u64,
    pub interval: Duration,
}

impl Cadence {
    /// The report's hypothesis (section 5.2): 16 MiB or 2 s, a starting value to tune by
    /// measurement (#43's risk: fsync costs on slow disks).
    pub const DEFAULT: Cadence = Cadence {
        bytes: 16 << 20,
        interval: Duration::from_secs(2),
    };
}

/// How the file was fetched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Ranges worked: the probe plus parallel segments.
    Ranges,
    /// Ranges worked for the probe, then stopped: a later range came back as `200`, or the server
    /// sent two anomalous answers. The rest was fetched as one stream, writing only the missing
    /// bytes.
    RangesLost,
    /// The server honours ranges but gives no total (`bytes 0-b/*`): the rest was fetched as one
    /// open range after the probe, with no parallel segments.
    SequentialRanges,
    /// The server ignored the probe's range: the probe's response was the whole file.
    SingleStream,
    /// A `416` for an empty file.
    Empty,
}

/// What a finished download did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadReport {
    pub mode: Mode,
    pub total: u64,
    /// Fetches started, the probe included.
    pub fetches: u32,
    /// Bytes written to the part file, each exactly once.
    pub written_bytes: u64,
    /// Bytes received but not written (already covered, or past a segment's end).
    pub wasted_bytes: u64,
    /// Leases cut from a live one, whose old request then stopped at the new boundary.
    pub splits: u32,
    /// Checkpoints sent.
    pub checkpoints: u32,
    /// Bytes trusted from the checkpoint it resumed from, not fetched again.
    pub resumed_bytes: u64,
    /// The part file was marked sparse (Windows; see `files::create_part`).
    pub sparse: bool,
    /// The most body bytes one request held for the writer at a time, measured (#49). Bounded by
    /// the libcurl layer's buffer per fetch: a slow disk pauses the transfer instead.
    pub peak_buffered_bytes: u64,
    /// Over HTTP/2, more streams on one connection stopped helping, and connections of their own
    /// did better, so the requests went on those (#47).
    pub own_connections: bool,
    /// The most requests it had open at once, ones being stopped included (#154). A server can
    /// count one more for a moment: it writes a stopped request's tail until it sees the close.
    pub peak_requests: u32,
    /// What was proven about the file's bytes (#46, ADR-0010).
    pub verification: Verification,
    /// Each source, its URL and its mirrors, with the bytes it served and its state (#55).
    pub sources: Vec<SourceReport>,
}

#[derive(Debug)]
pub enum DownloadError {
    /// The server or the network failed the transfer.
    Transfer(TransferError),
    /// The destination already exists; it is never replaced.
    FileExists,
    /// A local file operation failed.
    Io(String),
    /// A local error the user can fix (#74): a full disk, or a folder V2 may no longer write to.
    /// What reached the disk is checkpointed when it can be, and the part file is kept, so a retry
    /// once it is fixed resumes.
    Local(String),
    /// [`Control::cancel`] stopped it.
    Cancelled,
    /// [`Control::pause`] stopped it; its part file is kept.
    Paused,
    /// The file on the server isn't the one this download started (another total or validator):
    /// its bytes are never mixed with the old ones (report section 5.3).
    Changed(TransferError),
    /// The server's `Content-Encoding` changed between answers (#45), so ranges can't go on. The
    /// download starts over once as one stream; this escapes only if that start-over isn't
    /// possible.
    EncodingChanged(TransferError),
    /// The file doesn't match its trusted hashes (#46): its checksum, or a piece that stayed bad
    /// after it was fetched again. The part file is kept for inspection and not renamed, and the
    /// engine doesn't restart the download on its own.
    IntegrityFailed(TransferError),
    /// No try of this start reached the server: the name didn't resolve, or the connection was
    /// refused or timed out. The engine doesn't start the download again on its own (PO decision
    /// on #245); the user may retry.
    Unreachable(TransferError),
}

impl From<TransferError> for DownloadError {
    fn from(e: TransferError) -> Self {
        DownloadError::Transfer(e)
    }
}

/// The trusted hashes a download is checked against before it completes (#46).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Expected {
    /// The whole file's hash.
    pub checksum: Option<Checksum>,
    /// Each piece's hash; a bad piece is fetched again.
    pub pieces: Option<PieceHashes>,
}

/// Downloads `url` to `destination`, through a part file beside it (`<destination>.vdmpart`).
pub fn download(
    lp: &dyn Transport,
    url: &str,
    destination: &Path,
    options: DownloadOptions,
) -> Result<DownloadReport, DownloadError> {
    download_with(lp, url, destination, options, &Control::default())
}

/// [`download_with`], continuing what an earlier attempt left on disk as `resume` says (#43).
///
/// - A usable checkpoint (this format, this source, ranges that fit its file) is trusted as far as
///   its durable ranges go, and only the rest is fetched. If the file changed on the server since
///   (another total), its old bytes are discarded and the download starts over.
/// - Without a usable checkpoint, the part file, which the caller says is the download's own, is
///   discarded and the download starts over (PO decision on #43).
/// - A paused download, or one that fails in a way worth retrying after a checkpoint was taken,
///   keeps its part file; any other failure removes it.
pub fn download_resumable(
    lp: &dyn Transport,
    url: &str,
    destination: &Path,
    options: DownloadOptions,
    resume: Option<&Resume>,
    expected: &Expected,
    control: &Control,
) -> Result<DownloadReport, DownloadError> {
    download_to(
        lp,
        url,
        Target::File(destination),
        options,
        resume,
        expected,
        control,
    )
}

/// [`download_resumable`] to a [`Target`] (#40). A download into a folder is always a new one:
/// its part file is created once the server's first answer named the file, which `control`
/// hears of ([`Control::with_naming`]); before that nothing is on disk, so a `resume` for it is
/// ignored.
pub fn download_to(
    lp: &dyn Transport,
    url: &str,
    target: Target,
    options: DownloadOptions,
    resume: Option<&Resume>,
    expected: &Expected,
    control: &Control,
) -> Result<DownloadReport, DownloadError> {
    download_from(
        lp,
        &[url.to_owned()],
        target,
        options,
        resume,
        expected,
        control,
    )
}

/// [`download_to`] from several sources (#55, PO decision on #55): `urls`, the first first, never
/// empty, such as a Metalink file's mirrors ([`Sources`]).
///
/// - **Shared ranges:** sources proven to serve the same file (the same size and, without trusted
///   piece hashes, the same strong validator) take ranges side by side, the faster and healthier
///   ones more. Only HTTP and HTTPS sources share.
/// - **Failures:** a source that fails is cooled down or disabled, and its range goes to another;
///   the download fails only when none is left.
/// - **Fallback:** when the source the download started from fails and none proven the same is
///   left, the next one leads, and the download starts over from it: bytes that nothing proved
///   the same are never mixed.
/// - **Bad pieces** are blamed on the sources that sent them ([`Sources::blame`]).
/// - **A wrong file:** when the whole file fails its checksum, the sources that sent it are
///   dropped and the download starts over from the next ([`Sources::sent_wrong_file`]); it fails
///   when none is left (#589, PO decision). One URL fails at once, as before (#274).
/// - **Logins and custom headers** go only to the first URL's origin.
///
/// One URL downloads exactly as before.
pub fn download_from(
    lp: &dyn Transport,
    urls: &[String],
    target: Target,
    options: DownloadOptions,
    resume: Option<&Resume>,
    expected: &Expected,
    control: &Control,
) -> Result<DownloadReport, DownloadError> {
    let mut sources = if urls.len() > 1 {
        Sources::new(urls, expected.pieces.is_some(), options.connections)
    } else {
        Sources::single(&urls[0])
    };
    // A checkpoint names the source it came from; the download resumes from that one.
    let resumed_from = match resume.and_then(Resume::checkpoint) {
        Some(checkpoint) => urls
            .iter()
            .position(|url| trusted(checkpoint, url).is_some()),
        None => None,
    };
    // A new link the user gave for the same file (#466): another file is refused, not started over.
    let new_link = matches!(resume, Some(Resume::NewLink { .. }));
    if let Some(i) = resumed_from.filter(|&i| i > 0) {
        sources.make_lead(SourceId(i));
    }
    let _ = control.host.set(host_of(sources.url(sources.lead())));
    // With mirrors and trusted pieces, the probe and every lease end on a piece boundary, so each
    // piece comes from one source, and a bad one is blamed on the source that sent it.
    let options = match (&expected.pieces, urls.len() > 1) {
        (Some(pieces), true) => piece_aligned(options, pieces.length),
        _ => options,
    };
    let url = sources.url(sources.lead()).to_owned();
    let url = url.as_str();
    let checksum = expected.checksum.as_ref();
    let mut part = None;
    let mut from = None;
    // A part file is sparse unless the user chose no preallocation (#30).
    let sparse = options.disk.preallocation != Preallocation::None;
    match target {
        Target::File(destination) => {
            // symlink_metadata doesn't follow a link: a dangling link at the destination counts.
            if fs::symlink_metadata(destination).is_ok() {
                return Err(DownloadError::FileExists);
            }
            let path = part_path(destination);
            // Why bytes the user saw counted are dropped, if they are (#257).
            let mut why = None;
            if let Some(checkpoint) = resume.and_then(Resume::checkpoint) {
                let kept = !checkpoint.durable.is_empty();
                if let Some(durable) = trusted(checkpoint, url) {
                    match files::open_part(&path) {
                        Ok(file) => {
                            part = Some(PartFile::resumed(path.clone(), file, durable));
                            from = Some(checkpoint);
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            why = kept.then_some(started_over::PART_FILE_GONE);
                        }
                        Err(e) => return Err(io_error("open the part file", &path, &e)),
                    }
                } else {
                    why = kept.then_some(started_over::UNUSABLE_CHECKPOINT);
                }
            }
            if part.is_none() {
                if let Some(Resume::DiscardPartFile {}) = resume {
                    let held = fs::symlink_metadata(&path).is_ok_and(|m| m.len() > 0);
                    why = held.then_some(started_over::NO_CHECKPOINT);
                }
                if resume.is_some() {
                    discard(&path)?;
                }
                if let Some(why) = why {
                    control.started_over(why);
                }
                part = Some(PartFile::create(path, sparse)?);
            }
        }
        Target::Folder(directory) => part = Some(PartFile::pending(directory.to_owned(), sparse)),
    }
    let mut part = part.expect("a part file for every target");
    if let Some(checksum) = checksum {
        part.hash_with(checksum.algorithm)?;
    }
    if let Some(pieces) = &expected.pieces {
        part.check_pieces(pieces)?;
    }

    let mut ck = Checkpointer::new(options.checkpoints, url);
    let mut resumed_bytes = 0;
    // One request until the ranges start: the probe, or the first lease of a resume.
    control.running(1, false);
    let mut outcome = match from {
        Some(checkpoint) => {
            resumed_bytes = part.coverage.len();
            ck.file = Representation::recorded(checkpoint);
            ck.resumed = true;
            let lead = sources.lead();
            fetch_ranges(
                lp,
                &mut sources,
                lead,
                checkpoint.total,
                options,
                &mut part,
                &mut ck,
                control,
            )
            .map(|(fetches, splits, mode)| Fetched {
                mode,
                total: checkpoint.total,
                fetches,
                splits,
            })
        }
        None => fresh_from_any(lp, &mut sources, options, &mut part, &mut ck, control),
    };
    let start_over = match &outcome {
        Err(DownloadError::Changed(_)) => Some(false),
        Err(DownloadError::EncodingChanged(_)) => Some(true),
        _ => None,
    };
    if start_over.is_some() && new_link && ck.resumed {
        // The user said the new link is for the same file, and it isn't: nothing is discarded,
        // and the user decides (#466).
        let status = match &outcome {
            Err(DownloadError::Changed(t) | DownloadError::EncodingChanged(t)) => t.http_status,
            _ => None,
        };
        part.keep = true;
        return Err(DownloadError::Changed(TransferError::new(
            FailureClass::Permanent,
            status,
            NEW_LINK_OTHER_FILE,
        )));
    }
    if let Some(one_stream) = start_over {
        // The file changed on the server, during the download or since its checkpoint: its old
        // bytes are never mixed with the new ones, and it starts over once with the new file;
        // after an encoding change, as one stream. A second change ends it; the user may retry
        // (report section 5.3, #45). The user is told why (#257).
        if part.covered() > 0 {
            control.started_over(if one_stream {
                started_over::ENCODING_CHANGED
            } else {
                started_over::CHANGED
            });
        }
        part.start_over()?;
        let lead = sources.lead();
        ck = Checkpointer::new(options.checkpoints, sources.url(lead));
        resumed_bytes = 0;
        outcome = if one_stream {
            fetch_whole(lp, &mut sources, lead, &mut part, control, &options.retry)
        } else {
            fetch_fresh(lp, &mut sources, lead, options, &mut part, &mut ck, control)
        }
        .map_err(|e| match e {
            DownloadError::Changed(t) | DownloadError::EncodingChanged(t) => {
                DownloadError::Changed(changed_again(&t))
            }
            other => other,
        });
    }
    // Pieces were checked as they were covered; bad ones are fetched again now (#46). Then the
    // whole file is checked. With mirrors, the ones that sent a file that doesn't match are
    // dropped, and the file starts over from the next; it fails when none is left (#589).
    let mut wrong_mirrors = 0;
    let finished = loop {
        let fetched = match outcome.and_then(|fetched| {
            repair_pieces(
                lp,
                &mut sources,
                options,
                &mut part,
                &mut ck,
                control,
                fetched,
            )
        }) {
            Ok(fetched) => fetched,
            Err(e) => break Err(e),
        };
        control.running(0, false);
        match part.verify(fetched.total, checksum, control) {
            Ok(checked) => break Ok((fetched, checked)),
            Err(DownloadError::IntegrityFailed(_)) if sources.len() > 1 => {
                wrong_mirrors += sources.sent_wrong_file();
                ck.distrust(control);
                let Some(next) = sources.fallback(sources.lead()) else {
                    let algorithm = checksum
                        .expect("only a checksum fails the whole file")
                        .algorithm;
                    break Err(DownloadError::IntegrityFailed(failure::mirrors_mismatch(
                        algorithm,
                        wrong_mirrors,
                        sources.len(),
                    )));
                };
                control.started_over(started_over::WRONG_FILE);
                part.keep = false;
                part.start_over()?;
                sources.make_lead(next);
                ck = Checkpointer::new(options.checkpoints, sources.url(next));
                control.running(1, false);
                outcome = fresh_from_any(lp, &mut sources, options, &mut part, &mut ck, control);
            }
            Err(e) => break Err(e),
        }
    };
    control.running(0, false);
    // Bytes from an earlier attempt are still part of the file, unless it started over since.
    let resumed_bytes = if ck.resumed { resumed_bytes } else { 0 };
    match finished {
        Ok((fetched, checked)) => {
            let (written, wasted, sparse) = (part.written, part.wasted, part.sparse);
            let destination = match target {
                Target::File(destination) => destination.to_owned(),
                Target::Folder(_) => part.destination.clone().ok_or_else(|| {
                    DownloadError::Io("the server's answer never named the file".to_owned())
                })?,
            };
            part.finish(checked, &destination)?;
            mark_downloaded(&destination, sources.url(sources.lead()));
            Ok(DownloadReport {
                mode: fetched.mode,
                total: fetched.total,
                fetches: fetched.fetches,
                written_bytes: written,
                wasted_bytes: wasted,
                splits: fetched.splits,
                checkpoints: ck.sent,
                resumed_bytes,
                sparse,
                peak_buffered_bytes: control.peak_buffered.load(Ordering::Acquire),
                own_connections: control.own_connections.load(Ordering::Acquire),
                peak_requests: control.peak_requests.load(Ordering::Acquire),
                sources: sources.report(),
                verification: if checksum.is_some() || expected.pieces.is_some() {
                    // `verify` checked the checksum, and `repair_pieces` every piece.
                    Verification::Verified
                } else if resumed_bytes > 0 && ck.file.validator.is_none() {
                    // Bytes from an earlier attempt, kept on the length alone (ADR-0010).
                    Verification::NotVerified
                } else {
                    Verification::SizeVerified
                },
            })
        }
        Err(e) => {
            let retryable = matches!(
                &e,
                DownloadError::Transfer(t) | DownloadError::Unreachable(t) if t.retryable
            );
            // A local error the user can fix keeps what a checkpoint recorded, to resume from (#74).
            let fixable = matches!(e, DownloadError::Local(_));
            // A link that may have expired keeps them for a fresh link to continue from (#565).
            let refused = matches!(&e, DownloadError::Transfer(t) if failure::link_refused(t));
            // A checkpoint of this attempt's, or the one it resumed from: an attempt that resumed
            // and failed before its own first checkpoint deleted every earlier byte (#317).
            let checkpointed = ck.sent > 0 || ck.resumed;
            if matches!(e, DownloadError::Paused)
                || ((retryable || fixable || refused) && checkpointed)
            {
                part.keep = true;
            }
            if matches!(e, DownloadError::IntegrityFailed(_)) {
                // Kept for inspection, like a file that fails its checksum.
                part.keep = true;
                ck.distrust(control);
            }
            Err(e)
        }
    }
}

/// Once the file is covered, waits for every piece's check, and fetches the bad pieces again
/// (#46, report section 5.3, PO decisions): with ranges, each bad piece alone, at most
/// [`PIECE_REFETCHES`] times; without them, the whole file once more as one stream. A download
/// without piece hashes is returned as it is.
fn repair_pieces(
    lp: &dyn Transport,
    sources: &mut Sources,
    options: DownloadOptions,
    part: &mut PartFile,
    ck: &mut Checkpointer,
    control: &Control,
    mut fetched: Fetched,
) -> Result<Fetched, DownloadError> {
    let mut started_over = false;
    loop {
        let bad = part.settle_pieces(fetched.total, control)?;
        let (Some(&first), Some(pieces)) = (bad.first(), part.pieces.as_ref()) else {
            return Ok(fetched);
        };
        let count = pieces.count();
        if fetched.mode == Mode::Ranges {
            if let Some(&worst) = bad
                .iter()
                .find(|&&i| pieces.bad_copies(i) > PIECE_REFETCHES)
            {
                return Err(DownloadError::IntegrityFailed(failure::piece_still_bad(
                    worst,
                    count,
                    PIECE_REFETCHES,
                )));
            }
            if sources.len() > 1 {
                // The sources that sent a bad piece lose standing, so another one sends it next.
                let now = Instant::now();
                for &index in &bad {
                    let (a, b) = pieces.range(index, fetched.total);
                    sources.blame(a, b, now);
                }
            }
            for &index in &bad {
                part.uncover_piece(index, fetched.total)?;
            }
            let lead = sources.lead();
            let (fetches, splits, mode) =
                fetch_ranges(lp, sources, lead, fetched.total, options, part, ck, control)?;
            fetched.fetches += fetches;
            fetched.splits += splits;
            fetched.mode = mode;
        } else if !started_over {
            // Ranges don't work for this download, so the piece can't come alone.
            started_over = true;
            control.started_over(self::started_over::BAD_PIECE_WITHOUT_RANGES);
            part.start_over()?;
            let lead = sources.lead();
            *ck = Checkpointer::new(options.checkpoints, sources.url(lead));
            let whole = fetch_whole(lp, sources, lead, part, control, &options.retry)?;
            fetched = Fetched {
                fetches: fetched.fetches + whole.fetches,
                ..whole
            };
        } else {
            return Err(DownloadError::IntegrityFailed(failure::piece_bad_again(
                first, count,
            )));
        }
    }
}

/// Whether a wait at completion goes on: neither a cancel nor a pause came (#46).
fn going_on(control: &Control) -> bool {
    !control.is_cancelled() && !control.is_paused()
}

/// How a download whose wait at completion stopped ends.
fn stopped(control: &Control) -> DownloadError {
    if control.is_cancelled() {
        DownloadError::Cancelled
    } else {
        DownloadError::Paused
    }
}

/// What a download fails with when its file changed again after it started over: worth retrying
/// by hand, so not `Permanent`; the engine doesn't restart it on its own.
fn changed_again(t: &TransferError) -> TransferError {
    TransferError::new(
        FailureClass::Transient,
        t.http_status,
        &format!(
            "The file changed on the server during download, twice: {}.",
            t.message
        ),
    )
}

/// [`download`], followed and stoppable through `control`.
pub fn download_with(
    lp: &dyn Transport,
    url: &str,
    destination: &Path,
    options: DownloadOptions,
    control: &Control,
) -> Result<DownloadReport, DownloadError> {
    download_resumable(
        lp,
        url,
        destination,
        options,
        None,
        &Expected::default(),
        control,
    )
}

/// How the file was fetched, before it is finished.
struct Fetched {
    mode: Mode,
    total: u64,
    fetches: u32,
    splits: u32,
}

/// `options` with the probe and the leases on multiples of `length`, a piece's (#55).
fn piece_aligned(mut options: DownloadOptions, length: u64) -> DownloadOptions {
    let length = length.max(1);
    let leases = &mut options.leases;
    leases.align = length;
    leases.min_split = leases.min_split.max(length);
    leases.max_lease = leases.max_lease.max(length).next_multiple_of(length);
    options.probe_bytes = options.probe_bytes.max(1).next_multiple_of(length);
    options
}

/// [`fetch_fresh`] from the lead source; when it fails and another source is left, that one leads
/// and the download starts over from it (#55): what the failed one sent is discarded, since
/// nothing proved the new one serves the same bytes.
fn fresh_from_any(
    lp: &dyn Transport,
    sources: &mut Sources,
    options: DownloadOptions,
    part: &mut PartFile,
    ck: &mut Checkpointer,
    control: &Control,
) -> Result<Fetched, DownloadError> {
    loop {
        let lead = sources.lead();
        let result = fetch_fresh(lp, sources, lead, options, part, ck, control);
        // A source that can't be reached hands over too (#245).
        let Err(DownloadError::Transfer(t) | DownloadError::Unreachable(t)) = &result else {
            return result;
        };
        if sources.len() < 2 {
            return result;
        }
        sources.failed(lead, Instant::now(), true, &t.message);
        let Some(next) = sources.fallback(lead) else {
            return result;
        };
        if part.covered() > 0 {
            control.started_over(started_over::SOURCE_FAILED);
        }
        part.start_over()?;
        sources.make_lead(next);
        *ck = Checkpointer::new(options.checkpoints, sources.url(next));
    }
}

/// A download from the start: the probe decides how the rest is fetched.
fn fetch_fresh(
    lp: &dyn Transport,
    sources: &mut Sources,
    lead: SourceId,
    options: DownloadOptions,
    part: &mut PartFile,
    ck: &mut Checkpointer,
    control: &Control,
) -> Result<Fetched, DownloadError> {
    let url = sources.url(lead).to_owned();
    let url = url.as_str();
    let before = part.written;
    let probe_end = options.probe_bytes.max(1) - 1;
    let mut fetches = 1;
    let mut splits = 0;
    let retry = &options.retry;
    let request = FetchRequest::range(url.to_owned(), 0, Some(probe_end));
    let (probed, retries) = probe_retrying(lp, &request, probe_end, part, ck, control, retry)?;
    fetches += retries;
    let (outcome, cursor, file) = match probed {
        Probed::Outcome(outcome, cursor, file) => (outcome, cursor, file),
        Probed::Paused(total, file) => return paused_in_probe(total, file, part, ck, control),
        // Report 5.1: a multipart answer to one range is retried once without Range; so is any
        // range answer that doesn't add up (PO decision on #591), as browsers and curl ask.
        Probed::RangeUnusable(_) => {
            fetches += 1;
            let request = FetchRequest::get(url.to_owned());
            let (probed, retries) =
                probe_retrying(lp, &request, probe_end, part, ck, control, retry)?;
            fetches += retries;
            match probed {
                Probed::Outcome(outcome, cursor, file) => (outcome, cursor, file),
                Probed::Paused(total, file) => {
                    return paused_in_probe(total, file, part, ck, control)
                }
                Probed::RangeUnusable(why) => return Err(nonsense_even_whole(&why).into()),
            }
        }
    };
    ck.file = file;
    // The probe's bytes came from the lead.
    sources.accepted(lead, part.written - before);
    sources.served(lead, 0, part.written - before);
    let streamed = part.written;

    let (mode, total) = match outcome {
        ProbeOutcome::Empty => (Mode::Empty, 0),
        ProbeOutcome::SingleStream { length } => {
            if let Some(len) = length.filter(|len| *len != cursor) {
                return Err(TransferError::new(
                    FailureClass::Transient,
                    Some(200),
                    &format!("the stream ended after {cursor} of {len} bytes"),
                )
                .into());
            }
            (Mode::SingleStream, cursor)
        }
        ProbeOutcome::SequentialRanges { received_end } => {
            let (n, total, mode) =
                fetch_sequential(lp, url, received_end + 1, &ck.file, part, control, retry)?;
            sources.accepted(lead, part.written - streamed);
            fetches += n;
            (mode, total)
        }
        ProbeOutcome::RangesOk { total, .. } => {
            let (n, s, mode) = fetch_ranges(lp, sources, lead, total, options, part, ck, control)?;
            fetches += n;
            splits = s;
            (mode, total)
        }
    };
    Ok(Fetched {
        mode,
        total,
        fetches,
        splits,
    })
}

/// The whole file as one stream, from the start, in whatever encoding it comes (#45): after the
/// encoding changed between answers, ranges can't be trusted.
fn fetch_whole(
    lp: &dyn Transport,
    sources: &mut Sources,
    lead: SourceId,
    part: &mut PartFile,
    control: &Control,
    policy: &RetryPolicy,
) -> Result<Fetched, DownloadError> {
    control.one_stream();
    let before = part.written;
    let url = sources.url(lead).to_owned();
    let (total, fetches) = stream_gaps(lp, &url, None, None, part, control, policy)?;
    sources.accepted(lead, part.written.saturating_sub(before));
    Ok(Fetched {
        mode: Mode::SingleStream,
        total,
        fetches,
        splits: 0,
    })
}

/// A pause while the probe ran. When the probe's answer gave the file's total, ranges work, so
/// its bytes are synced and checkpointed like any others; otherwise there is nothing to resume
/// from, and a resume starts over.
fn paused_in_probe(
    total: Option<u64>,
    file: Representation,
    part: &mut PartFile,
    ck: &mut Checkpointer,
    control: &Control,
) -> Result<Fetched, DownloadError> {
    // A download into a folder that has no byte yet has no part file to checkpoint (#40).
    if let (Some(total), false) = (total, part.is_pending()) {
        ck.file = file;
        ck.take_probe(part, total, control)?;
    }
    Err(DownloadError::Paused)
}

/// The durable ranges of `checkpoint`, if it can be trusted for `url`: this format, this source,
/// and ranges that are sorted, disjoint, non-empty and inside the file. A checkpoint comes back
/// from the app, so it is checked like any other input.
fn trusted(checkpoint: &Checkpoint, url: &str) -> Option<Coverage> {
    if checkpoint.format != CHECKPOINT_FORMAT
        || checkpoint.source != Checkpoint::source_of(url)
        || checkpoint.total == 0
    {
        return None;
    }
    let mut end = 0;
    for (i, &(a, b)) in checkpoint.durable.iter().enumerate() {
        if a >= b || b > checkpoint.total || (i > 0 && a < end) {
            return None;
        }
        end = b;
    }
    Some(Coverage::of(&checkpoint.durable))
}

/// Discards a part file the caller says is the download's own; there may be none. A link, or
/// anything that isn't a plain file, is refused and left alone.
fn discard(path: &Path) -> Result<(), DownloadError> {
    match files::remove_part(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error("discard the part file", path, &e)),
    }
}

/// Takes checkpoints at the cadence (#43, report section 5.2): syncs the part file first, then
/// records the durable coverage, so a byte is in D only once it is on disk (invariant I5).
struct Checkpointer {
    cadence: Cadence,
    /// The file's total in the checkpoints sent.
    total: u64,
    source: String,
    /// What the first answer said about the file, recorded with each checkpoint.
    file: Representation,
    last_at: Instant,
    written_at_last: u64,
    sent: u32,
    /// The download resumed from a checkpoint: what it starts with is durable already.
    resumed: bool,
}

impl Checkpointer {
    fn new(cadence: Cadence, url: &str) -> Self {
        Checkpointer {
            cadence,
            total: 0,
            source: Checkpoint::source_of(url),
            file: Representation::default(),
            last_at: Instant::now(),
            written_at_last: 0,
            sent: 0,
            resumed: false,
        }
    }

    fn due(&self, part: &PartFile) -> bool {
        part.written.saturating_sub(self.written_at_last) >= self.cadence.bytes
            || self.last_at.elapsed() >= self.cadence.interval
    }

    /// Syncs the part file, marks what the scheduler covers durable, and sends the checkpoint.
    fn take(
        &mut self,
        part: &PartFile,
        sched: &mut Scheduler,
        control: &Control,
    ) -> Result<(), DownloadError> {
        part.sync()?;
        sched.synced();
        self.send(sched.total(), sched.durable(), part.written, control);
        Ok(())
    }

    /// During the probe, before a scheduler exists: everything written so far is the probe's own,
    /// at its place, so once synced it is all durable.
    fn take_probe(
        &mut self,
        part: &PartFile,
        total: u64,
        control: &Control,
    ) -> Result<(), DownloadError> {
        part.sync()?;
        self.send(total, &part.coverage, part.written, control);
        Ok(())
    }

    /// Sends a checkpoint of `durable`; `written` is what the part file holds so far.
    /// After an integrity failure no byte can be trusted: a resume from the last checkpoint would
    /// check the same bytes again. So when there was one, a last one that trusts none follows, and
    /// a retry downloads the whole file again (report section 5.3).
    fn distrust(&mut self, control: &Control) {
        if self.sent > 0 {
            self.send(
                self.total,
                &Coverage::default(),
                self.written_at_last,
                control,
            );
        }
    }

    fn send(&mut self, total: u64, durable: &Coverage, written: u64, control: &Control) {
        self.total = total;
        control.checkpoint(Checkpoint {
            format: CHECKPOINT_FORMAT,
            source: self.source.clone(),
            total,
            etag: self.file.etag.clone(),
            last_modified: self.file.last_modified().map(str::to_owned),
            content_encoding: self.file.encoding.clone(),
            durable: durable.intervals().to_vec(),
        });
        self.sent += 1;
        self.last_at = Instant::now();
        self.written_at_last = written;
    }
}

/// `<destination>.vdmpart` ([`PART_FILE_SUFFIX`]).
pub(crate) fn part_path(destination: &Path) -> PathBuf {
    let mut p = destination.as_os_str().to_owned();
    p.push(PART_FILE_SUFFIX);
    PathBuf::from(p)
}

/// What the probe found.
enum Probed {
    /// Its outcome, how far its bytes reached, and what its answer said about the file.
    Outcome(ProbeOutcome, u64, Representation),
    /// A range answer that can't be used, aborted before any byte was written, and why: a
    /// `multipart/byteranges` answer (report 5.1), or a `206` or `416` whose `Content-Range` or
    /// `Content-Length` doesn't add up, as S3 behind CloudFront sends (#591).
    RangeUnusable(TransferError),
    /// Paused while the probe ran; the file's total, if its answer gave one, and what its answer
    /// said about the file.
    Paused(Option<u64>, Representation),
}

/// The failure when the file, asked for without a range, still comes in an answer that doesn't
/// add up: plain words, with the server's own contradiction as the detail (PO decision on #591).
fn nonsense_even_whole(why: &TransferError) -> TransferError {
    TransferError::new(
        FailureClass::Permanent,
        why.http_status,
        "The server sent an answer that doesn't add up, even when asked for the whole file. Try \
         again later, or download it in a browser.",
    )
    .with_detail(why.message.clone())
}

/// A failure worth retrying, and how long the server asked to wait, if it did.
struct Retryable {
    error: TransferError,
    retry_after: Option<Duration>,
    /// What the failed probe's answer said, if it answered with the file.
    answered: Option<Answered>,
    /// It never reached the server: the name didn't resolve, or the connection was refused or
    /// timed out (#245).
    unreachable: bool,
}

/// What a probe's answer said about the file: a retry that writes after its bytes must agree
/// (#45).
#[derive(Clone)]
struct Answered {
    file: Representation,
    /// The length a `200` gave.
    length: Option<u64>,
}

impl Answered {
    /// Whether `head`, whose outcome is `outcome`, is about the same file: `Err` says what changed.
    fn check(&self, head: &ResponseHead, outcome: &ProbeOutcome) -> Result<(), String> {
        self.file.check(head)?;
        self.file.same_encoding(head)?;
        match (self.length, single_stream_length(outcome)) {
            (Some(was), Some(now)) if was != now => {
                Err(format!("the file's length changed from {was} to {now}"))
            }
            _ => Ok(()),
        }
    }
}

fn single_stream_length(outcome: &ProbeOutcome) -> Option<u64> {
    match outcome {
        ProbeOutcome::SingleStream { length } => *length,
        _ => None,
    }
}

/// `error` as a [`Retryable`] when it is worth retrying, or as the download's end otherwise.
fn retryable(
    error: TransferError,
    retry_after: &RetryAfter,
    answered: Option<Answered>,
) -> Result<Result<Probed, Retryable>, DownloadError> {
    if error.retryable {
        Ok(Err(Retryable {
            error,
            retry_after: retry_after.get(),
            answered,
            unreachable: false,
        }))
    } else {
        Err(error.into())
    }
}

/// [`probe`], tried again after each failure worth retrying, until the policy gives up (#48).
/// Returns what it found and how many retries it made.
fn probe_retrying(
    lp: &dyn Transport,
    request: &FetchRequest,
    probe_end: u64,
    part: &mut PartFile,
    ck: &mut Checkpointer,
    control: &Control,
    policy: &RetryPolicy,
) -> Result<(Probed, u32), DownloadError> {
    let mut retrier = Retrier::new(*policy).after(control);
    let mut retries = 0;
    // The answer whose bytes were kept: every retry must be about the same file (#45).
    let mut earlier: Option<Answered> = None;
    // Whether any try reached the server: one that never did isn't started again (#245).
    let mut reached = false;
    loop {
        let ask = ProbeAsk {
            request: request.clone(),
            end: probe_end,
            earlier: earlier.as_ref(),
        };
        let attempt = probe(lp, ask, part, ck, control, policy)?;
        match attempt {
            Ok(probed) => return Ok((probed, retries)),
            Err(failed) => {
                if earlier.is_none() && part.written > 0 {
                    earlier = failed.answered;
                }
                reached |= !failed.unreachable || part.written > 0;
                let Some(wait) = retrier.wait(&failed.error, failed.retry_after, part.written)
                else {
                    return Err(if reached {
                        failed.error.into()
                    } else {
                        DownloadError::Unreachable(failed.error)
                    });
                };
                wait_out(control, wait, &retrier.why(&failed.error))?;
                retries += 1;
            }
        }
    }
}

/// One probe attempt: its request, the last byte it asks for, and the earlier answer whose bytes
/// were kept, which its answer must agree with (#45).
struct ProbeAsk<'a> {
    request: FetchRequest,
    end: u64,
    earlier: Option<&'a Answered>,
}

/// Runs the probe, or its retry without `Range`, and writes the bytes it may keep. The outcome is
/// decided in the header callback, before the first byte. A failure worth retrying comes back as
/// [`Retryable`]; a probe whose answer gave the file's total and was then cut off returns its
/// outcome, and the range scheduler fetches the rest.
fn probe(
    lp: &dyn Transport,
    ask: ProbeAsk,
    part: &mut PartFile,
    ck: &mut Checkpointer,
    control: &Control,
    policy: &RetryPolicy,
) -> Result<Result<Probed, Retryable>, DownloadError> {
    let ProbeAsk {
        request,
        end: probe_end,
        earlier,
    } = ask;
    let probe_verdict = Arc::new(Mutex::new(None));
    let unusable: Arc<Mutex<Option<TransferError>>> = Arc::default();
    let validators: Arc<Mutex<Option<Answered>>> = Arc::default();
    let changed: Arc<Mutex<Option<TransferError>>> = Arc::default();
    let retry_after = RetryAfter::default();
    // What names the file when the download goes into a folder (#40).
    let name_source: Arc<Mutex<Option<NameSource>>> = Arc::default();
    let (verdict, saw_unusable, seen, other, asked, naming) = (
        Arc::clone(&probe_verdict),
        Arc::clone(&unusable),
        Arc::clone(&validators),
        Arc::clone(&changed),
        retry_after.clone(),
        Arc::clone(&name_source),
    );
    let earlier = earlier.cloned();
    // The HTTP version of the answer, noted from this thread once its body comes (#604): the
    // header callback runs on libcurl's.
    let probe_host = host_of(&request.url);
    let version: Arc<Mutex<Option<bool>>> = Arc::default();
    let answered_over = Arc::clone(&version);
    let fetch = fetch_on(
        lp,
        request.with_control(control),
        move |head: &ResponseHead| {
            *answered_over.lock().expect("the version lock") = Some(head.http2);
            asked.note(head);
            let result = classify_probe(head, probe_end);
            // An answer to the range that can't be used: the file is asked for without one.
            let unusable_range = if is_multipart(head) {
                Some(TransferError::new(
                    FailureClass::Permanent,
                    Some(head.status),
                    "the server sent a multipart/byteranges answer to one range",
                ))
            } else {
                match &result {
                    Err(e) if matches!(head.status, 206 | 416) => Some(e.clone()),
                    _ => None,
                }
            };
            if let Some(e) = unusable_range {
                let why = e.message.clone();
                *saw_unusable.lock().expect("the unusable lock") = Some(e);
                return Gate::Abort(why);
            }
            if let Ok(outcome) = &result {
                if let Some(Err(why)) = earlier.as_ref().map(|e| e.check(head, outcome)) {
                    // The bytes written so far are another answer's (#45).
                    let e = TransferError::new(FailureClass::Permanent, Some(head.status), &why);
                    *other.lock().expect("the changed lock") = Some(e);
                    return Gate::Abort(why);
                }
                *seen.lock().expect("the validators lock") = Some(Answered {
                    file: Representation::of(head),
                    length: single_stream_length(outcome),
                });
                *naming.lock().expect("the name source lock") = Some(NameSource::of(head));
            }
            let gate = match &result {
                Ok(_) => Gate::Accept,
                Err(e) => Gate::Abort(e.message.clone()),
            };
            *verdict.lock().expect("the probe verdict lock") = Some(result);
            gate
        },
    );
    // The probe's bytes start at 0; how far they may go depends on its outcome.
    let mut cursor = 0u64;
    let drained = drain(&fetch, control, policy, |chunk| {
        if let Some(http2) = version.lock().expect("the version lock").take() {
            control.note_protocol(&probe_host, http2);
        }
        let (limit, total) = match probe_verdict
            .lock()
            .expect("the probe verdict lock")
            .as_ref()
        {
            Some(Ok(ProbeOutcome::RangesOk {
                received_end,
                total,
            })) => (Some(received_end + 1), Some(*total)),
            Some(Ok(ProbeOutcome::SequentialRanges { received_end })) => {
                (Some(received_end + 1), None)
            }
            Some(Ok(ProbeOutcome::SingleStream { length })) => {
                // One stream for the whole file: no other connection can help (#274).
                control.one_stream();
                (None, *length)
            }
            _ => (None, None),
        };
        if part.is_pending() {
            // The first byte of a download into a folder: the answer names its part file now.
            let source = name_source.lock().expect("the name source lock").clone();
            part.name_from(&source.unwrap_or_default(), control)?;
        }
        if let Err(e) = part.accept(&mut cursor, limit, chunk) {
            if matches!(e, DownloadError::Local(_)) {
                let resumable = match probe_verdict
                    .lock()
                    .expect("the probe verdict lock")
                    .as_ref()
                {
                    Some(Ok(ProbeOutcome::RangesOk { total, .. })) => Some(*total),
                    _ => None,
                };
                if let Some(total) = resumable {
                    // What reached the disk before it refused more is recorded to resume from
                    // (#74). If the sync fails too, the last checkpoint stands.
                    ck.file = answered_file(&validators);
                    let _ = ck.take_probe(part, total, control);
                }
            }
            return Err(e);
        }
        control.report(part.covered(), total);
        // With a total, ranges work, so the probe's bytes can be resumed from: checkpoint them.
        let total = match probe_verdict
            .lock()
            .expect("the probe verdict lock")
            .as_ref()
        {
            Some(Ok(ProbeOutcome::RangesOk { total, .. })) => Some(*total),
            _ => None,
        };
        if let (Some(total), true) = (total, ck.due(part)) {
            ck.file = answered_file(&validators);
            ck.take_probe(part, total, control)?;
        }
        Ok(())
    });
    if matches!(drained, Err(DownloadError::Paused)) {
        let total = match probe_verdict
            .lock()
            .expect("the probe verdict lock")
            .as_ref()
        {
            Some(Ok(ProbeOutcome::RangesOk { total, .. })) => Some(*total),
            _ => None,
        };
        return Ok(Ok(Probed::Paused(total, answered_file(&validators))));
    }
    let probe_done = drained?;
    if let Some(e) = changed.lock().expect("the changed lock").take() {
        return Err(DownloadError::Changed(e));
    }
    let answered = validators.lock().expect("the validators lock").clone();
    if let Some(why) = unusable.lock().expect("the unusable lock").take() {
        return Ok(Ok(Probed::RangeUnusable(why)));
    }
    let outcome = match probe_verdict.lock().expect("the probe verdict lock").take() {
        Some(Ok(o)) => o,
        Some(Err(e)) => return retryable(e, &retry_after, answered),
        None => {
            let unreachable = probe_done.unreachable();
            let e = probe_done.failure(policy).unwrap_or_else(loop_stopped);
            let mut result = retryable(e, &retry_after, answered)?;
            if let Err(failed) = &mut result {
                failed.unreachable = unreachable;
            }
            return Ok(result);
        }
    };
    if let Some(e) = probe_done.failure(policy) {
        // Cut off. With the file's total, the scheduler fetches what is missing; otherwise the
        // probe is tried again (it writes only the bytes not yet covered).
        if !matches!(outcome, ProbeOutcome::RangesOk { .. }) {
            return retryable(e, &retry_after, answered);
        }
    }
    if part.is_pending() {
        // An answer without a body byte, such as an empty file, names the file too (#40).
        let source = name_source.lock().expect("the name source lock").clone();
        part.name_from(&source.unwrap_or_default(), control)?;
    }
    let content_type = name_source
        .lock()
        .expect("the name source lock")
        .as_ref()
        .and_then(|s| s.content_type.clone());
    if let (Some(content_type), Some(typed)) = (content_type, &control.typed) {
        typed(&content_type);
    }
    let announced = name_source
        .lock()
        .expect("the name source lock")
        .as_ref()
        .map(|s| {
            let links: Vec<&str> = s.links.iter().map(String::as_str).collect();
            velocity_core::mirrors::announced_mirrors(&links, &s.url)
        })
        .unwrap_or_default();
    if let (false, Some(report)) = (announced.is_empty(), &control.announced) {
        report(&announced);
    }
    let file = answered.map(|a| a.file).unwrap_or_default();
    Ok(Ok(Probed::Outcome(outcome, cursor, file)))
}

/// What the probe's answer said about the file, or nothing before it answered with the file.
fn answered_file(answered: &Mutex<Option<Answered>>) -> Representation {
    answered
        .lock()
        .expect("the validators lock")
        .as_ref()
        .map(|a| a.file.clone())
        .unwrap_or_default()
}

/// The wait a `429` or `503` asked for in `Retry-After`, noted in a header callback.
#[derive(Clone, Default)]
struct RetryAfter(Arc<Mutex<Option<Duration>>>);

impl RetryAfter {
    fn note(&self, head: &ResponseHead) {
        if matches!(head.status, 429 | 503) {
            *self.0.lock().expect("the Retry-After lock") =
                failure::retry_after(head, SystemTime::now());
        }
    }

    fn get(&self) -> Option<Duration> {
        *self.0.lock().expect("the Retry-After lock")
    }
}

/// Counts the failures in a row of one part of a download, and decides each wait (#48).
struct Retrier {
    policy: RetryPolicy,
    /// The tries the download's earlier starts made (#597).
    earlier: u32,
    /// Where a throttle's `Retry-After` is noted for the engine (#597).
    asked: Option<Arc<Mutex<Option<Duration>>>>,
    failures: u32,
    /// The bytes written at the last failure: more since then means progress.
    written: u64,
    rng: fastrand::Rng,
}

impl Retrier {
    fn new(policy: RetryPolicy) -> Self {
        Retrier {
            policy,
            earlier: 0,
            asked: None,
            failures: 0,
            written: 0,
            rng: fastrand::Rng::new(),
        }
    }

    /// Counts on from the tries the download's earlier starts made (#597).
    fn after(mut self, control: &Control) -> Self {
        self.earlier = control.earlier_tries.load(Ordering::Acquire);
        self.asked = Some(Arc::clone(&control.asked_wait));
        self
    }

    /// `error` as the reason for the wait [`Retrier::wait`] just gave: which try comes next, of
    /// every try the download makes, one count across its starts (#245, PO decision on #597).
    fn why(&self, error: &TransferError) -> TransferError {
        let mut why = error.clone();
        why.message = format!(
            "{} {}",
            error.message,
            self.policy.next_try(self.earlier + self.failures + 1)
        );
        why
    }

    /// The wait before trying a server again that refuses this computer after throttling it
    /// (#247): `throttled_wait`, doubled for each refusal in a row, at most `max_retry_after`.
    /// New bytes since the last failure start it again, as in [`Retrier::wait`].
    fn refused_wait(&self, written: u64) -> Duration {
        let next = if written > self.written {
            1
        } else {
            self.failures + 1
        };
        velocity_child::supervisor::doubled(self.policy.throttled_wait, next)
            .min(self.policy.max_retry_after)
    }

    /// The wait before retrying after `error`, with `written` bytes written so far, or `None` to
    /// give up. New bytes since the last failure start the count again.
    fn wait(
        &mut self,
        error: &TransferError,
        retry_after: Option<Duration>,
        written: u64,
    ) -> Option<Duration> {
        if error.class == FailureClass::Throttled {
            if let Some(asked) = &self.asked {
                *asked.lock().expect("the asked wait lock") = retry_after;
            }
        }
        if !error.retryable {
            return None;
        }
        if written > self.written {
            self.written = written;
            self.failures = 0;
        }
        self.failures += 1;
        self.policy
            .wait(error.class, self.failures, retry_after, &mut self.rng)
    }
}

/// Waits `wait` before a retry after `why`, showing Retrying, why and when it ends, and stops
/// early for a pause or a cancel.
pub(crate) fn wait_out(
    control: &Control,
    wait: Duration,
    why: &TransferError,
) -> Result<(), DownloadError> {
    let until = Instant::now() + wait;
    let network = control.network_changes();
    control.retrying_until(until, Some(why));
    loop {
        if control.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        if control.is_paused() {
            return Err(DownloadError::Paused);
        }
        let left = until.saturating_duration_since(Instant::now());
        // Back on a network after failing for want of one: it tries again at once (#583).
        if left.is_zero() || (why.no_network && control.network_changes() != network) {
            return Ok(());
        }
        thread::sleep(left.min(CANCEL_CHECK));
    }
}

fn loop_stopped() -> TransferError {
    fetch_failure(FetchError::LoopStopped)
}

/// What a request silent for [`RetryPolicy::reset_after`] fails with.
fn stall_error(policy: &RetryPolicy) -> TransferError {
    TransferError::new(
        FailureClass::Transient,
        None,
        &format!(
            "No data arrived for {} s, so the connection was reset.",
            policy.reset_after.as_secs_f32()
        ),
    )
}

/// How a download over HTTP/2 uses its streams (#47, report section 5.5): as streams of one
/// connection first; when more streams stop helping, connections of their own are tried once, and
/// the faster way is kept.
#[derive(Clone, Copy, Debug)]
enum Multiplex {
    /// Streams of one connection, and nothing else tried yet.
    First,
    /// Trying connections of their own; what streams of one achieved: the best speed and count.
    Trying { best: f64, count: u32 },
    /// Decided: `true` for connections of their own.
    Chosen(bool),
}

/// The request one lease is fetched with.
struct Active {
    /// Where the request's range starts, and where its next byte lands.
    start: u64,
    position: u64,
    /// The header callback's verdict: the last byte its answer gives, or why it was refused.
    verdict: SegmentVerdict,
    /// Lowers where the request stops, when its lease is split.
    limit: FetchLimit,
    /// The answer ran past its own `Content-Range` (counted once).
    overran: bool,
    /// What a `429` or `503` asked for.
    retry_after: RetryAfter,
    /// No byte has come for [`RetryPolicy::stalled_after`].
    quiet: bool,
    /// A byte of its answer has come: the server serves it (#247).
    fed: bool,
    /// Stopped because the download now uses fewer connections (#47): it ends at its next write,
    /// and the rest of its lease is leased again.
    retiring: bool,
    /// When the request was made, to measure the round trip to its answer (#47).
    asked: Instant,
    /// The source it asks (#55).
    source: SourceId,
    /// What the answer of a source that hasn't proven itself yet says about the file, for
    /// [`Sources::admit`]; `None` for one that has.
    answer: Option<Arc<Mutex<Option<Representation>>>>,
}

type SegmentVerdict = Arc<Mutex<Option<Result<u64, SegmentRejection>>>>;

/// What a segment's forwarder passes to the downloader.
enum Segment {
    Fetch(FetchEvent),
    /// Too little for [`RetryPolicy::stalled_after`]: no byte, or under
    /// [`RetryPolicy::least_rate_bps`] (#292).
    Quiet,
    /// After [`Segment::Quiet`], the request brings enough again.
    Moving,
    /// Too little for [`RetryPolicy::reset_after`]: the request was cancelled.
    Reset,
}

/// The last byte the verdict's accepted answer gives.
fn answered_end(verdict: &SegmentVerdict) -> Option<u64> {
    match verdict.lock().expect("the segment verdict lock").as_ref() {
        Some(Ok(end)) => Some(*end),
        _ => None,
    }
}

/// What every segment request of one download is made from, and what its answer is checked
/// against: the file's total and what the first answer said about it (#45).
struct Asking<'a> {
    base: &'a FetchRequest,
    total: u64,
    file: &'a Representation,
    /// What the request carries (#40): without the login and custom headers for a source on
    /// another origin than the first URL's (#55).
    options: Arc<RequestOptions>,
    source: SourceId,
    /// It is one of several sources, and not the one the download started from (#567).
    mirror: bool,
    /// For a source that hasn't proven itself: whether the download has trusted piece hashes,
    /// and the lead's file, which its answer must match ([`sources::admission`]).
    admit: Option<(bool, Representation)>,
}

/// Starts the request for `lease`, `Range: bytes=start-(end−1)`, checked in the header callback.
fn request(
    lp: &dyn Transport,
    asking: &Asking,
    lease: Lease,
    tx: mpsc::SyncSender<(LeaseId, Segment)>,
    policy: &RetryPolicy,
    control: &Control,
) -> Active {
    let verdict: SegmentVerdict = Arc::new(Mutex::new(None));
    let v = Arc::clone(&verdict);
    let retry_after = RetryAfter::default();
    let asked = retry_after.clone();
    let (a, b) = (lease.start, lease.end - 1);
    let fetch_request = FetchRequest {
        range: Some((a, Some(b))),
        ..asking.base.clone()
    }
    .if_range(asking.file.if_range())
    .limited(&control.limits)
    .with_options(Arc::clone(&asking.options));
    let (total, file) = (asking.total, asking.file.clone());
    let admit = asking.admit.clone();
    let answer = admit.as_ref().map(|_| Arc::new(Mutex::new(None)));
    let answered = answer.clone();
    let mirror = asking.mirror;
    let fetch = fetch_on(lp, fetch_request, move |head: &ResponseHead| {
        asked.note(head);
        let mut result = check_segment(head, a, b, total, &file);
        if mirror {
            // A mirror's refusal is the mirror's, not the download's link expiring (#567).
            result = result.map_err(|r| match r {
                SegmentRejection::Invalid(e) => {
                    SegmentRejection::Invalid(failure::mirror_refused(e))
                }
                other => other,
            });
        }
        if let (Ok(_), Some((pieces, first)), Some(answered)) = (&result, &admit, &answered) {
            // A source's first answer: it may serve only when it proves to be the same file.
            let now = Representation::of(head);
            let admission = sources::admission(*pieces, Some(first), total, total, &now);
            *answered.lock().expect("the answer lock") = Some(now);
            if admission != Admission::Joined {
                result = Err(SegmentRejection::Anomaly(TransferError::new(
                    FailureClass::Permanent,
                    Some(head.status),
                    "the mirror isn't proven to serve the same file",
                )));
            }
        }
        let gate = match &result {
            Ok(_) => Gate::Accept,
            Err(SegmentRejection::RangesIgnored) => {
                Gate::Abort("a 200 for a range after byte 0".to_owned())
            }
            Err(
                SegmentRejection::Invalid(e)
                | SegmentRejection::Anomaly(e)
                | SegmentRejection::Changed(e)
                | SegmentRejection::EncodingChanged(e),
            ) => Gate::Abort(e.message.clone()),
        };
        *v.lock().expect("the segment verdict lock") = Some(result);
        gate
    });
    let limit = fetch.limit();
    forward(
        fetch,
        lease.id,
        tx,
        policy,
        Slowness::new(policy, limited(control)),
        Arc::clone(&control.peak_buffered),
    );
    Active {
        start: a,
        position: a,
        verdict,
        limit,
        overran: false,
        retry_after,
        quiet: false,
        fed: false,
        retiring: false,
        asked: Instant::now(),
        source: asking.source,
        answer,
    }
}

/// Fetches `0..total` around what the probe covered, with the range scheduler (#42, report
/// section 5.2):
///
/// - each free connection takes a lease, an equal share of the unassigned bytes;
/// - with nothing unassigned, a free connection splits the largest remainder, and the old request
///   stops at the new boundary;
/// - a short or cut-off answer gives the rest of its lease back, to be leased again under a new id;
/// - a `200` for a range, or a second anomaly, fetches the rest as one stream that writes only the
///   missing bytes (report section 5.1, steps 4, 6 and 7);
/// - a failure worth retrying, or a request silent for too long, frees its connection for a wait,
///   and the rest of its lease is leased again after it (#48). A throttling server halves the
///   connections this download uses, and leaves it no more than the requests it was serving;
/// - it opens one request, then doubles them (1, 2, 4, 8) each time every request opened so far
///   has received a byte, so a server that refuses extra requests refuses at most one step's
///   worth: a server that blocks clients after a few refusals doesn't block this one (PO decision
///   on #247);
/// - the connections asked for may change while it runs ([`Control::set_connections`], #47): more
///   take new leases at once, and fewer stop the newest requests, whose rest is leased again;
/// - with [`DownloadOptions::adaptive`], it drops the connections that don't help ([`Ramp`], #47,
///   #221).
///
/// Returns the fetches made, the splits and the mode.
#[allow(clippy::too_many_arguments)] // The download's parts; grouping them would add a type for one call.
fn fetch_ranges(
    lp: &dyn Transport,
    sources: &mut Sources,
    lead: SourceId,
    total: u64,
    options: DownloadOptions,
    part: &mut PartFile,
    ck: &mut Checkpointer,
    control: &Control,
) -> Result<(u32, u32, Mode), DownloadError> {
    let fetched = fetch_ranges_from(lp, sources, lead, total, options, part, ck, control);
    if sources.len() > 1 {
        note_sources(sources, control, true);
    }
    fetched
}

/// Notes the mirrors that joined the download or were dropped since the last call (#604), and
/// reports how each source served it (#564): when one joined or was dropped, when `now` asks, and
/// otherwise at most every [`SOURCES_EVERY`].
fn note_sources(sources: &mut Sources, control: &Control, now: bool) {
    let news = sources.news();
    let changed = !news.is_empty();
    for (id, news) in news {
        let host = host_of(sources.url(id));
        control.note(match news {
            SourceNews::Joined => TransferNote::MirrorJoined { host },
            SourceNews::Dropped(message) => TransferNote::MirrorDropped { host, message },
        });
    }
    let Some(report) = &control.sources else {
        return;
    };
    let mut at = control.sources_at.lock().expect("the sources lock");
    if now || changed || at.is_none_or(|t| t.elapsed() >= SOURCES_EVERY) {
        *at = Some(Instant::now());
        drop(at);
        report(sources.uses());
    }
}

/// [`fetch_ranges`], without the last mirror notes.
#[allow(clippy::too_many_arguments)] // As fetch_ranges, whose arguments it takes.
fn fetch_ranges_from(
    lp: &dyn Transport,
    sources: &mut Sources,
    lead: SourceId,
    total: u64,
    options: DownloadOptions,
    part: &mut PartFile,
    ck: &mut Checkpointer,
    control: &Control,
) -> Result<(u32, u32, Mode), DownloadError> {
    let policy = &options.retry;
    // With mirrors (#55): each request asks a source the pool picks, and a failing source is
    // dropped rather than the download. With one source, everything below is as before.
    let multi = sources.len() > 1;
    if multi {
        sources.first_answer(lead, ck.file.clone());
    }
    // The login and custom headers go only to the first URL's origin (#40).
    let first_origin = velocity_curl::origin(sources.url(SourceId(0)));
    let elsewhere = Arc::new(RequestOptions {
        headers: Vec::new(),
        login: None,
        ..(*control.request).clone()
    });
    let pieces = part.pieces.is_some();
    // Why the last source failed, for the error when none is left.
    let mut last_source_error: Option<TransferError> = None;
    // The most connections a throttling server leaves this download (#48), from the start when the
    // engine already knows the server throttles (#247).
    let mut throttled_to = match control.throttled_to.load(Ordering::Acquire) {
        0 => u32::MAX,
        n => n,
    };
    // The requests it may open while it finds what the server serves, and how many have proven
    // they are served (#247).
    let (mut opened, mut fed) = (1u32, 0u32);
    // Full preallocation reserves the whole file now that its size is known (#30).
    if options.disk.preallocation == Preallocation::Full {
        part.reserve(total)?;
    }
    let mut sched = Scheduler::new(total, &part.coverage, options.leases);
    if ck.resumed {
        // What a resumed download starts with came from a checkpoint: it is on disk already.
        sched.synced();
    }
    // Bounded, so a slow writer stops the forwarders, which stops libcurl: an unbounded channel
    // here once queued a whole file in memory (#38). It is sized for the starting connections;
    // connections added later share it, which only holds them back sooner (#47).
    let (tx, rx) = mpsc::sync_channel(
        options.disk.queued_per_segment.max(1) * options.connections.max(1) as usize,
    );
    let mut active: HashMap<LeaseId, Active> = HashMap::new();
    // Connections waiting out a retry wait, by when each may be used again, and why (#245).
    let mut waiting: Vec<(Instant, Option<TransferError>)> = Vec::new();
    let mut retrier = Retrier::new(*policy).after(control);
    let mut network = control.network_changes();
    let (mut fetches, mut splits, mut anomalies) = (0u32, 0u32, 0u32);
    let mut ranges_ignored = false;
    let mut failure: Option<TransferError> = None;
    let mut changed: Option<TransferError> = None;
    let mut encoding_changed: Option<TransferError> = None;
    let mut ramp =
        options.adaptive.map(
            |policy| match control.start_connections.load(Ordering::Acquire) {
                0 => Ramp::new(policy),
                start => Ramp::starting_at(policy, start),
            },
        );
    // Answers came over HTTP/2, and how its streams are used (#47).
    let mut h2 = false;
    let mut multiplex = Multiplex::First;
    // Body bytes received, written or not, and the shortest wait for an answer: the ramp's
    // measures (#47).
    let mut received = 0u64;
    let mut rtt: Option<Duration> = None;
    loop {
        if multi {
            note_sources(sources, control, false);
        }
        let now = Instant::now();
        waiting.retain(|(until, _)| *until > now);
        if control.network_changes() != network {
            // Back on a network: the connections that failed for want of one try again at once
            // (#583); those a server asked to wait keep waiting.
            network = control.network_changes();
            waiting.retain(|(_, why)| !why.as_ref().is_some_and(|w| w.no_network));
        }
        if failure.is_some() || changed.is_some() || encoding_changed.is_some() {
            // The download ends; nothing waits to be retried.
            waiting.clear();
        }
        let mut live: Vec<LeaseId> = active
            .iter()
            .filter(|(_, a)| !a.retiring)
            .map(|(id, _)| *id)
            .collect();
        live.sort_unstable_by_key(|id| id.0);
        // What was asked for, within the engine's budget and what a throttling server left; with
        // adaptive connections, what helps within that.
        let ceiling = control
            .connections(options.connections)
            .min(control.allowed())
            .min(throttled_to);
        if let Some(r) = ramp.as_mut() {
            // Under a speed limit it reaches, it takes the count the limit needs, and names the
            // limit (#278, #602).
            r.set_limit(tightest_limit(control));
            r.step(now, received, ceiling, live.len() as u32, rtt);
        }
        // HTTP/2: when more streams stop helping, connections of their own are tried once, and
        // the faster way is kept. Changing the way stops every request, to measure it cleanly.
        let mut restart = false;
        if let (Some(r), Some(adaptive), true) = (ramp.as_mut(), options.adaptive, h2) {
            match multiplex {
                // Not at a server that throttled it: the restart would ask while the stopped
                // streams are still being answered, and be refused (#247).
                Multiplex::First
                    if r.why(ceiling) == Some(Tuning::NoGain) && throttled_to == u32::MAX =>
                {
                    multiplex = Multiplex::Trying {
                        best: r.best_rate().unwrap_or(0.0),
                        count: r.target(),
                    };
                    *r = Ramp::new(adaptive);
                    restart = true;
                }
                Multiplex::Trying { best, count } if r.settled() => {
                    let enough = 1.0 + f64::from(adaptive.switch_gain_percent) / 100.0;
                    let better = r.best_rate().is_some_and(|b| b > best * enough);
                    multiplex = Multiplex::Chosen(better);
                    control.own_connections.store(better, Ordering::Release);
                    if !better {
                        *r = Ramp::holding_at(adaptive, count, ceiling);
                        restart = true;
                    }
                }
                _ => {}
            }
        }
        let target = ramp.as_ref().map_or(ceiling, Ramp::target);
        while fed >= opened && opened < target {
            opened = opened.saturating_mul(2);
        }
        let connections = target.min(opened);
        control.tune(if connections < target {
            Some((connections, Tuning::RampingUp))
        } else {
            ramp.as_ref()
                .and_then(|r| r.why(ceiling).map(|why| (r.target(), why)))
        });
        // Fewer connections than run now: the newest requests stop.
        let keep = if restart { 0 } else { connections as usize };
        for id in live.iter().skip(keep) {
            let a = active.get_mut(id).expect("a live request");
            a.retiring = true;
            a.limit.stop_at(0);
        }
        // An HTTP/2 server that throttled may refuse a stream that comes while another is being
        // answered on the same connection, and serve it on a connection of its own, as
        // proof.ovh.net does: from now on each request gets its own (#247).
        if h2 && throttled_to != u32::MAX && !matches!(multiplex, Multiplex::Chosen(true)) {
            multiplex = Multiplex::Chosen(true);
            control.own_connections.store(true, Ordering::Release);
        }
        // Fill the free connections, unless ranges stopped working for this download.
        let own_connection = matches!(
            multiplex,
            Multiplex::Trying { .. } | Multiplex::Chosen(true)
        );
        let mut file_bound = false;
        while failure.is_none()
            && changed.is_none()
            && encoding_changed.is_none()
            && !ranges_ignored
            && anomalies < MAX_ANOMALIES
            && ((active.len() + waiting.len()) as u32) < connections
        {
            // Leases are sized for every connection the download is heading for, though it opens
            // them a step at a time: a later step takes fresh bytes instead of splitting a request,
            // and each request ends at its own end (#247).
            let idle = target - (active.len() + waiting.len()) as u32;
            let Some(source) = sources.pick(now) else {
                // Every source is busy, cooling down or gone.
                if multi && active.is_empty() && waiting.is_empty() {
                    match sources.next_ready(now) {
                        Some(at) => waiting.push((at, last_source_error.clone())),
                        None => {
                            failure = failure
                                .take()
                                .or_else(|| Some(every_source_failed(last_source_error.as_ref())));
                        }
                    }
                }
                break;
            };
            // A server that throttled asks for few requests: the rest in one (#247).
            if throttled_to != u32::MAX {
                sched.ask_once();
            }
            let lease = match sched.assign(idle) {
                Some(Assignment::Fresh(lease)) => lease,
                Some(Assignment::Split { new, shrunk }) => {
                    // The old request stops at its lease's new end.
                    if let (Some(old), Some(lease)) = (active.get(&shrunk), sched.lease(shrunk)) {
                        old.limit.stop_at(lease.end - old.start);
                    }
                    splits += 1;
                    new
                }
                None => {
                    // Nothing unassigned, and no remainder large enough to split.
                    file_bound = true;
                    break;
                }
            };
            fetches += 1;
            sources.started(source);
            let url = sources.url(source).to_owned();
            let same_origin = velocity_curl::origin(&url) == first_origin;
            let mut base = FetchRequest::get(url);
            if own_connection {
                base = base.on_own_connection();
            }
            // The lead is held to the download's file, a mirror to its own first answer, and one
            // that hasn't answered yet to nothing until its answer is admitted.
            let proven = if multi {
                sources.file(source).cloned()
            } else {
                None
            };
            let admit = (multi && proven.is_none()).then(|| (pieces, ck.file.clone()));
            let file = match (multi, proven) {
                (false, _) => ck.file.clone(),
                (true, Some(file)) => file,
                (true, None) => Representation::default(),
            };
            active.insert(
                lease.id,
                request(
                    lp,
                    &Asking {
                        base: &base,
                        total,
                        file: &file,
                        options: if same_origin || !multi {
                            Arc::clone(&control.request)
                        } else {
                            Arc::clone(&elsewhere)
                        },
                        source,
                        mirror: multi && source != sources.lead(),
                        admit,
                    },
                    lease,
                    tx.clone(),
                    policy,
                    control,
                ),
            );
        }
        control.running(active.len() as u32, file_bound);
        if active.is_empty() {
            // Every connection waits to retry; the first to try again is the download's next
            // attempt.
            let Some((next, why)) = waiting.iter().min_by_key(|(at, _)| *at) else {
                break;
            };
            control.retrying_until(*next, why.as_ref());
        }
        if control.is_cancelled() {
            // Dropping `rx` ends the forwarders, and dropping their fetches cancels them.
            return Err(DownloadError::Cancelled);
        }
        if control.is_paused() {
            // What was written so far is synced and recorded; the requests stop as `rx` goes.
            ck.take(part, &mut sched, control)?;
            return Err(DownloadError::Paused);
        }
        let (id, event) = match rx.recv_timeout(CANCEL_CHECK) {
            Ok(e) => e,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // The requests the server is serving now, besides the one this event is about (#247).
        let serving = active
            .iter()
            .filter(|(other, a)| **other != id && a.fed && !a.retiring)
            .count() as u32;
        // A failure worth retrying frees its connection for a wait; otherwise the download fails.
        // A server that throttled and now refuses the connection is given minutes (#247).
        // A throttle while other requests are being served lowers the connections to those, and
        // the refused bytes go to them, without a wait that would hold their place (#590).
        // The server the event's request went to, which a note names (#604).
        let event_host = active
            .get(&id)
            .map_or_else(|| control.host(), |a| host_of(sources.url(a.source)));
        let mut retry_later =
            |t: TransferError, retry_after: Option<Duration>, written: u64, refused: bool| {
                if t.class == FailureClass::Throttled && !refused && serving > 0 {
                    throttled_to = retry::after_throttling(connections, serving);
                    control.throttled_to.store(throttled_to, Ordering::Release);
                    // No status says so: the log does (#604).
                    control.note(TransferNote::FewerConnections {
                        host: event_host.clone(),
                        connections: throttled_to,
                    });
                    return;
                }
                let (t, retry_after) = if refused {
                    (refused_failure(), Some(retrier.refused_wait(written)))
                } else {
                    (t, retry_after)
                };
                match retrier.wait(&t, retry_after, written) {
                    Some(wait) => {
                        if serving > 0 {
                            // The others go on, so the download shows no retry: the log does.
                            control.note(TransferNote::RequestRetry {
                                host: event_host.clone(),
                                message: retrier.why(&t).message,
                                wait_secs: wait.as_secs_f64().round().max(1.0) as u64,
                            });
                        }
                        waiting.push((Instant::now() + wait, Some(retrier.why(&t))));
                        if t.class == FailureClass::Throttled {
                            throttled_to = retry::after_throttling(connections, serving);
                            control.throttled_to.store(throttled_to, Ordering::Release);
                        }
                    }
                    None => failure = failure.take().or(Some(t)),
                }
            };
        match event {
            Segment::Quiet => {
                if let Some(a) = active.get_mut(&id) {
                    a.quiet = true;
                }
                // Stalled only when no connection brings bytes; a slow writer never counts, as
                // the forwarders measure time spent waiting for the network alone.
                if active.values().all(|a| a.quiet) {
                    control.show(DownloadStatus::Stalled);
                }
            }
            Segment::Moving => {
                if let Some(a) = active.get_mut(&id) {
                    a.quiet = false;
                    control.moving();
                }
            }
            Segment::Reset => {
                // The forwarder gave up on the request and cancelled it; its lease is ended, and
                // the rest of it is leased again after the wait.
                if let Some(a) = active.remove(&id) {
                    sched.ended(id);
                    sources.ended(a.source, a.asked.elapsed());
                    if a.retiring {
                    } else if multi {
                        let t = stall_error(policy);
                        sources.failed(a.source, Instant::now(), false, &t.message);
                        last_source_error = Some(t);
                    } else {
                        retry_later(stall_error(policy), None, part.written, false);
                    }
                }
            }
            Segment::Fetch(FetchEvent::Head(head)) => {
                h2 |= head.http2;
                if let Some(a) = active.get(&id) {
                    control.note_protocol(&host_of(sources.url(a.source)), head.http2);
                    let waited = a.asked.elapsed();
                    rtt = Some(rtt.map_or(waited, |r| r.min(waited)));
                    if answered_end(&a.verdict).is_some() {
                        sched.start(id);
                        // A mirror's first answer, accepted: it proved to be the same file.
                        let answer = a.answer.as_ref().and_then(|x| x.lock().ok()?.take());
                        if let Some(file) = answer {
                            sources.admit(a.source, total, total, file);
                        }
                    }
                }
            }
            Segment::Fetch(FetchEvent::Data(chunk)) => {
                received += chunk.len() as u64;
                let Some(a) = active.get_mut(&id) else {
                    continue;
                };
                // A quiet request stays quiet until its forwarder says it moves again: a few
                // bytes now and then aren't progress (#292).
                let moving = !a.quiet;
                if !a.fed && !chunk.is_empty() {
                    a.fed = true;
                    fed += 1;
                }
                let offset = a.position;
                a.position += chunk.len() as u64;
                let accepted = match sched
                    .accept(id, offset, &chunk, |at, bytes| part.write_owned(at, bytes))
                {
                    Ok(accepted) => accepted,
                    Err(e @ DownloadError::Local(_)) => {
                        // What reached the disk before it refused more is recorded to resume from
                        // (#74). If the sync fails too, the last checkpoint stands.
                        let _ = ck.take(part, &mut sched, control);
                        return Err(e);
                    }
                    Err(e) => return Err(e),
                };
                part.wasted += accepted.wasted;
                sources.accepted(a.source, accepted.written);
                if multi && accepted.written > 0 {
                    sources.served(a.source, offset, offset + accepted.written);
                }
                // Bytes past the end its own Content-Range gave: the server overran its answer.
                let overran = answered_end(&a.verdict).is_some_and(|end| a.position > end + 1);
                if overran && !a.overran {
                    a.overran = true;
                    anomalies += 1;
                }
                control.report(part.covered(), Some(total));
                if moving {
                    control.moving();
                }
                if ck.due(part) {
                    ck.take(part, &mut sched, control)?;
                }
            }
            Segment::Fetch(FetchEvent::Done(result)) => {
                let Some(a) = active.remove(&id) else {
                    continue;
                };
                let verdict = a.verdict.lock().expect("the segment verdict lock").take();
                let unfinished = sched.lease(id).is_some_and(|l| l.cursor < l.end);
                sources.ended(a.source, a.asked.elapsed());
                if multi {
                    // A mirror's first answer that wasn't admitted: it serves no range, and the
                    // lease goes to another source.
                    let answer = a.answer.as_ref().and_then(|x| x.lock().ok()?.take());
                    if let Some(file) = answer {
                        if sources.admit(a.source, total, total, file) != Admission::Joined {
                            sched.ended(id);
                            continue;
                        }
                    }
                }
                if multi && a.source != lead && !a.retiring {
                    // A mirror's failure is the mirror's, never the download's: it is cooled
                    // down or disabled, and its range is leased again elsewhere.
                    let failed = match (verdict, result) {
                        (Some(Err(SegmentRejection::RangesIgnored)), _) => Some((
                            true,
                            TransferError::new(
                                FailureClass::Permanent,
                                Some(200),
                                "the mirror doesn't send ranges",
                            ),
                        )),
                        (Some(Err(SegmentRejection::Anomaly(t))), _) => Some((false, t)),
                        (Some(Err(SegmentRejection::Invalid(t))), _) => Some((!t.retryable, t)),
                        (
                            Some(Err(
                                SegmentRejection::Changed(t) | SegmentRejection::EncodingChanged(t),
                            )),
                            _,
                        ) => Some((true, t)),
                        (Some(Ok(_)), Err(e)) => Some((false, fetch_failure(e))),
                        (Some(Ok(end)), Ok(())) if unfinished && a.position <= end => Some((
                            false,
                            TransferError::new(
                                FailureClass::Transient,
                                None,
                                "the mirror's answer ended early",
                            ),
                        )),
                        (None, Err(e)) => {
                            let t = fetch_failure(e);
                            Some((!t.retryable, t))
                        }
                        _ => None,
                    };
                    if let Some((permanent, t)) = failed {
                        sources.failed(a.source, Instant::now(), permanent, &t.message);
                        last_source_error = Some(t);
                    }
                    sched.ended(id);
                    continue;
                }
                if a.retiring {
                    // Stopped on purpose: only a changed file or encoding still matters.
                    match verdict {
                        Some(Err(SegmentRejection::Changed(t))) => changed = changed.or(Some(t)),
                        Some(Err(SegmentRejection::EncodingChanged(t))) => {
                            encoding_changed = encoding_changed.or(Some(t));
                        }
                        _ => {}
                    }
                    sched.ended(id);
                    continue;
                }
                match (verdict, result) {
                    (Some(Err(SegmentRejection::RangesIgnored)), _) => ranges_ignored = true,
                    (Some(Err(SegmentRejection::Anomaly(_))), _) => anomalies += 1,
                    (Some(Err(SegmentRejection::Invalid(t))), _) if multi => {
                        sources.failed(lead, Instant::now(), !t.retryable, &t.message);
                        last_source_error = Some(t);
                    }
                    (Some(Err(SegmentRejection::Invalid(t))), _) => {
                        retry_later(t, a.retry_after.get(), part.written, false)
                    }
                    (Some(Err(SegmentRejection::Changed(t))), _) => changed = changed.or(Some(t)),
                    (Some(Err(SegmentRejection::EncodingChanged(t))), _) => {
                        encoding_changed = encoding_changed.or(Some(t));
                    }
                    // Cut off after it brought bytes: the network's doing, not a sign that ranges
                    // fail, and the bytes are progress, so it costs no retry. A reset can cut every
                    // connection at once. The rest of the lease is leased again (#333).
                    (Some(Ok(_)), Err(_)) if a.fed => {
                        if !a.overran {
                            anomalies = 0;
                        }
                    }
                    // Accepted, then cut off before its first byte.
                    (Some(Ok(_)), Err(_)) => anomalies += 1,
                    // Complete by its own account, but it stopped before the end its Content-Range
                    // gave (a chunked body that ended early). One stopped at its lease's end, or a
                    // shorter but honest 206, is not an anomaly.
                    (Some(Ok(end)), Ok(())) => {
                        if unfinished && a.position <= end {
                            anomalies += 1;
                        } else if a.fed && !a.overran {
                            anomalies = 0;
                        }
                    }
                    // Never answered: the connection itself failed.
                    (None, Err(e)) if multi => {
                        let t = fetch_failure(e);
                        sources.failed(lead, Instant::now(), !t.retryable, &t.message);
                        last_source_error = Some(t);
                    }
                    (None, Err(e)) => {
                        let throttled = control.throttled_to.load(Ordering::Acquire) != 0;
                        let refused = throttled && refused_by_server(&e);
                        retry_later(fetch_failure(e), None, part.written, refused)
                    }
                    (None, Ok(())) => {}
                }
                sched.ended(id);
            }
        }
    }
    // A changed file explains any other failure seen alongside it.
    if let Some(t) = changed {
        return Err(DownloadError::Changed(t));
    }
    if let Some(t) = encoding_changed {
        return Err(DownloadError::EncodingChanged(t));
    }
    if let Some(e) = failure {
        return Err(e.into());
    }
    if sched.is_complete() {
        return Ok((fetches, splits, Mode::Ranges));
    }
    if ranges_ignored || anomalies >= MAX_ANOMALIES {
        let before = part.written;
        let url = sources.url(lead).to_owned();
        let n = stream_gaps(lp, &url, Some(total), Some(&ck.file), part, control, policy)?.1;
        sources.accepted(lead, part.written.saturating_sub(before));
        return Ok((fetches + n, splits, Mode::RangesLost));
    }
    // C, the live leases and the unassigned bytes always make up the file, so with no lease left
    // and nothing to assign, the file is covered. Reaching this is a bug.
    Err(TransferError::new(
        FailureClass::Transient,
        None,
        "the range scheduler stopped before the file was covered",
    )
    .into())
}

/// What a download fails with when none of its sources is left (#55): the last one's failure,
/// which decides whether the engine retries it.
fn every_source_failed(last: Option<&TransferError>) -> TransferError {
    match last {
        Some(t) => TransferError::new(
            t.class,
            t.http_status,
            &format!(
                "Every source of the download failed; the last: {}",
                t.message
            ),
        ),
        None => TransferError::new(
            FailureClass::Transient,
            None,
            "Every source of the download failed.",
        ),
    }
}

/// Fetches the rest of a file whose total the server doesn't give: one open range at a time from
/// the first missing byte, until a `416` says the file ends there. A failure worth retrying asks
/// for the same range again after a wait (#48). Returns the fetches made, the file's length and
/// the mode.
fn fetch_sequential(
    lp: &dyn Transport,
    url: &str,
    start: u64,
    file: &Representation,
    part: &mut PartFile,
    control: &Control,
    policy: &RetryPolicy,
) -> Result<(u32, u64, Mode), DownloadError> {
    control.running(1, false);
    let mut fetches = 0;
    let mut anomalies = 0;
    let mut cursor = start;
    let mut retrier = Retrier::new(*policy).after(control);
    loop {
        fetches += 1;
        let from = cursor;
        let verdict = Arc::new(Mutex::new(None));
        let v = Arc::clone(&verdict);
        let retry_after = RetryAfter::default();
        let asked = retry_after.clone();
        let same = file.clone();
        let fetch = fetch_on(
            lp,
            FetchRequest::range(url.to_owned(), from, None)
                .if_range(file.if_range())
                .with_control(control),
            move |head: &ResponseHead| {
                asked.note(head);
                let result = check_continuation(head, from, &same);
                let gate = match &result {
                    Ok(_) => Gate::Accept,
                    Err(SegmentRejection::RangesIgnored) => {
                        Gate::Abort("a 200 for a range after byte 0".to_owned())
                    }
                    Err(
                        SegmentRejection::Invalid(e)
                        | SegmentRejection::Anomaly(e)
                        | SegmentRejection::Changed(e)
                        | SegmentRejection::EncodingChanged(e),
                    ) => Gate::Abort(e.message.clone()),
                };
                *v.lock().expect("the continuation verdict lock") = Some(result);
                gate
            },
        );
        let before = part.written;
        let mut overran = false;
        let done = drain(&fetch, control, policy, |chunk| {
            let limit = match verdict
                .lock()
                .expect("the continuation verdict lock")
                .as_ref()
            {
                Some(Ok(Continuation::More { end, .. })) => end + 1,
                _ => from,
            };
            overran |= part.accept(&mut cursor, Some(limit), chunk)? > 0;
            control.report(part.covered(), None);
            Ok(())
        })?;
        let result = verdict
            .lock()
            .expect("the continuation verdict lock")
            .take();
        // A failure worth retrying, after a wait; or the download's end.
        let mut retry = |t: TransferError, retry_after: Option<Duration>| {
            let Some(wait) = retrier.wait(&t, retry_after, part.written) else {
                return Err(t.into());
            };
            wait_out(control, wait, &retrier.why(&t))
        };
        match (result, done) {
            (Some(Ok(Continuation::End)), _) => {
                return Ok((fetches, cursor, Mode::SequentialRanges))
            }
            // A stall isn't a sign that ranges fail: the rest is asked for again.
            (Some(Ok(Continuation::More { .. })), Drained::Reset) => {
                retry(stall_error(policy), None)?;
                continue;
            }
            (Some(Ok(Continuation::More { end, total })), done) => {
                if total == Some(cursor) {
                    return Ok((fetches, cursor, Mode::SequentialRanges));
                }
                // Cut off after it brought bytes: the rest is asked for again (#333).
                if matches!(done, Drained::Failed(_)) && part.written > before && !overran {
                    anomalies = 0;
                    retry(done.failure(policy).unwrap_or_else(loop_stopped), None)?;
                    continue;
                }
                if !matches!(done, Drained::Complete) || cursor <= end || overran {
                    anomalies += 1;
                }
            }
            (Some(Err(SegmentRejection::RangesIgnored)), _) => {
                let (length, n) = stream_gaps(lp, url, None, Some(file), part, control, policy)?;
                return Ok((fetches + n, length, Mode::RangesLost));
            }
            (Some(Err(SegmentRejection::Anomaly(_))), _) => anomalies += 1,
            (Some(Err(SegmentRejection::Invalid(t))), _) => {
                retry(t, retry_after.get())?;
                continue;
            }
            (Some(Err(SegmentRejection::Changed(t))), _) => return Err(DownloadError::Changed(t)),
            (Some(Err(SegmentRejection::EncodingChanged(t))), _) => {
                return Err(DownloadError::EncodingChanged(t))
            }
            // Never answered: the connection itself failed.
            (None, done) => {
                retry(done.failure(policy).unwrap_or_else(loop_stopped), None)?;
                continue;
            }
        }
        if part.written == before {
            anomalies += 1;
        }
        if anomalies >= MAX_ANOMALIES {
            let (length, n) = stream_gaps(lp, url, None, Some(file), part, control, policy)?;
            return Ok((fetches + n, length, Mode::RangesLost));
        }
    }
}

/// Fetches the whole file as one stream and writes only the bytes not yet covered. With a known
/// `total`, the stream must be that long. A failure worth retrying starts the stream again after
/// a wait (#48). Returns the stream's length and the fetches made.
fn stream_gaps(
    lp: &dyn Transport,
    url: &str,
    total: Option<u64>,
    file: Option<&Representation>,
    part: &mut PartFile,
    control: &Control,
    policy: &RetryPolicy,
) -> Result<(u64, u32), DownloadError> {
    control.running(1, false);
    control.one_stream();
    let mut retrier = Retrier::new(*policy).after(control);
    let mut fetches = 0;
    loop {
        fetches += 1;
        let refusal = Arc::new(Mutex::new(None));
        let r = Arc::clone(&refusal);
        let retry_after = RetryAfter::default();
        let asked = retry_after.clone();
        let same = file.cloned();
        let fetch = fetch_on(
            lp,
            FetchRequest::get(url.to_owned()).with_control(control),
            move |head: &ResponseHead| {
                asked.note(head);
                let length = head
                    .header("content-length")
                    .and_then(|v| v.trim().parse::<u64>().ok());
                if let (200, Some(same)) = (head.status, &same) {
                    // Its bytes fill the gaps between the earlier ones: another file, or bytes
                    // in another encoding, must never (report section 5.3, #45).
                    let refused = |e: fn(TransferError) -> DownloadError, why: String| {
                        let t = TransferError::new(FailureClass::Permanent, Some(200), &why);
                        *r.lock().expect("the refusal lock") = Some(e(t));
                        Gate::Abort(why)
                    };
                    let other = match same.check(head) {
                        Err(why) => Some(why),
                        Ok(()) => match (total, length) {
                            (Some(t), Some(len)) if t != len => {
                                Some(format!("the file's total changed from {t} to {len}"))
                            }
                            _ => None,
                        },
                    };
                    if let Some(why) = other {
                        return refused(DownloadError::Changed, why);
                    }
                    if let Err(why) = same.same_encoding(head) {
                        return refused(DownloadError::EncodingChanged, why);
                    }
                }
                if head.status == 200 && (total.is_none() || length == total) {
                    return Gate::Accept;
                }
                // An error status keeps its own class; any other answer isn't the same file.
                let e = failure::later_status_failure(head.status).unwrap_or_else(|| {
                    TransferError::new(
                        FailureClass::Permanent,
                        Some(head.status),
                        &format!(
                            "the single stream isn't the same file (status {}, length {length:?}, expected {total:?})",
                            head.status
                        ),
                    )
                });
                let msg = e.message.clone();
                *r.lock().expect("the refusal lock") = Some(DownloadError::Transfer(e));
                Gate::Abort(msg)
            },
        );
        let mut offset = 0u64;
        let done = drain(&fetch, control, policy, |chunk| {
            part.accept_gaps(offset, chunk)?;
            offset += chunk.len() as u64;
            control.report(part.covered(), total);
            Ok(())
        })?;
        let refused = refusal.lock().expect("the refusal lock").take();
        let failed = match refused {
            Some(DownloadError::Transfer(e)) => e,
            Some(other) => return Err(other),
            None => match done.failure(policy) {
                None => return Ok((offset, fetches)),
                Some(e) => e,
            },
        };
        let Some(wait) = retrier.wait(&failed, retry_after.get(), part.written) else {
            return Err(failed.into());
        };
        wait_out(control, wait, &retrier.why(&failed))?;
    }
}

/// How long a request has brought too little (#48, #292): the time spent waiting for the network
/// since it last brought `least` bytes. Time spent writing never counts, so a slow writer is never
/// a stall.
struct Slowness {
    least: u64,
    brought: u64,
    waited: Duration,
}

impl Slowness {
    /// For a request whose download `limited` holds back, any byte is progress: slow because the
    /// user asked, not because of the server. Otherwise it must bring
    /// [`RetryPolicy::least_rate_bps`] over [`RetryPolicy::stalled_after`].
    fn new(policy: &RetryPolicy, limited: bool) -> Self {
        let least = if limited {
            1
        } else {
            (policy.least_rate_bps as f64 * policy.stalled_after.as_secs_f64()) as u64
        };
        Slowness {
            least: least.max(1),
            brought: 0,
            waited: Duration::ZERO,
        }
    }

    /// Counts `waited` for the network and what came: `Some(bytes)` of the body, or `None` for an
    /// answer's head or its end, which are progress. Says whether the request moves, which starts
    /// the count again.
    fn after(&mut self, waited: Duration, came: Option<Option<usize>>) -> bool {
        self.waited += waited;
        let moved = match came {
            Some(Some(bytes)) => {
                self.brought += bytes as u64;
                self.brought >= self.least
            }
            Some(None) => true,
            None => false,
        };
        if moved {
            self.brought = 0;
            self.waited = Duration::ZERO;
        }
        moved
    }
}

/// Whether a speed limit applies to a request of `control`'s download.
fn limited(control: &Control) -> bool {
    tightest_limit(control).is_some()
}

/// The lowest speed limit on `control`'s download, its own or the global one, in bytes per second.
fn tightest_limit(control: &Control) -> Option<u64> {
    control.limits.iter().filter_map(RateLimit::get).min()
}

/// What a fetch event is to [`Slowness::after`].
fn came(event: &FetchEvent) -> Option<usize> {
    match event {
        FetchEvent::Data(chunk) => Some(chunk.len()),
        _ => None,
    }
}

/// Moves a fetch's events to `tx`, tagged with `tag`, on its own thread. It measures how long the
/// fetch brings too little ([`Slowness`]): after [`RetryPolicy::stalled_after`] it sends
/// [`Segment::Quiet`], then [`Segment::Moving`] if it picks up again, and after
/// [`RetryPolicy::reset_after`] it cancels the fetch and sends [`Segment::Reset`]. Time spent
/// waiting for room in `tx` (a slow writer) doesn't count, as the clock runs only while it waits
/// for the fetch.
fn forward<T: Copy + Send + 'static>(
    fetch: Fetch,
    tag: T,
    tx: mpsc::SyncSender<(T, Segment)>,
    policy: &RetryPolicy,
    mut slowness: Slowness,
    peak: Arc<AtomicU64>,
) {
    let (stalled, reset) = (policy.stalled_after, policy.reset_after);
    thread::spawn(move || {
        let mut quiet = false;
        loop {
            let limit = if quiet { reset } else { stalled };
            let asked = Instant::now();
            let event = fetch.next_event(limit.saturating_sub(slowness.waited));
            let moved = slowness.after(asked.elapsed(), event.as_ref().map(came));
            let mut segments = Vec::with_capacity(2);
            if let Some(event) = event {
                segments.push(Segment::Fetch(event));
            }
            if moved {
                if std::mem::take(&mut quiet) {
                    segments.push(Segment::Moving);
                }
            } else if !quiet && slowness.waited >= stalled {
                quiet = true;
                segments.push(Segment::Quiet);
            } else if quiet && slowness.waited >= reset {
                segments.push(Segment::Reset);
            }
            for segment in segments {
                let last = matches!(
                    segment,
                    Segment::Fetch(FetchEvent::Done(_)) | Segment::Reset
                );
                if last {
                    // Recorded before the downloader can see the end.
                    note_peak(&peak, &fetch);
                }
                if tx.send((tag, segment)).is_err() || last {
                    // Dropping an unfinished Fetch cancels it.
                    return;
                }
            }
        }
    });
}

fn note_peak(peak: &AtomicU64, fetch: &Fetch) {
    peak.fetch_max(fetch.peak_buffered_bytes() as u64, Ordering::AcqRel);
}

/// The fetch never reached the server: the name didn't resolve, this computer had no network, or
/// the connection was refused or timed out (#245, #335).
fn never_connected(e: &FetchError) -> bool {
    use velocity_curl::CurlFailure::{Connect, NoNetwork, Resolve, Timeout};
    matches!(
        e,
        FetchError::Curl {
            kind: Resolve | NoNetwork | Connect | Timeout,
            ..
        } | FetchError::Sftp {
            kind: Resolve | NoNetwork | Connect | Timeout,
            ..
        }
    )
}

/// The server may have refused the connection: it was refused or timed out. A name that didn't
/// resolve, or no network on this computer, is never the server's doing (#335).
fn refused_by_server(e: &FetchError) -> bool {
    use velocity_curl::CurlFailure::{Connect, Timeout};
    matches!(
        e,
        FetchError::Curl {
            kind: Connect | Timeout,
            ..
        } | FetchError::Sftp {
            kind: Connect | Timeout,
            ..
        }
    )
}

/// A server that throttled the download now refuses its connections: a block on this computer
/// for a while, which tries every few seconds would keep going (#247).
fn refused_failure() -> TransferError {
    TransferError::new(
        FailureClass::Throttled,
        None,
        "The server is refusing connections from this computer for now, after asking Apollo Download Manager to \
         slow down.",
    )
}

/// How a fetch read by [`drain`] ended.
enum Drained {
    Complete,
    Failed(FetchError),
    /// Silent for [`RetryPolicy::reset_after`]; cancelled.
    Reset,
}

impl Drained {
    /// It failed before it reached the server (#245).
    fn unreachable(&self) -> bool {
        matches!(self, Drained::Failed(e) if never_connected(e))
    }

    /// The failure it stands for, if it didn't complete.
    fn failure(self, policy: &RetryPolicy) -> Option<TransferError> {
        match self {
            Drained::Complete => None,
            Drained::Failed(e) => Some(fetch_failure(e)),
            Drained::Reset => Some(stall_error(policy)),
        }
    }
}

/// Reads one fetch to its end, handing each body chunk to `on_data`. Checks for cancellation
/// while it waits. Too little ([`Slowness`]) counts only time spent waiting for the network, so
/// time spent writing never counts as a stall: after [`RetryPolicy::stalled_after`] the download
/// shows Stalled, and after [`RetryPolicy::reset_after`] the fetch is cancelled (#48, #292).
fn drain(
    fetch: &Fetch,
    control: &Control,
    policy: &RetryPolicy,
    on_data: impl FnMut(&[u8]) -> Result<(), DownloadError>,
) -> Result<Drained, DownloadError> {
    let ended = drain_events(fetch, control, policy, on_data);
    control.note_buffered(fetch);
    ended
}

/// [`drain`]'s loop.
fn drain_events(
    fetch: &Fetch,
    control: &Control,
    policy: &RetryPolicy,
    mut on_data: impl FnMut(&[u8]) -> Result<(), DownloadError>,
) -> Result<Drained, DownloadError> {
    // Too little for too long, as for a segment's request ([`forward`], #292).
    let mut slowness = Slowness::new(policy, limited(control));
    let mut quiet = false;
    loop {
        if control.is_cancelled() {
            fetch.cancel();
            return Err(DownloadError::Cancelled);
        }
        if control.is_paused() {
            fetch.cancel();
            return Err(DownloadError::Paused);
        }
        let asked = Instant::now();
        let event = fetch.next_event(CANCEL_CHECK);
        let moved = slowness.after(asked.elapsed(), event.as_ref().map(came));
        if let Some(event) = event {
            match event {
                FetchEvent::Head(_) => {}
                FetchEvent::Data(chunk) => on_data(&chunk)?,
                FetchEvent::Done(Ok(())) => return Ok(Drained::Complete),
                FetchEvent::Done(Err(e)) => return Ok(Drained::Failed(e)),
            }
        }
        if moved {
            if std::mem::take(&mut quiet) {
                control.moving();
            }
        } else if slowness.waited >= policy.reset_after {
            fetch.cancel();
            return Ok(Drained::Reset);
        } else if !quiet && slowness.waited >= policy.stalled_after {
            quiet = true;
            control.show(DownloadStatus::Stalled);
        }
    }
}

fn io_error(what: &str, path: &Path, e: &io::Error) -> DownloadError {
    let detail = format!("couldn't {what} {}: {e}", path.display());
    match failure::disk_message(e) {
        Some(message) => DownloadError::Local(format!("{message} ({detail})")),
        None => DownloadError::Io(detail),
    }
}

/// The part file this download owns: removed on drop unless it was finished.
/// Creates the part file at `path`, which must not exist yet; sparse with `sparse`.
fn new_part(path: &Path, sparse: bool) -> Result<files::NewPart, DownloadError> {
    files::create_part(path, sparse).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => DownloadError::Io(format!(
            "{} already exists; it may belong to another download",
            path.display()
        )),
        _ => io_error("create the part file", path, &e),
    })
}

/// Proof that [`PartFile::verify`] passed, which [`PartFile::finish`] needs.
struct Checked(());

struct PartFile {
    path: PathBuf,
    file: Option<File>,
    coverage: Coverage,
    written: u64,
    wasted: u64,
    keep: bool,
    /// This run created it sparse (`files::create_part`).
    sparse: bool,
    /// The part file it creates is to be sparse: the user's preallocation (#30).
    make_sparse: bool,
    /// Hashes the covered prefix when the download has a checksum (#46).
    frontier: Option<(HashAlgorithm, HashFrontier)>,
    /// Checks each piece once it is covered, when the download has piece hashes (#46).
    pieces: Option<PieceCheck>,
    /// What an earlier attempt left that this one trusts: a resume's durable ranges.
    earlier: Coverage,
    /// A download into a folder before the server named its file (#40): no file yet.
    pending: Option<Pending>,
    /// The finished file's path, once a download into a folder named it (#40).
    destination: Option<PathBuf>,
}

/// What a part file still waiting for its name starts once it has one (#40).
struct Pending {
    directory: PathBuf,
    hash: Option<HashAlgorithm>,
    pieces: Option<PieceHashes>,
}

/// What names a file in a folder (#40): the answer's `Content-Disposition`, and its URL after any
/// redirects. Also its media type, which tells a Metalink file (#54).
#[derive(Clone, Debug, Default)]
struct NameSource {
    disposition: Option<String>,
    url: String,
    content_type: Option<String>,
    /// Every `Link` header's value (#324).
    links: Vec<String>,
}

/// A `Content-Type` value's media type, `type/subtype` in lowercase without its parameters, or
/// `None` when it isn't one (RFC 9110 section 8.3.1): each part a token, at most 127 bytes.
pub fn media_type(value: &str) -> Option<String> {
    let essence = value.split(';').next().unwrap_or_default().trim();
    let token = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c))
    };
    let (kind, subtype) = essence.split_once('/')?;
    (essence.len() <= 127 && token(kind) && token(subtype)).then(|| essence.to_ascii_lowercase())
}

impl NameSource {
    fn of(head: &ResponseHead) -> Self {
        NameSource {
            disposition: head.header("content-disposition").map(str::to_owned),
            url: head.url.clone(),
            content_type: head.header("content-type").and_then(media_type),
            links: head
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("link"))
                .map(|(_, v)| v.clone())
                .collect(),
        }
    }

    /// The `Content-Disposition` name, else the URL's last segment, else the fallback; sanitised.
    /// One without an extension gets the one its `Content-Type` gives, as browsers do (#605).
    fn file_name(&self) -> String {
        let name = self
            .disposition
            .as_deref()
            .and_then(file_name_from_content_disposition)
            .or_else(|| file_name_from_url(&self.url))
            .unwrap_or_else(|| FALLBACK_FILE_NAME.to_owned());
        match &self.content_type {
            Some(media_type) => with_extension_for(&name, media_type),
            None => name,
        }
    }
}

/// A name is taken by a file, a link or a part file of that name in `directory`.
fn is_taken(directory: &Path, name: &str) -> bool {
    let path = directory.join(name);
    // symlink_metadata doesn't follow a link: a dangling link counts.
    fs::symlink_metadata(&path).is_ok() || fs::symlink_metadata(part_path(&path)).is_ok()
}

impl PartFile {
    /// A new part file at `path`, sparse on Windows. From here on it is the download's own:
    /// removed on a failure, renamed on success.
    fn create(path: PathBuf, sparse: bool) -> Result<Self, DownloadError> {
        let new = new_part(&path, sparse)?;
        let mut part = PartFile::empty();
        part.make_sparse = sparse;
        part.path = path;
        part.file = Some(new.file);
        part.sparse = new.sparse;
        Ok(part)
    }

    /// The download's own part file, reopened to resume: only `durable` is trusted.
    fn resumed(path: PathBuf, file: File, durable: Coverage) -> Self {
        let mut part = PartFile::empty();
        part.path = path;
        part.file = Some(file);
        part.earlier = durable.clone();
        part.coverage = durable;
        part
    }

    /// A part file for a download into `directory`, created once the server names the file
    /// ([`PartFile::name_from`]). Until then nothing is on disk.
    fn pending(directory: PathBuf, sparse: bool) -> Self {
        let mut part = PartFile::empty();
        part.make_sparse = sparse;
        part.pending = Some(Pending {
            directory,
            hash: None,
            pieces: None,
        });
        part
    }

    fn empty() -> Self {
        PartFile {
            path: PathBuf::new(),
            file: None,
            coverage: Coverage::default(),
            written: 0,
            wasted: 0,
            keep: false,
            sparse: false,
            make_sparse: true,
            frontier: None,
            pieces: None,
            earlier: Coverage::default(),
            pending: None,
            destination: None,
        }
    }

    fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Reserves `total` bytes for the file (full preallocation, #30): a disk that is too small
    /// fails now, not halfway. A file already that long is left as it is.
    fn reserve(&mut self, total: u64) -> Result<(), DownloadError> {
        let Some(file) = self.file.as_ref() else {
            return Ok(());
        };
        let len = file
            .metadata()
            .map_err(|e| io_error("read the part file's size", &self.path, &e))?
            .len();
        if len < total {
            file.set_len(total)
                .map_err(|e| io_error("reserve room for", &self.path, &e))?;
        }
        Ok(())
    }

    /// Names a pending part file from `source` and creates it: the server's name, sanitised, or
    /// the first free `name (n).ext` when it is taken, so no file is ever replaced (PO decision on
    /// #40). The checks it waited for start, and `control` hears the name. Does nothing once named.
    fn name_from(&mut self, source: &NameSource, control: &Control) -> Result<(), DownloadError> {
        let Some(pending) = self.pending.take() else {
            return Ok(());
        };
        let wanted = source.file_name();
        let mut lost = Vec::new();
        let name = loop {
            let name = free_file_name(&wanted, |n| {
                lost.iter().any(|l| l == n) || is_taken(&pending.directory, n)
            })
            .ok_or(DownloadError::FileExists)?;
            let destination = pending.directory.join(&name);
            let path = part_path(&destination);
            match files::create_part(&path, self.make_sparse) {
                Ok(new) => {
                    self.path = path;
                    self.file = Some(new.file);
                    self.sparse = new.sparse;
                    self.destination = Some(destination);
                    break name;
                }
                // Taken since it was checked, by another download: the next free name.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => lost.push(name),
                Err(e) => return Err(io_error("create the part file", &path, &e)),
            }
        };
        if let Some(algorithm) = pending.hash {
            self.hash_with(algorithm)?;
        }
        if let Some(pieces) = &pending.pieces {
            self.check_pieces(pieces)?;
        }
        if let Some(named) = &control.named {
            named(&name);
        }
        Ok(())
    }

    /// Starts hashing the file with `algorithm` from byte 0, on a thread of its own (#46). What
    /// is covered already, such as a resume's durable ranges, is read back.
    fn hash_with(&mut self, algorithm: HashAlgorithm) -> Result<(), DownloadError> {
        if let Some(pending) = &mut self.pending {
            pending.hash = Some(algorithm);
            return Ok(());
        }
        // Stops the old frontier's thread first, if there is one.
        self.frontier = None;
        let file = self.file.as_ref().expect("the part file is open");
        let frontier = file
            .try_clone()
            .and_then(|f| HashFrontier::start(f, algorithm))
            .map_err(|e| io_error("start hashing", &self.path, &e))?;
        frontier.advance(self.coverage.prefix());
        self.frontier = Some((algorithm, frontier));
        Ok(())
    }

    /// Tells the frontier how far the covered prefix reaches now.
    fn advance_frontier(&self) {
        if let Some((_, frontier)) = &self.frontier {
            frontier.advance(self.coverage.prefix());
        }
    }

    /// Starts checking pieces against `hashes`, each once it is covered, on a thread of its own
    /// (#46). What is covered already, such as a resume's durable ranges, is checked too.
    fn check_pieces(&mut self, hashes: &PieceHashes) -> Result<(), DownloadError> {
        if let Some(pending) = &mut self.pending {
            pending.pieces = Some(hashes.clone());
            return Ok(());
        }
        let file = self.file.as_ref().expect("the part file is open");
        let mut pieces = file
            .try_clone()
            .and_then(|f| PieceCheck::start(f, hashes))
            .map_err(|e| io_error("start checking the pieces of", &self.path, &e))?;
        pieces.offer(&self.coverage, 0, u64::MAX, None);
        self.pieces = Some(pieces);
        Ok(())
    }

    /// Sends the pieces that `[a, b)` completed to the piece check.
    fn offer_pieces(&mut self, a: u64, b: u64) {
        if let Some(pieces) = &mut self.pieces {
            pieces.offer(&self.coverage, a, b, None);
        }
    }

    /// Once the file of `total` bytes is covered: the bad pieces, after every check is in.
    /// A cancel or a pause while it waits ends the download.
    fn settle_pieces(
        &mut self,
        total: u64,
        control: &Control,
    ) -> Result<Vec<usize>, DownloadError> {
        let Some(pieces) = &mut self.pieces else {
            return Ok(Vec::new());
        };
        if !pieces.fits(total) {
            let (count, length) = (pieces.count(), pieces.range(0, u64::MAX).1);
            return Err(DownloadError::IntegrityFailed(failure::piece_list_misfit(
                count, length, total,
            )));
        }
        pieces
            .settle_while(&self.coverage, total, || going_on(control), CANCEL_CHECK)
            .map_err(|e| io_error("check a piece of", &self.path, &e))?
            .ok_or_else(|| stopped(control))
    }

    /// Takes a bad piece out of coverage, so it is fetched again. Its bytes from this attempt count
    /// as wasted, and a whole-file hash that may have read them starts again from byte 0.
    fn uncover_piece(&mut self, index: usize, total: u64) -> Result<(), DownloadError> {
        let Some(pieces) = &mut self.pieces else {
            return Ok(());
        };
        let (a, b) = pieces.range(index, total);
        pieces.uncovered(index);
        let earlier: u64 = (b - a)
            - self
                .earlier
                .gaps(a, b)
                .iter()
                .map(|(x, y)| y - x)
                .sum::<u64>();
        let ours = (b - a) - earlier;
        self.earlier.remove(a, b);
        self.coverage.remove(a, b);
        self.written -= ours;
        self.wasted += ours;
        if let Some((algorithm, _)) = self.frontier.take() {
            self.hash_with(algorithm)?;
        }
        Ok(())
    }

    /// Discards what is in the part file and starts again with an empty one.
    fn start_over(&mut self) -> Result<(), DownloadError> {
        if self.is_pending() {
            // Nothing is on disk yet.
            self.written = 0;
            return Ok(());
        }
        let algorithm = self.frontier.take().map(|(algorithm, _)| algorithm);
        drop(self.file.take());
        discard(&self.path)?;
        let new = new_part(&self.path, self.make_sparse)?;
        self.file = Some(new.file);
        self.coverage = Coverage::default();
        self.earlier = Coverage::default();
        self.written = 0;
        self.sparse = new.sparse;
        if let Some(algorithm) = algorithm {
            self.hash_with(algorithm)?;
        }
        if let Some(pieces) = &mut self.pieces {
            let file = self.file.as_ref().expect("the part file is open");
            file.try_clone()
                .and_then(|f| pieces.restart(f))
                .map_err(|e| io_error("start checking the pieces of", &self.path, &e))?;
        }
        Ok(())
    }

    /// Syncs what was written to disk.
    fn sync(&self) -> Result<(), DownloadError> {
        if self.is_pending() {
            return Ok(());
        }
        self.file
            .as_ref()
            .expect("the part file is open")
            .sync_data()
            .map_err(|e| io_error("sync", &self.path, &e))
    }

    /// Writes `chunk` at `*cursor`, up to the exclusive `limit`, and advances the cursor. Bytes past
    /// the limit, or already covered, are counted as wasted. Returns how many were past the limit.
    fn accept(
        &mut self,
        cursor: &mut u64,
        limit: Option<u64>,
        chunk: &[u8],
    ) -> Result<u64, DownloadError> {
        let start = *cursor;
        let mut take = chunk.len() as u64;
        if let Some(limit) = limit {
            take = take.min(limit.saturating_sub(start));
        }
        self.accept_gaps(start, &chunk[..take as usize])?;
        let excess = chunk.len() as u64 - take;
        self.wasted += excess;
        *cursor += take;
        Ok(excess)
    }

    /// The bytes of the file it holds: what a resume kept plus what was written since. Progress
    /// counts these, so a resumed download doesn't show only its new bytes (#257).
    fn covered(&self) -> u64 {
        self.coverage.len()
    }

    /// Writes bytes the range scheduler accepted at `offset`. They count as covered once the write
    /// returns.
    fn write_owned(&mut self, offset: u64, bytes: &[u8]) -> Result<(), DownloadError> {
        write_part(
            &self.path,
            self.file.as_ref().expect("the part file is open"),
            bytes,
            offset,
        )
        .map_err(|e| io_error("write to", &self.path, &e))?;
        self.coverage.insert(offset, offset + bytes.len() as u64);
        self.written += bytes.len() as u64;
        self.advance_frontier();
        self.offer_pieces(offset, offset + bytes.len() as u64);
        Ok(())
    }

    /// Writes the parts of `chunk` (which starts at `offset`) that aren't covered yet.
    fn accept_gaps(&mut self, offset: u64, chunk: &[u8]) -> Result<(), DownloadError> {
        let end = offset + chunk.len() as u64;
        let gaps = self.coverage.gaps(offset, end);
        let fresh: u64 = gaps.iter().map(|(a, b)| b - a).sum();
        for (a, b) in gaps {
            let slice = &chunk[(a - offset) as usize..(b - offset) as usize];
            write_part(
                &self.path,
                self.file.as_ref().expect("the part file is open"),
                slice,
                a,
            )
            .map_err(|e| io_error("write to", &self.path, &e))?;
            self.coverage.insert(a, b);
        }
        self.written += fresh;
        self.wasted += chunk.len() as u64 - fresh;
        self.advance_frontier();
        self.offer_pieces(offset, end);
        Ok(())
    }

    /// The completion gate's checks (report section 5.3), in order: coverage is `[0, total)`, the
    /// length is `total`, and the whole-file hash matches `checksum` when there is one. After a
    /// wrong checksum the part file is kept for inspection, unless the download starts over from
    /// another mirror (#589). [`PartFile::finish`] takes what this returns, so nothing is renamed
    /// unchecked.
    fn verify(
        &mut self,
        total: u64,
        checksum: Option<&Checksum>,
        control: &Control,
    ) -> Result<Checked, DownloadError> {
        if !self.coverage.covers(0, total) {
            return Err(TransferError::new(
                FailureClass::Transient,
                None,
                &format!("only {} of {total} bytes arrived", self.written),
            )
            .into());
        }
        self.file
            .as_ref()
            .expect("the part file is open")
            .set_len(total)
            .map_err(|e| io_error("size", &self.path, &e))?;
        if let Some(checksum) = checksum {
            // Normally the frontier ran during the download; without one, the whole file is
            // hashed now. A checksum is never skipped.
            if self.frontier.as_ref().map(|(a, _)| *a) != Some(checksum.algorithm) {
                self.hash_with(checksum.algorithm)?;
            }
            let (algorithm, frontier) = self.frontier.take().expect("the frontier started");
            control.show(DownloadStatus::Verifying);
            let Some(got) = frontier.finish_while(total, || going_on(control), CANCEL_CHECK) else {
                let stop = stopped(control);
                // A pause keeps the part file to resume from; a cancel removes it.
                self.keep = matches!(stop, DownloadError::Paused);
                return Err(stop);
            };
            let got = got.map_err(|e| io_error("hash", &self.path, &e))?;
            if !got.eq_ignore_ascii_case(&checksum.hex) {
                self.keep = true;
                return Err(DownloadError::IntegrityFailed(failure::checksum_mismatch(
                    algorithm, &got,
                )));
            }
        }
        Ok(Checked(()))
    }

    /// The rest of the completion gate, once [`PartFile::verify`] passed: the file is synced to
    /// disk, and renamed to `destination` without replacing an existing file. Removes the part
    /// file if that fails.
    fn finish(mut self, _checked: Checked, destination: &Path) -> Result<(), DownloadError> {
        let file = self.file.take().expect("the part file is open");
        file.sync_all()
            .map_err(|e| io_error("sync", &self.path, &e))?;
        drop(file);
        // An existing file is never replaced, whatever appeared there during the download, and a
        // crash before this leaves only the part file: nothing that looks finished (#43).
        match files::rename_no_replace(&self.path, destination) {
            Ok(()) => {
                // The part file is the destination now; this guard is done.
                self.keep = true;
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(DownloadError::FileExists),
            Err(e) => Err(io_error("move the finished file to", destination, &e)),
        }
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        // A download into a folder that never got its name created nothing.
        if !self.keep && !self.path.as_os_str().is_empty() {
            drop(self.file.take());
            // Only the part file this download created is removed, never through a link. A
            // failure here leaves it behind, and the next download refuses to reuse it.
            let _ = files::remove_part(&self.path);
        }
    }
}

/// Marks the finished file at `path` as from the internet (#469), with only the origin of `link`:
/// its path or query can carry a token. A file system without streams (FAT32, exFAT) can't hold
/// the mark; the download is kept, and the engine's log says so.
fn mark_downloaded(path: &Path, link: &str) {
    let origin = velocity_curl::origin(link).map(|o| {
        let default = matches!(
            (o.scheme.as_str(), o.port),
            ("http", 80) | ("https", 443) | ("ftp", 21) | ("ftps", 990) | ("sftp", 22)
        );
        if default {
            format!("{}://{}/", o.scheme, o.host)
        } else {
            format!("{}://{}:{}/", o.scheme, o.host, o.port)
        }
    });
    if let Err(e) = velocity_core::fs_safety::mark_from_internet(path, origin.as_deref()) {
        eprintln!(
            "WARN {} couldn't be marked as downloaded from the internet: {e}",
            path.display()
        );
    }
}

/// Writes `buf` at `offset` to the part file at `path`. With the test-only `test-faults` feature,
/// a planned fault can cut the write short and fail it, as a full disk would (#74).
fn write_part(path: &Path, file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(feature = "test-faults")]
    if let (allowed, Some(e)) = crate::faults::allowed(path, buf.len()) {
        write_at(file, &buf[..allowed], offset)?;
        return Err(e);
    }
    #[cfg(not(feature = "test-faults"))]
    let _ = path;
    write_at(file, buf, offset)
}

#[cfg(windows)]
fn write_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "the disk accepted no bytes",
            ));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn policy() -> RetryPolicy {
        RetryPolicy {
            stalled_after: Duration::from_secs(15),
            least_rate_bps: 1024,
            ..RetryPolicy::DEFAULT
        }
    }

    /// Waits out `why` for 30 s on another thread, raises the network signal after 100 ms, and
    /// returns how long the wait took, at most `limit`.
    fn wait_with_network_change(why: TransferError, limit: Duration) -> Duration {
        let network = Arc::new(AtomicU64::new(0));
        let control = Arc::new(Control::default().with_network(Arc::clone(&network)));
        let waiter = Arc::clone(&control);
        let started = Instant::now();
        let done = thread::spawn(move || wait_out(&waiter, Duration::from_secs(30), &why));
        thread::sleep(Duration::from_millis(100));
        network.fetch_add(1, Ordering::AcqRel);
        while !done.is_finished() && started.elapsed() < limit {
            thread::sleep(Duration::from_millis(20));
        }
        let took = started.elapsed();
        control.cancel();
        assert!(done.join().is_ok());
        took
    }

    /// #583: a wait after a failure for want of a network ends when the network changes, so the
    /// download tries again at once instead of at its retry time.
    #[test]
    fn a_wait_after_no_network_ends_when_the_network_changes() {
        let lost = TransferError::new(
            FailureClass::Transient,
            None,
            "The server name could not be resolved.",
        )
        .with_no_network();
        assert!(wait_with_network_change(lost, 5 * SECOND) < 2 * SECOND);
    }

    /// A server that asked for a wait (429, 503, Retry-After) still gets it (#583).
    #[test]
    fn a_wait_a_server_asked_for_doesnt_end_when_the_network_changes() {
        let throttled = TransferError::new(FailureClass::Throttled, Some(503), "Busy.");
        assert!(wait_with_network_change(throttled, 2 * SECOND) >= 2 * SECOND);
    }

    #[test]
    fn a_server_that_refuses_after_throttling_is_left_alone_for_minutes() {
        // #247: proof.ovh.net refused this computer's connections after its 429s, and Apollo Download Manager
        // tried again every few seconds, which kept the block going. Each refusal in a row waits
        // twice as long, from `throttled_wait` up to `max_retry_after`; a byte starts it again.
        let p = RetryPolicy::DEFAULT;
        let mut r = Retrier::new(p);
        let mins = |d: Duration| d.as_secs() / 60;
        let mut waits = Vec::new();
        for _ in 0..4 {
            let w = r.refused_wait(1000);
            waits.push(mins(w));
            assert!(r.wait(&refused_failure(), Some(w), 1000).is_some());
        }
        assert_eq!(waits, [1, 2, 4, 8]);
        assert_eq!(
            mins(r.refused_wait(1000)),
            10,
            "16 minutes, held to max_retry_after"
        );
        assert_eq!(mins(r.refused_wait(2000)), 1, "new bytes start it again");
        // The fifth in a row gives up, as any failure does; the engine may start it again.
        assert_eq!(
            r.wait(&refused_failure(), Some(Duration::from_secs(600)), 1000),
            None
        );
    }

    #[test]
    fn only_a_failure_to_reach_the_server_counts_as_refused() {
        let curl = |kind| FetchError::Curl {
            kind,
            code: 28,
            message: String::new(),
        };
        assert!(never_connected(&curl(velocity_curl::CurlFailure::Connect)));
        assert!(never_connected(&curl(velocity_curl::CurlFailure::Timeout)));
        assert!(!never_connected(&curl(
            velocity_curl::CurlFailure::Interrupted
        )));
    }

    #[test]
    fn no_network_on_this_computer_is_never_the_server_refusing() {
        // #335: with this computer's network off, a throttled download's failed connect was
        // taken for the server's block, and waited minutes. It never reached the server, so it
        // still counts as unreachable (#245), but only the server can refuse.
        let curl = |kind| FetchError::Curl {
            kind,
            code: 7,
            message: String::new(),
        };
        use velocity_curl::CurlFailure::{Connect, Interrupted, NoNetwork, Resolve, Timeout};
        for kind in [NoNetwork, Resolve] {
            assert!(never_connected(&curl(kind)), "{kind:?}");
            assert!(!refused_by_server(&curl(kind)), "{kind:?}");
        }
        assert!(refused_by_server(&curl(Connect)));
        assert!(refused_by_server(&curl(Timeout)));
        assert!(!refused_by_server(&curl(Interrupted)));
    }

    #[test]
    fn a_request_moves_once_it_brought_the_floor_over_the_stall_time() {
        // #292: 1 KiB/s over 15 s is 15 KiB. A trickle of 100 bytes a second never gets there, and
        // its waiting adds up; 15 KiB at once moves it, and starts the count again.
        let mut s = Slowness::new(&policy(), false);
        for _ in 0..20 {
            assert!(!s.after(SECOND, Some(Some(100))));
        }
        assert_eq!(s.waited, 20 * SECOND);
        assert!(s.after(SECOND, Some(Some(15 * 1024))));
        assert_eq!(s.waited, Duration::ZERO);
    }

    #[test]
    fn a_head_or_an_end_is_progress_and_silence_is_not() {
        let mut s = Slowness::new(&policy(), false);
        assert!(!s.after(2 * SECOND, None));
        assert_eq!(s.waited, 2 * SECOND);
        assert!(s.after(SECOND, Some(None)));
        assert_eq!(s.waited, Duration::ZERO);
    }

    #[test]
    fn under_a_speed_limit_any_byte_is_progress() {
        let mut s = Slowness::new(&policy(), true);
        assert!(s.after(5 * SECOND, Some(Some(1))));
        assert!(!s.after(5 * SECOND, Some(Some(0))));
    }
}
