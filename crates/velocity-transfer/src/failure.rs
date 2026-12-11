//! How a failure is classified and described (#48): HTTP statuses, libcurl failures and local disk
//! errors become a [`FailureClass`] with a message a user can act on, in V1's words where V1 had
//! them (`crates/velocity-core/src/aria2/codes.rs` at `e9d717a8`). The retry policy decides from
//! the class alone.

use std::io;
use std::time::{Duration, SystemTime};

use velocity_core::domain::{Confirm, ErrorCode, FailureClass, HostKeyCheck, TransferError};
use velocity_core::transfer::HashAlgorithm;
use velocity_curl::{
    AddressProblem, CertificateProblem, CurlFailure, FetchError, HostKeyProblem, ResponseHead,
};

/// The failure an error status stands for, or `None` for a status that isn't one here (`416` is
/// read by the probe and the segment checks).
pub(crate) fn status_failure(status: u16) -> Option<TransferError> {
    use FailureClass::{Permanent, Throttled, Transient};
    let (class, message) = match status {
        401 => (
            Permanent,
            "The server requires a user name and password.".to_owned(),
        ),
        407 => (
            Permanent,
            "The proxy requires authentication. Check its user name and password in Settings, Proxy."
                .to_owned(),
        ),
        // GitHub's release-asset links answer `618 jwt:expired` where others answer 403 (#574).
        403 | 618 => (
            Permanent,
            "The server denied access to the file. The link may have expired.".to_owned(),
        ),
        404 => (
            Permanent,
            "The file was not found on the server. The link may have expired.".to_owned(),
        ),
        410 => (
            Permanent,
            "The file is no longer available on the server.".to_owned(),
        ),
        // RFC 9110 §15.5.9: the server closed a connection it thought idle; the request may be
        // repeated.
        408 => (
            Transient,
            "The server timed out waiting for the request.".to_owned(),
        ),
        // What the server did; a wait adds what comes next, and a failure that stays doesn't say
        // it waits (#597).
        429 => (
            Throttled,
            "The server is rate limiting requests.".to_owned(),
        ),
        503 => (
            Throttled,
            "The server is temporarily unavailable or overloaded.".to_owned(),
        ),
        416 => return None,
        400..=499 => (
            Permanent,
            "The server refused the request.".to_owned(),
        ),
        500..=599 => (
            Transient,
            "The server reported an error. It may work again later.".to_owned(),
        ),
        _ => return None,
    };
    let error = TransferError::new(class, Some(status), &message);
    // #249: the app asks for a login and retries with it. A proxy's 407 is in Settings, Proxy.
    Some(if status == 401 {
        error.with_login_required()
    } else {
        error
    })
}

/// [`status_failure`] for an answer after a download's first: a `403` there means a signed link
/// that worked has expired, which needs a fresh link from the browser (report section 5.3, #45).
/// GitHub's release-asset links say so with `618 jwt:expired` (#574).
pub(crate) fn later_status_failure(status: u16) -> Option<TransferError> {
    if matches!(status, 403 | 618) {
        return Some(TransferError::new(
            FailureClass::Permanent,
            Some(status),
            "The download link expired. Get a fresh link from the browser, then choose Use a new link… to continue from where it stopped.",
        ));
    }
    status_failure(status)
}

/// A mirror refusing its ranges with a `403` or `618` (#567): unlike the download's own link
/// ([`later_status_failure`]), the download goes on from its other sources, and a new link for it
/// wouldn't help, so the mirror is named as the one that refused.
pub(crate) fn mirror_refused(error: TransferError) -> TransferError {
    match error.http_status {
        Some(status @ (403 | 618)) => TransferError::new(
            FailureClass::Permanent,
            Some(status),
            &format!(
                "This mirror refused the request (HTTP {status}); its parts come from the other \
                 sources."
            ),
        ),
        _ => error,
    }
}

/// Whether `error` is a server refusing a link that may have expired: `401`, `403`, `404` or `410`
/// (#565, PO decision), or GitHub's `618` (#574). A fresh link for the same file can continue the
/// download, so the bytes a checkpoint recorded are kept for it.
pub(crate) fn link_refused(error: &TransferError) -> bool {
    error.class == FailureClass::Permanent
        && matches!(error.http_status, Some(401 | 403 | 404 | 410 | 618))
}

/// A whole file that doesn't match its checksum (#46, report section 5.3). Permanent (PO decision
/// on #274): retrying gets the same bytes unless they were damaged on the way, so the message says
/// to check the checksum first. A retry by hand still downloads it again, and the part file stays
/// for inspection.
pub(crate) fn checksum_mismatch(algorithm: HashAlgorithm, got: &str) -> TransferError {
    let name = algorithm_name(algorithm);
    TransferError::new(
        FailureClass::Permanent,
        None,
        &format!(
            "The downloaded file doesn't match its {name} checksum (the file's is {got}). Check \
             that the checksum is the one given for this exact file. It was kept as a .vdmpart \
             file, not renamed; retrying downloads it again."
        ),
    )
}

/// Every mirror was used up, and `wrong` of the `mirrors` sent a file that doesn't match its
/// checksum (#589, PO decision): the others couldn't be used. Kept as a part file, as for one link.
pub(crate) fn mirrors_mismatch(
    algorithm: HashAlgorithm,
    wrong: usize,
    mirrors: usize,
) -> TransferError {
    let name = algorithm_name(algorithm);
    let who = if wrong >= mirrors {
        format!("All {mirrors} mirrors")
    } else {
        format!("{wrong} of {mirrors} mirrors")
    };
    let rest = if wrong >= mirrors {
        ""
    } else {
        ", and the others couldn't be used"
    };
    TransferError::new(
        FailureClass::Permanent,
        None,
        &format!(
            "{who} sent a file that doesn't match its {name} checksum{rest}. Check that the \
             checksum is the one given for this exact file. The last one was kept as a .vdmpart \
             file, not renamed; retrying downloads it again."
        ),
    )
}

fn algorithm_name(algorithm: HashAlgorithm) -> &'static str {
    match algorithm {
        HashAlgorithm::Md5 => "MD5",
        HashAlgorithm::Sha1 => "SHA-1",
        HashAlgorithm::Sha224 => "SHA-224",
        HashAlgorithm::Sha256 => "SHA-256",
        HashAlgorithm::Sha384 => "SHA-384",
        HashAlgorithm::Sha512 => "SHA-512",
    }
}

/// A piece that was still bad after it was fetched again `refetches` times (#46, PO decision): the
/// server or a mirror sends bad data. Retrying by hand downloads the whole file again.
pub(crate) fn piece_still_bad(index: usize, count: usize, refetches: u32) -> TransferError {
    TransferError::new(
        FailureClass::Transient,
        None,
        &format!(
            "The downloaded file's piece {} of {count} doesn't match its trusted hash, even after \
             fetching it again {refetches} times: the server sends bad data. It was kept as a \
             .vdmpart file, not renamed; retrying downloads it again.",
            index + 1
        ),
    )
}

/// A piece that was bad again after the whole file was downloaded again, from a server that
/// can't send part of it (#46, PO decision).
pub(crate) fn piece_bad_again(index: usize, count: usize) -> TransferError {
    TransferError::new(
        FailureClass::Transient,
        None,
        &format!(
            "The downloaded file's piece {} of {count} doesn't match its trusted hash, in two \
             downloads of the whole file: the server sends bad data. It was kept as a .vdmpart \
             file, not renamed; retrying downloads it again.",
            index + 1
        ),
    )
}

/// A piece list that can't describe the file: its pieces don't add up to the file's size. The
/// list or the server is wrong, so retrying won't help.
pub(crate) fn piece_list_misfit(count: usize, length: u64, total: u64) -> TransferError {
    TransferError::new(
        FailureClass::Permanent,
        None,
        &format!(
            "The file's trusted piece list doesn't fit it: {count} pieces of {length} bytes \
             can't make up its {total} bytes."
        ),
    )
}

/// A libcurl-side failure.
pub(crate) fn fetch_failure(e: FetchError) -> TransferError {
    match e {
        FetchError::Aborted(reason) => TransferError::new(FailureClass::Permanent, None, &reason),
        FetchError::Cancelled => {
            TransferError::new(FailureClass::Permanent, None, "the transfer was cancelled")
        }
        FetchError::Curl {
            kind,
            code,
            message,
        } => {
            // #252: plain words for the user; libcurl's code and words behind them.
            let (class, words) = curl_failure(kind);
            marked(
                kind,
                TransferError::new(class, None, words)
                    .with_detail(format!("libcurl error {code}: {message}")),
            )
        }
        FetchError::RedirectRefused { kind, message } => {
            let (class, words) = curl_failure(kind);
            TransferError::new(class, None, words).with_detail(message)
        }
        FetchError::Sftp { kind, message } => {
            let (class, words) = curl_failure(kind);
            marked(
                kind,
                TransferError::new(class, None, words).with_detail(format!("SFTP: {message}")),
            )
        }
        FetchError::HostKey(problem) => host_key_failure(problem),
        FetchError::InsecureRedirect { host } => TransferError::new(
            FailureClass::Permanent,
            None,
            &format!(
                "The server redirected to an insecure http:// address on {host}. Continue over \
                 http only if you trust the network you're on."
            ),
        )
        .with_confirm(Confirm::InsecureRedirect { host }),
        FetchError::LocalAddress(AddressProblem { host, address }) => TransferError::new(
            FailureClass::Permanent,
            None,
            &format!(
                "This link from the browser leads to {address}, on this computer or your local \
                 network. Download it only if you expected that."
            ),
        )
        .with_confirm(Confirm::LocalAddress { host, address }),
        FetchError::LoopStopped => {
            TransferError::new(FailureClass::Transient, None, "the libcurl loop stopped")
        }
    }
}

/// An SFTP server's untrusted host key (#53): permanent, so the engine never retries it on its
/// own, with the key for the app to show. An unknown key waits for the user to confirm its
/// fingerprint; a changed one is refused for good.
fn host_key_failure(problem: HostKeyProblem) -> TransferError {
    let HostKeyProblem {
        host,
        port,
        fingerprint,
        pinned,
    } = problem;
    let message = match &pinned {
        None => format!(
            "The server's identity isn't confirmed yet. Check that its host key fingerprint is \
             {fingerprint}, then trust it to continue."
        ),
        Some(before) => format!(
            "The server's host key changed (it was {before}, it is now {fingerprint}). This could \
             be an attack, so the connection was refused."
        ),
    };
    TransferError::new(FailureClass::Permanent, None, &message).with_host_key(HostKeyCheck {
        host,
        port,
        fingerprint,
        pinned,
    })
}

/// `error`, marked by what its kind means for the app, with this computer's route out read from
/// the system ([`velocity_core::adapters::has_default_route`]).
fn marked(kind: CurlFailure, error: TransferError) -> TransferError {
    marked_with(kind, error, velocity_core::adapters::has_default_route)
}

/// `error`, marked by what its kind means for the app. Marked as having no network when no
/// connection could be made (#318): this computer had no route, or the connection timed out. A
/// name that didn't resolve too, but only when `route_out` says this computer has no route to
/// the internet, or can't say (PO decisions on #609): with one, the name doesn't exist, and
/// waiting would never end. A connection the server refused isn't (#587): the server was reached,
/// so the network works. Those get the engine's retries and then a plain failure. Nor is a
/// connection cut after it was made, as the engine's own retries ride that out (#317). A refused
/// login, when the server refused it (#249), or the key couldn't be opened (#592).
fn marked_with(
    kind: CurlFailure,
    error: TransferError,
    route_out: impl FnOnce() -> Result<bool, ErrorCode>,
) -> TransferError {
    match kind {
        CurlFailure::NoNetwork | CurlFailure::Timeout => error.with_no_network(),
        CurlFailure::Resolve if !route_out().unwrap_or(false) => error.with_no_network(),
        // The server refused the login: the app asks for another (#249). So does a key that
        // couldn't be opened, to type its passphrase again (#592).
        CurlFailure::LoginDenied | CurlFailure::KeyUnreadable => error.with_login_required(),
        _ => error,
    }
}

/// A libcurl failure's class and message. Network trouble is worth retrying; a certificate that
/// isn't trusted, a refused protocol or a broken answer is not (TLS verification is never turned
/// off, #69).
fn curl_failure(kind: CurlFailure) -> (FailureClass, &'static str) {
    use FailureClass::{Permanent, Transient};
    match kind {
        // Transient, so a name lost mid-download (a Wi-Fi drop) is tried again; the message says
        // what to check when it never resolves (#250).
        CurlFailure::Resolve => (
            Transient,
            "The server name could not be resolved. Check the link's spelling, the proxy's address \
             if one is set, and the internet connection. Some servers can be reached only over \
             IPv6, which this network may not have.",
        ),
        CurlFailure::Connect => (Transient, "Couldn't connect to the server."),
        // This computer's network, not the server: tried again on the usual schedule (#335).
        CurlFailure::NoNetwork => (
            Transient,
            "This computer has no network connection to the server. Check the Wi-Fi or the \
             cable. Some servers can be reached only over IPv6, which this network may not have.",
        ),
        CurlFailure::Timeout => (Transient, "The connection timed out."),
        CurlFailure::Interrupted => (Transient, "The connection was interrupted."),
        CurlFailure::TlsHandshake => (Transient, "The secure connection couldn't be set up."),
        // #252: why, and what can be done. Verification is never turned off (#69), so none of
        // these suggests it.
        CurlFailure::Certificate(CertificateProblem::Expired) => (
            Permanent,
            "The website's security certificate has expired, so the connection was refused. \
             Its owner needs to renew it. If this is your own server, check this computer's date \
             and time too.",
        ),
        CurlFailure::Certificate(CertificateProblem::WrongHost) => (
            Permanent,
            "The website's security certificate is for another website, so the connection was \
             refused. Check that the link's address is right.",
        ),
        CurlFailure::Certificate(CertificateProblem::NotTrusted) => (
            Permanent,
            "The website's security certificate isn't trusted on this computer, so the connection \
             was refused. It may be self-signed, or from an authority this computer doesn't know.",
        ),
        CurlFailure::Certificate(CertificateProblem::Other) => (
            Permanent,
            "The website's security certificate was refused, so the connection was closed. It may \
             have been revoked, or not be meant for a website.",
        ),
        CurlFailure::TooManyRedirects => (Permanent, "The server redirected too many times."),
        CurlFailure::Refused => (
            Permanent,
            "The address, or a redirect, uses a protocol that is not allowed.",
        ),
        // The only case today: an SFTP link with an HTTPS proxy set (PO decision on #596).
        CurlFailure::ProxyUnsupported => (
            Permanent,
            "SFTP can't go through an HTTPS proxy. Choose an HTTP or SOCKS5 proxy in Settings, \
             Proxy.",
        ),
        CurlFailure::InsecureRedirect => (
            Permanent,
            "The server redirected to an insecure http:// address, which isn't allowed.",
        ),
        CurlFailure::Protocol => (Permanent, "The server sent an unexpected response."),
        CurlFailure::NotFound => (Permanent, "The file wasn't found on the server."),
        CurlFailure::LoginDenied => (
            Permanent,
            "The server refused the login. Check the user name and password.",
        ),
        // Opened on this computer, before the server saw anything (#592).
        CurlFailure::KeyUnreadable => (
            Permanent,
            "The SSH key couldn't be opened. Check the key passphrase, and that the file is a \
             private key.",
        ),
        CurlFailure::AccessDenied => (
            Permanent,
            "The server doesn't let this user read the file.",
        ),
        CurlFailure::EncryptionRefused => (
            Permanent,
            "The server can't encrypt the connection, and this download requires encryption.",
        ),
        CurlFailure::ProxyRefused => (
            Permanent,
            "The proxy refused the connection. Check its user name and password in Settings, Proxy.",
        ),
        CurlFailure::Local => (Permanent, "A local error stopped the transfer."),
        CurlFailure::Other => (Transient, "A network problem occurred."),
    }
}

/// How long a `429` or `503` asks the client to wait (RFC 9110 §10.2.3): delay-seconds or an
/// HTTP date, measured from `now`. A date in the past is no wait. Anything else is ignored.
pub(crate) fn retry_after(head: &ResponseHead, now: SystemTime) -> Option<Duration> {
    let value = head.header("retry-after")?.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // More digits than a u64 holds is a wait longer than any cap.
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(at.duration_since(now).unwrap_or(Duration::ZERO))
}

/// The message for a local disk error a user can fix: a full disk, or a folder V2 may no longer
/// write to (#74). The download keeps its part file, so a retry once it is fixed resumes.
pub(crate) fn disk_message(e: &io::Error) -> Option<&'static str> {
    match e.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
            Some("There is not enough disk space.")
        }
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            Some("Apollo Download Manager isn't allowed to write to that location.")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(status: u16, headers: &[(&str, &str)]) -> ResponseHead {
        ResponseHead {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            http2: false,
            url: "http://example.com/f".to_owned(),
        }
    }

    fn curl(kind: CurlFailure) -> TransferError {
        fetch_failure(FetchError::Curl {
            kind,
            code: 99,
            message: "libcurl's own words".to_owned(),
        })
    }

    #[test]
    fn error_statuses_have_a_class_and_a_message() {
        for (status, class, words) in [
            (
                401,
                FailureClass::Permanent,
                "requires a user name and password",
            ),
            (
                407,
                FailureClass::Permanent,
                "proxy requires authentication",
            ),
            (403, FailureClass::Permanent, "denied"),
            (404, FailureClass::Permanent, "not found"),
            (410, FailureClass::Permanent, "no longer available"),
            (400, FailureClass::Permanent, "refused the request"),
            // RFC 9110 §15.5.9: the server closed an idle connection; the request may be repeated.
            (408, FailureClass::Transient, "timed out"),
            (429, FailureClass::Throttled, "rate limiting"),
            (503, FailureClass::Throttled, "temporarily unavailable"),
            (500, FailureClass::Transient, "reported an error"),
            (502, FailureClass::Transient, "reported an error"),
        ] {
            let e = status_failure(status).unwrap_or_else(|| panic!("{status} is an error"));
            assert_eq!((e.class, e.http_status), (class, Some(status)), "{status}");
            assert!(e.message.contains(words), "{status}: {}", e.message);
            // #252: the window shows "HTTP 404." beside the message; the words don't repeat it.
            assert!(
                !e.message.contains(&status.to_string()),
                "{status}: {}",
                e.message
            );
        }
        let expired = later_status_failure(403).unwrap();
        assert_eq!(expired.http_status, Some(403));
        assert!(
            expired.message.contains("link expired"),
            "{}",
            expired.message
        );
        assert!(!expired.message.contains("403"), "{}", expired.message);
        for status in [200, 206, 301, 416] {
            assert_eq!(status_failure(status), None, "{status}");
        }
    }

    #[test]
    fn githubs_618_is_an_expired_link_whose_bytes_are_kept() {
        // #574: GitHub's release-asset links answer `618 jwt:expired` once their token ran out,
        // where other signed links answer 403.
        let later = later_status_failure(618).expect("618 is an error");
        assert_eq!(
            (later.class, later.http_status),
            (FailureClass::Permanent, Some(618))
        );
        assert!(later.message.contains("link expired"), "{}", later.message);
        let first = status_failure(618).expect("618 is an error");
        assert_eq!(
            (first.class, first.http_status),
            (FailureClass::Permanent, Some(618))
        );
        assert!(
            first.message.contains("may have expired"),
            "{}",
            first.message
        );
        for e in [&later, &first] {
            assert!(!e.message.contains("618"), "{}", e.message);
            assert!(link_refused(e), "a new link continues it: {}", e.message);
        }
    }

    #[test]
    fn a_name_that_does_not_resolve_says_what_to_check() {
        // #250: an IPv6-only server on a network without IPv6 internet fails to resolve on every
        // try, so the message names what to check instead of promising that a retry helps.
        let (class, message) = curl_failure(CurlFailure::Resolve);
        assert_eq!(class, FailureClass::Transient, "a Wi-Fi drop mid-download");
        // libcurl reports a proxy name that doesn't resolve the same way.
        for words in ["spelling", "proxy", "internet connection", "only over IPv6"] {
            assert!(message.contains(words), "{words:?} in {message:?}");
        }
    }

    /// #318: a failure because no connection could be made says so, for HTTP, FTP and SFTP alike,
    /// so the download can wait for the network. Every other failure doesn't: a server that
    /// refused the connection was reached, so the network works and waiting for it would never
    /// end (#587). A name that didn't resolve depends on the route out: see
    /// `an_unresolved_name_waits_for_the_network_only_without_a_route_out` (#609).
    #[test]
    fn only_a_connection_that_could_not_be_made_is_marked_as_no_network() {
        let curl = |kind| {
            fetch_failure(FetchError::Curl {
                kind,
                code: 6,
                message: "x".to_owned(),
            })
        };
        let sftp = |kind| {
            fetch_failure(FetchError::Sftp {
                kind,
                message: "x".to_owned(),
            })
        };
        for kind in [CurlFailure::NoNetwork, CurlFailure::Timeout] {
            assert!(curl(kind).no_network, "{kind:?}");
            assert!(sftp(kind).no_network, "SFTP {kind:?}");
        }
        for (case, kind) in [
            CurlFailure::Connect,
            CurlFailure::Interrupted,
            CurlFailure::TlsHandshake,
            CurlFailure::Certificate(CertificateProblem::Other),
            CurlFailure::NotFound,
            CurlFailure::AccessDenied,
            CurlFailure::ProxyRefused,
            CurlFailure::Local,
            CurlFailure::Other,
        ]
        .into_iter()
        .enumerate()
        {
            // The case's place in the list, not the kind itself, names it (CodeQL reads a certificate as a secret).
            assert!(!curl(kind).no_network, "case {case}");
            assert!(!sftp(kind).no_network, "SFTP case {case}");
        }
        assert!(!status_failure(404).unwrap().no_network);
    }

    /// #609 (PO decisions): a name that didn't resolve is no network only when this computer has
    /// no route to the internet; with one, it is a name that doesn't exist, and the download fails
    /// after its retries instead of waiting forever. When the route can't be read, it waits, as
    /// before. No route and a timeout stay no network whatever the route says.
    #[test]
    fn an_unresolved_name_waits_for_the_network_only_without_a_route_out() {
        let error = || TransferError::new(FailureClass::Transient, None, "x");
        let with = |kind, route: Result<bool, ErrorCode>| marked_with(kind, error(), || route);
        assert!(with(CurlFailure::Resolve, Ok(false)).no_network, "no route");
        assert!(
            !with(CurlFailure::Resolve, Ok(true)).no_network,
            "a route out"
        );
        assert!(
            with(CurlFailure::Resolve, Err(ErrorCode::Io)).no_network,
            "unknown"
        );
        for kind in [CurlFailure::NoNetwork, CurlFailure::Timeout] {
            assert!(with(kind, Ok(true)).no_network, "{kind:?}");
        }
        assert!(!with(CurlFailure::Connect, Ok(false)).no_network);
        // The route is asked only for a name that didn't resolve.
        let asked = std::cell::Cell::new(false);
        marked_with(CurlFailure::Timeout, error(), || {
            asked.set(true);
            Ok(true)
        });
        assert!(!asked.get());
    }

    #[test]
    fn network_failures_are_transient_and_trust_failures_are_not() {
        for (case, (kind, class, words)) in [
            (
                CurlFailure::Resolve,
                FailureClass::Transient,
                "name could not be resolved",
            ),
            (CurlFailure::Connect, FailureClass::Transient, "connect"),
            (CurlFailure::Timeout, FailureClass::Transient, "timed out"),
            (
                CurlFailure::Interrupted,
                FailureClass::Transient,
                "interrupted",
            ),
            (
                CurlFailure::TlsHandshake,
                FailureClass::Transient,
                "secure connection",
            ),
            (
                CurlFailure::Other,
                FailureClass::Transient,
                "network problem",
            ),
            (
                CurlFailure::Certificate(CertificateProblem::Other),
                FailureClass::Permanent,
                "certificate",
            ),
            (
                CurlFailure::TooManyRedirects,
                FailureClass::Permanent,
                "redirected too many times",
            ),
            (CurlFailure::Refused, FailureClass::Permanent, "not allowed"),
            (
                CurlFailure::Protocol,
                FailureClass::Permanent,
                "unexpected response",
            ),
            (CurlFailure::Local, FailureClass::Permanent, "local"),
            (
                CurlFailure::InsecureRedirect,
                FailureClass::Permanent,
                "insecure http://",
            ),
            (
                CurlFailure::NotFound,
                FailureClass::Permanent,
                "wasn't found",
            ),
            (
                CurlFailure::LoginDenied,
                FailureClass::Permanent,
                "refused the login",
            ),
            (
                CurlFailure::AccessDenied,
                FailureClass::Permanent,
                "read the file",
            ),
            (
                CurlFailure::EncryptionRefused,
                FailureClass::Permanent,
                "can't encrypt",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            // The case's place in the list, not the kind itself, names it (CodeQL reads a
            // certificate as a secret).
            let e = curl(kind);
            assert_eq!(e.class, class, "case {case}");
            assert!(e.message.contains(words), "case {case}: {}", e.message);
            // #252: the message is plain words; libcurl's code and words go to the detail, which
            // the window shows behind "Technical details" and the log keeps.
            assert!(!e.message.contains("libcurl"), "case {case}: {}", e.message);
            assert_eq!(
                e.detail.as_deref(),
                Some("libcurl error 99: libcurl's own words"),
                "case {case}"
            );
        }
    }

    #[test]
    fn a_429_says_what_the_server_did_not_what_the_app_does_next() {
        // #597 (campaign H67): a download that failed on 429 still said "waits before trying
        // again". A wait says so with its own "Trying again (n of 15)."; the failure alone doesn't.
        let e = status_failure(429).unwrap();
        assert_eq!(e.class, FailureClass::Throttled);
        assert_eq!(e.message, "The server is rate limiting requests.");
    }

    #[test]
    fn a_key_that_cant_be_opened_asks_for_another_login_and_says_why() {
        // #592: a wrong passphrase was reported as the server refusing the login, though the
        // server never saw the key. The login window still opens, to type the passphrase again.
        let e = fetch_failure(FetchError::Sftp {
            kind: CurlFailure::KeyUnreadable,
            message: "the private key couldn't be opened: SshKey: cryptographic error".to_owned(),
        });
        assert!(e.login_required);
        assert_eq!(e.class, FailureClass::Permanent);
        assert!(e.message.contains("passphrase"), "{}", e.message);
        assert!(!e.message.contains("refused"), "{}", e.message);
        assert_eq!(
            e.detail.as_deref(),
            Some("SFTP: the private key couldn't be opened: SshKey: cryptographic error")
        );
    }

    #[test]
    fn only_a_refused_login_asks_for_another() {
        // #249: HTTP's 401, FTP's and SFTP's refused login ask for a new login. A file this user
        // may not read doesn't, and the proxy's login is in Settings.
        assert!(status_failure(401).unwrap().login_required);
        assert!(curl(CurlFailure::LoginDenied).login_required);
        let sftp = fetch_failure(FetchError::Sftp {
            kind: CurlFailure::LoginDenied,
            message: "the server refused the login".to_owned(),
        });
        assert!(sftp.login_required);
        assert!(
            sftp.message.contains("refused the login"),
            "{}",
            sftp.message
        );
        for e in [
            status_failure(403).unwrap(),
            status_failure(404).unwrap(),
            status_failure(407).unwrap(),
            curl(CurlFailure::AccessDenied),
            curl(CurlFailure::ProxyRefused),
        ] {
            assert!(!e.login_required, "{}", e.message);
        }
        assert!(
            !curl(CurlFailure::AccessDenied).message.contains("login"),
            "a file refused to a working login is about the file"
        );
    }

    #[test]
    fn a_refused_certificate_says_why_and_what_to_do_without_offering_to_skip_the_check() {
        // #252: each case in its own plain words. TLS verification is never turned off (#69), so
        // no message may suggest it.
        for (problem, words) in [
            (CertificateProblem::Expired, "expired"),
            (CertificateProblem::WrongHost, "for another website"),
            (
                CertificateProblem::NotTrusted,
                "isn't trusted on this computer",
            ),
            (CertificateProblem::Other, "refused"),
        ] {
            let e = curl(CurlFailure::Certificate(problem));
            assert_eq!(e.class, FailureClass::Permanent, "{problem:?}");
            assert!(e.message.contains(words), "{problem:?}: {}", e.message);
            let lower = e.message.to_lowercase();
            for never in ["ignore", "skip", "disable", "turn off", "insecure"] {
                assert!(!lower.contains(never), "{problem:?}: {}", e.message);
            }
            // #601: one space between words, never a run left over from the source's line breaks.
            assert!(!e.message.contains("  "), "{problem:?}: {}", e.message);
        }
    }

    #[test]
    fn an_untrusted_host_key_is_permanent_and_carries_the_key() {
        let unknown = fetch_failure(FetchError::HostKey(HostKeyProblem {
            host: "files.example.org".to_owned(),
            port: 22,
            fingerprint: "SHA256:new".to_owned(),
            pinned: None,
        }));
        assert_eq!(unknown.class, FailureClass::Permanent);
        assert!(!unknown.retryable);
        assert!(
            unknown.message.contains("SHA256:new"),
            "{}",
            unknown.message
        );
        assert!(unknown.message.contains("trust it"), "{}", unknown.message);
        let check = unknown.host_key.expect("the key for the app to show");
        assert_eq!(
            (check.host.as_str(), check.port, check.fingerprint.as_str()),
            ("files.example.org", 22, "SHA256:new")
        );
        assert_eq!(check.pinned, None);

        let changed = fetch_failure(FetchError::HostKey(HostKeyProblem {
            host: "files.example.org".to_owned(),
            port: 22,
            fingerprint: "SHA256:new".to_owned(),
            pinned: Some("SHA256:old".to_owned()),
        }));
        assert_eq!(changed.class, FailureClass::Permanent);
        assert!(changed.message.contains("changed"), "{}", changed.message);
        assert!(
            changed.message.contains("SHA256:old"),
            "{}",
            changed.message
        );
        assert_eq!(
            changed.host_key.and_then(|c| c.pinned).as_deref(),
            Some("SHA256:old")
        );
    }

    #[test]
    fn an_sftp_failure_keeps_its_kind_and_its_own_words() {
        let e = fetch_failure(FetchError::Sftp {
            kind: CurlFailure::NotFound,
            message: "no such file".to_owned(),
        });
        assert_eq!(e.class, FailureClass::Permanent);
        assert!(e.message.contains("wasn't found"), "{}", e.message);
        assert!(!e.message.contains("no such file"), "{}", e.message);
        assert_eq!(e.detail.as_deref(), Some("SFTP: no such file"));
        assert!(e.host_key.is_none());
    }

    #[test]
    fn an_sftp_link_through_an_https_proxy_names_the_proxy() {
        // #596: it said "The address, or a redirect, uses a protocol that is not allowed."
        let e = fetch_failure(FetchError::Sftp {
            kind: CurlFailure::ProxyUnsupported,
            message: "SFTP can't go through an HTTPS proxy; choose an HTTP or SOCKS5 proxy in \
                      Settings, Proxy"
                .to_owned(),
        });
        assert_eq!(e.class, FailureClass::Permanent);
        assert!(e.message.contains("HTTPS proxy"), "{}", e.message);
        assert!(e.message.contains("Settings, Proxy"), "{}", e.message);
        assert!(!e.message.contains("not allowed"), "{}", e.message);
        assert!(!e.no_network && !e.login_required);
    }

    #[test]
    fn a_refused_redirect_is_permanent_and_says_why() {
        let e = fetch_failure(FetchError::RedirectRefused {
            kind: CurlFailure::InsecureRedirect,
            message: "a redirect from https:// to http://, which isn't allowed".to_owned(),
        });
        assert_eq!((e.class, e.http_status), (FailureClass::Permanent, None));
        assert!(e.message.contains("insecure http://"), "{}", e.message);
        assert_eq!(
            e.detail.as_deref(),
            Some("a redirect from https:// to http://, which isn't allowed")
        );
        assert!(!e.message.contains("libcurl"), "{}", e.message);
    }

    #[test]
    fn an_unconfirmed_redirect_to_http_waits_for_the_user() {
        let e = fetch_failure(FetchError::InsecureRedirect {
            host: "mirror.example.com".to_owned(),
        });
        assert_eq!(e.class, FailureClass::Permanent, "never retried on its own");
        assert_eq!(
            e.confirm.as_deref(),
            Some(&Confirm::InsecureRedirect {
                host: "mirror.example.com".to_owned()
            })
        );
        assert!(e.message.contains("mirror.example.com"), "{}", e.message);
    }

    #[test]
    fn a_link_from_the_browser_to_a_local_address_waits_for_the_user() {
        let e = fetch_failure(FetchError::LocalAddress(AddressProblem {
            host: "router.example".to_owned(),
            address: "192.168.1.1".to_owned(),
        }));
        assert_eq!(e.class, FailureClass::Permanent, "never retried on its own");
        assert_eq!(
            e.confirm.as_deref(),
            Some(&Confirm::LocalAddress {
                host: "router.example".to_owned(),
                address: "192.168.1.1".to_owned(),
            })
        );
        // The address the link really leads to is what the user must see (ADR-0006).
        assert!(e.message.contains("192.168.1.1"), "{}", e.message);
    }

    #[test]
    fn retry_after_reads_seconds_and_http_dates() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_784_000_000);
        let date = |t: SystemTime| httpdate::fmt_http_date(t);
        let cases = [
            ("5", Some(Duration::from_secs(5))),
            (" 120 ", Some(Duration::from_secs(120))),
            ("0", Some(Duration::ZERO)),
            ("-1", None),
            ("5.5", None),
            ("soon", None),
            ("", None),
        ];
        for (value, expected) in cases {
            let h = head(429, &[("Retry-After", value)]);
            assert_eq!(retry_after(&h, now), expected, "{value:?}");
        }
        let later = date(now + Duration::from_secs(30));
        assert_eq!(
            retry_after(&head(503, &[("retry-after", &later)]), now),
            Some(Duration::from_secs(30))
        );
        let earlier = date(now - Duration::from_secs(30));
        assert_eq!(
            retry_after(&head(503, &[("Retry-After", &earlier)]), now),
            Some(Duration::ZERO)
        );
        // RFC 9110 §5.6.7: the two obsolete date formats are accepted too.
        for obsolete in ["Sunday, 06-Nov-94 08:49:37 GMT", "Sun Nov  6 08:49:37 1994"] {
            let then = SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777);
            let h = head(503, &[("Retry-After", obsolete)]);
            assert_eq!(
                retry_after(&h, then - Duration::from_secs(7)),
                Some(Duration::from_secs(7)),
                "{obsolete}"
            );
        }
        assert_eq!(retry_after(&head(429, &[]), now), None);
    }

    #[test]
    fn a_full_disk_says_so() {
        for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
            let message = disk_message(&io::Error::from(kind)).expect("a disk message");
            assert!(message.contains("not enough disk space"), "{message}");
        }
    }

    /// A refused write has its own message since #74; before, only the system's text was shown.
    #[test]
    fn a_refused_write_says_so() {
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::ReadOnlyFilesystem,
        ] {
            let message = disk_message(&io::Error::from(kind)).expect("a disk message");
            assert!(message.contains("isn't allowed to write"), "{message}");
        }
        assert_eq!(
            disk_message(&io::Error::from(io::ErrorKind::NotFound)),
            None,
            "other errors keep the system's text"
        );
    }
}
