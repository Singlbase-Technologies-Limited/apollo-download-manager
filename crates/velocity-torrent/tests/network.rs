//! How the torrent helper reaches peers (#62's tracker and port-mapping part): limits, trackers
//! and re-announce, peers, extra trackers, and the listening port. Peers are libtorrent sessions
//! on loopback found through local trackers; DHT, peer exchange, local peer discovery and port
//! mapping are off, so nothing leaves the machine. And through the user's proxy (#192).

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use common::*;
use velocity_core::proxy::{Proxy, ProxyKind};
use velocity_core::torrent_engine::{PortMapState, TrackerState, MAX_RATE_LIMIT};
use velocity_core::transfer::Credentials;
use velocity_test_http::proxy::Socks5Proxy;

fn helper_with(settings: TorrentSettings) -> (SupervisedTorrentEngine, Receiver<TorrentEvent>) {
    let mut engine = helper();
    let events = engine.subscribe();
    engine.set_settings(settings).unwrap();
    (engine, events)
}

fn completed(s: &TorrentSnapshot) -> bool {
    s.status == DownloadStatus::Completed
}

/// A port nothing listens on now, free for TCP and UDP as libtorrent needs (#438).
fn free_port() -> u16 {
    let port = velocity_torrent::engine::free_listen_port();
    assert_ne!(port, 0, "no port free for both TCP and UDP");
    port
}

/// V1's `download_limit_and_global_upload_limit_reach_the_engine`, first half: a torrent's own
/// download limit holds it back. 257,768 bytes at 32 KiB/s take about 8 s.
#[test]
fn a_torrents_download_limit_reaches_libtorrent() {
    let name = "v1-multi";
    let seed_dir = Dir::new("limit-down-seed");
    let dir = Dir::new("limit-down");
    let seeder = seed(name, &seed_dir.0);
    let (mut engine, events) = helper_with(OFF);
    let started = Instant::now();
    let id = engine
        .add(TorrentSpec {
            download_limit: 32 * 1024,
            ..spec(file(name), &dir.0, vec![tracker(seeder.port)])
        })
        .unwrap();
    wait_snapshot(&events, id, "completed", 120, completed);
    // Generous for the rate limiter's bursts, as V1's was.
    assert!(
        started.elapsed() > Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        engine.set_limits(id, MAX_RATE_LIMIT + 1, 0),
        Err(ErrorCode::InvalidInput)
    );
    assert_eq!(
        engine.set_limits(TorrentId(999), 0, 0),
        Err(ErrorCode::NotFound)
    );
    engine.set_limits(id, 0, 0).unwrap();
}

/// How long a leecher on 127.0.0.1 takes to get `name` from the helper, connecting to the
/// helper's port itself: with several peers on one address, a tracker's list can't name the
/// helper reliably, since libtorrent keeps one entry per address.
fn leech_time(name: &str, test: &str, engine: &SupervisedTorrentEngine) -> Duration {
    let dir = Dir::new(test);
    let port = engine.network().unwrap().listen_port;
    let session = new_session(&SessionConfig {
        listen_interfaces: loopback_listen(),
        user_agent: "velocity-test-leecher".into(),
        ..Default::default()
    })
    .unwrap();
    let id = session
        .add(&AddParams {
            torrent: std::fs::read(corpus().join(format!("{name}.torrent"))).unwrap(),
            save_path: dir.0.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap();
    listening(&session, "the leecher");
    let started = Instant::now();
    session.connect_peer(id, "127.0.0.1", port).unwrap();
    wait_for("the leecher to finish", 120, || {
        session.status(id).unwrap().is_seeding
    });
    started.elapsed()
}

/// V1's `download_limit_and_global_upload_limit_reach_the_engine`, second half, and its
/// `set_upload_limit`. The global limits reach libtorrent's session settings
/// (`engine::tests::the_session_follows_the_settings`), but libtorrent doesn't apply them to peers
/// on the local network, as with V1, so on loopback they can't be seen. A torrent's own upload
/// limit applies to every peer: set while it seeds, it holds a downloader back.
#[test]
fn a_torrents_upload_limit_holds_back_even_a_local_peer_and_the_global_one_doesnt() {
    let name = "v1-multi";
    let dir = Dir::new("limit-up");
    let tracker = swarm_tracker();
    let (mut engine, events) = helper_with(TorrentSettings {
        upload_limit: 32 * 1024,
        ..OFF
    });
    place_files(name, &dir.0);
    let id = engine
        .add(TorrentSpec {
            seeding: SeedPolicy::Unlimited {},
            ..spec(file(name), &dir.0, vec![tracker.clone()])
        })
        .unwrap();
    wait_snapshot(&events, id, "seeding", 60, |s| {
        s.status == DownloadStatus::Seeding
    });
    let global = leech_time(name, "limit-up-leech-1", &engine);
    assert!(global < Duration::from_secs(4), "{global:?}");

    // 257,768 bytes at 32 KiB/s take about 8 s.
    engine.set_limits(id, 32 * 1024, 0).unwrap();
    let own = leech_time(name, "limit-up-leech-2", &engine);
    assert!(own > Duration::from_secs(4), "{own:?}");
}

/// V1's `tracker_errors_are_shown_and_a_reannounce_recovers`.
#[test]
fn tracker_errors_are_shown_and_a_reannounce_recovers() {
    let name = "v2-multi";
    let seed_dir = Dir::new("tracker-error-seed");
    let dir = Dir::new("tracker-error");
    let seeder = seed(name, &seed_dir.0);
    let failing = Arc::new(AtomicBool::new(true));
    let (url, announces) = switchable_tracker(seeder.port, Arc::clone(&failing));
    let (mut engine, events) = helper_with(OFF);
    let id = engine.add(spec(file(name), &dir.0, vec![url])).unwrap();

    let mut shown = None;
    wait_for("the tracker error to show", 60, || {
        shown = engine
            .trackers(id)
            .unwrap()
            .into_iter()
            .find(|t| t.state == TrackerState::Error);
        shown.is_some()
    });
    let shown = shown.unwrap();
    assert_eq!(shown.message.as_deref(), Some("tracker offline (test)"));
    assert!(shown.fails >= 1);
    // Redacted: the passkey in the path never leaves the helper.
    assert!(!shown.url.contains("s3cretpasskey"), "{}", shown.url);
    assert!(shown.url.ends_with("/…"), "{}", shown.url);
    assert_eq!(
        engine.snapshot().unwrap()[0].progress.completed_bytes,
        0,
        "no peer without the tracker"
    );

    failing.store(false, Ordering::SeqCst);
    let before = announces.load(Ordering::SeqCst);
    engine.reannounce(id).unwrap();
    wait_snapshot(&events, id, "completed", 120, completed);
    assert!(announces.load(Ordering::SeqCst) > before);
    assert!(engine
        .trackers(id)
        .unwrap()
        .iter()
        .any(|t| t.state == TrackerState::Working));
    assert_eq!(engine.reannounce(TorrentId(999)), Err(ErrorCode::NotFound));
}

/// The peers list shows the peer a torrent downloads from.
#[test]
fn a_torrents_peers_are_listed() {
    let name = "v1-multi";
    let seed_dir = Dir::new("peers-seed");
    let dir = Dir::new("peers");
    let seeder = seed(name, &seed_dir.0);
    let (mut engine, _events) = helper_with(OFF);
    // Slow, so the peer stays connected while the test looks.
    let id = engine
        .add(TorrentSpec {
            download_limit: 16 * 1024,
            ..spec(file(name), &dir.0, vec![tracker(seeder.port)])
        })
        .unwrap();
    // A peer is listed once connected, and known as a seed once its piece list (bitfield) came.
    let mut peers = Vec::new();
    wait_for("a seed among the peers", 60, || {
        peers = engine.peers(id).unwrap();
        peers.iter().any(|p| p.seed)
    });
    let peer = &peers[0];
    assert_eq!((peer.ip.as_str(), peer.port), ("127.0.0.1", seeder.port));
    assert!(peer.seed);
    assert_eq!(peer.progress_permille, 1000);
    assert_eq!(engine.peers(TorrentId(999)), Err(ErrorCode::NotFound));
}

/// A BitTorrent peer on a plain TCP socket, for #560: it answers the helper's unencrypted
/// handshake, then only waits, and says when the helper closed that connection. An encrypted
/// attempt is turned away, so the helper tries again in plain text.
fn tcp_peer() -> (u16, Receiver<&'static str>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut theirs = [0u8; 68];
            if stream.read_exact(&mut theirs).is_err()
                || &theirs[..20] != b"\x13BitTorrent protocol"
            {
                continue;
            }
            let mut ours = Vec::with_capacity(68);
            ours.extend_from_slice(b"\x13BitTorrent protocol");
            ours.extend_from_slice(&[0; 8]);
            ours.extend_from_slice(&theirs[28..48]);
            ours.extend_from_slice(b"-VT0000-560560560560");
            if stream.write_all(&ours).is_err() {
                continue;
            }
            let _ = tx.send("connected");
            // Whatever the helper sends is read and dropped, until it closes the connection.
            let mut buf = [0u8; 4096];
            while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
            let _ = tx.send("closed");
            return;
        }
    });
    (port, rx)
}

/// #560 (#471's setting: "they stop rather than use another"): choosing an adapter closes the
/// peer connections already open; libtorrent applies the adapter to new sockets only. In the
/// field, TCP connections over Wi-Fi went on downloading after torrents were bound to a VPN.
#[test]
fn choosing_an_adapter_closes_the_peer_connections_already_open() {
    let adapter = velocity_core::adapters::network_adapters()
        .unwrap()
        .into_iter()
        .find(|a| a.up && a.id != "lo" && !a.name.to_lowercase().contains("loopback"))
        .expect("this test needs a connected network adapter other than loopback");
    let name = "v1-multi";
    let dir = Dir::new("adapter");
    let (peer_port, peer) = tcp_peer();
    let (mut engine, _events) = helper_with(OFF);
    engine
        .add(spec(file(name), &dir.0, vec![tracker(peer_port)]))
        .unwrap();
    assert_eq!(
        peer.recv_timeout(Duration::from_secs(60)),
        Ok("connected"),
        "the helper reaches the peer over TCP"
    );

    engine
        .set_settings(TorrentSettings {
            network_adapter: Some(adapter.id.clone()),
            ..OFF
        })
        .unwrap();
    assert_eq!(
        peer.recv_timeout(Duration::from_secs(20)),
        Ok("closed"),
        "the connection open before the adapter was chosen is closed"
    );
}

/// V1's `extra_trackers`: trackers from the settings reach every torrent added from then on.
#[test]
fn extra_trackers_reach_new_torrents() {
    let name = "v1-single";
    let seed_dir = Dir::new("extra-seed");
    let dir = Dir::new("extra");
    let seeder = seed(name, &seed_dir.0);
    let (mut engine, events) = helper_with(TorrentSettings {
        extra_trackers: vec![tracker(seeder.port)],
        ..OFF
    });
    let id = engine.add(spec(file(name), &dir.0, vec![])).unwrap();
    wait_snapshot(&events, id, "completed", 120, completed);
    assert_eq!(engine.trackers(id).unwrap().len(), 1);
    assert_eq!(
        engine.set_settings(TorrentSettings {
            extra_trackers: vec!["ftp://t.test/a".into()],
            ..OFF
        }),
        Err(ErrorCode::InvalidUrl)
    );
}

/// #521 (PO decision): with no torrent, the helper listens nowhere, even after a settings change;
/// the first torrent, paused or not, opens its port.
#[test]
fn the_helper_listens_nowhere_until_a_torrent_is_added() {
    let dir = Dir::new("offline-until-torrent");
    let (mut engine, _events) = helper_with(OFF);
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(2) {
        assert_eq!(
            engine.network().unwrap().listen_port,
            0,
            "listening with no torrent"
        );
        thread::sleep(Duration::from_millis(100));
    }
    engine
        .set_settings(TorrentSettings {
            listen_port: free_port(),
            ..OFF
        })
        .unwrap();
    thread::sleep(Duration::from_millis(500));
    assert_eq!(
        engine.network().unwrap().listen_port,
        0,
        "a settings change went online"
    );

    with_a_paused_torrent(&mut engine, &dir);
    wait_for("the port once a torrent is added", 30, || {
        engine.network().unwrap().listen_port != 0
    });
}

/// A paused torrent, so the helper listens (#521) without downloading anything.
fn with_a_paused_torrent(engine: &mut SupervisedTorrentEngine, dir: &Dir) {
    engine
        .add(TorrentSpec {
            paused: true,
            ..spec(file("v1-multi"), &dir.0, Vec::new())
        })
        .unwrap();
}

/// The helper listens on the port the settings name, and says when it can't.
#[test]
fn the_helper_listens_on_the_port_set_and_reports_one_it_cant_open() {
    let (mut engine, _events) = helper_with(OFF);
    let dir = Dir::new("listen-port");
    with_a_paused_torrent(&mut engine, &dir);
    let mut network = engine.network().unwrap();
    wait_for("a random port", 30, || {
        network = engine.network().unwrap();
        network.listen_port != 0
    });
    assert_eq!(network.listen_error, None);
    assert_eq!(network.port_mapping, PortMapState::Off {});

    let port = free_port();
    engine
        .set_settings(TorrentSettings {
            listen_port: port,
            ..OFF
        })
        .unwrap();
    wait_for("the port set", 30, || {
        engine.network().unwrap().listen_port == port
    });

    // Taken by someone else, on every interface. On Linux libtorrent moves on to the next free
    // port, and the helper says so (PO decision on #62). Windows lets libtorrent's socket, opened
    // for address reuse, share a port with one that didn't ask for exclusive use, as Rust's
    // listener doesn't: the helper then listens on it, with nothing to report (docs/TORRENTS.md).
    #[cfg(unix)]
    {
        let taken = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let busy = taken.local_addr().unwrap().port();
        engine
            .set_settings(TorrentSettings {
                listen_port: busy,
                ..OFF
            })
            .unwrap();
        let mut network = engine.network().unwrap();
        wait_for("the move to be reported", 30, || {
            network = engine.network().unwrap();
            network.listen_error.is_some()
        });
        assert_ne!(network.listen_port, busy);
        assert_ne!(network.listen_port, 0);
        assert_eq!(
            network.listen_error.as_deref(),
            Some(
                format!(
                    "port {busy} couldn't be opened; listening on {}",
                    network.listen_port
                )
                .as_str()
            )
        );
        drop(taken);
    }
    assert_eq!(
        engine.set_settings(TorrentSettings {
            listen_port: 80,
            ..OFF
        }),
        Err(ErrorCode::InvalidInput)
    );
}

/// #192 (PO decision): with a SOCKS5 proxy, given before the settings as the supervisor does,
/// the tracker and the peer are reached through it, with its login, and the torrent's files are
/// right.
#[test]
fn trackers_and_peers_go_through_a_socks5_proxy() {
    let name = "v1-multi";
    let seed_dir = Dir::new("proxy-seed");
    let dir = Dir::new("proxy");
    let seeder = seed(name, &seed_dir.0);
    let tracker = tracker(seeder.port);
    let proxy = Socks5Proxy::start(Some(("proxy-user", "PROXY-PASSWORD-192")), &[]);
    let mut engine = helper();
    let events = engine.subscribe();
    engine
        .set_proxy(Some(Proxy {
            kind: ProxyKind::Socks5,
            host: "127.0.0.1".to_owned(),
            port: proxy.port(),
            login: Some(Credentials {
                user_name: "proxy-user".to_owned(),
                password: "PROXY-PASSWORD-192".into(),
            }),
        }))
        .unwrap();
    engine.set_settings(OFF).unwrap();
    let id = engine
        .add(spec(file(name), &dir.0, vec![tracker.clone()]))
        .unwrap();
    wait_snapshot(&events, id, "completed", 120, completed);
    for (path, _) in files_of(name) {
        assert_eq!(
            digest_on_disk(&dir.0, &path),
            content_digest(name, &path),
            "{path}"
        );
    }
    let record = proxy.record();
    let tracker_at = tracker
        .trim_start_matches("http://")
        .trim_end_matches("/announce")
        .to_owned();
    assert!(
        record.targets.contains(&tracker_at),
        "the tracker: {record:?}"
    );
    assert!(
        record
            .targets
            .contains(&format!("127.0.0.1:{}", seeder.port)),
        "the peer: {record:?}"
    );
    assert_eq!(record.refused, 0, "{record:?}");
}

/// `name`'s corpus torrent with `private: 1` in its info dictionary, the key after `pieces`.
fn private_torrent(name: &str) -> Vec<u8> {
    let bytes = std::fs::read(corpus().join(format!("{name}.torrent"))).unwrap();
    let end = bytes.len() - 2;
    assert_eq!(&bytes[end..], b"ee", "the info dictionary ends the file");
    [&bytes[..end], b"7:privatei1e", &bytes[end..]].concat()
}

const EXTRA: &str = "http://127.0.0.1:9/announce";

fn with_extra_tracker() -> TorrentSettings {
    TorrentSettings {
        extra_trackers: vec![EXTRA.to_owned()],
        ..OFF
    }
}

/// #377: an extra tracker would learn a private torrent's hash and the user's address.
#[test]
fn a_private_torrent_gets_no_extra_tracker() {
    let dir = Dir::new("private-file");
    let path = dir.0.join("private.torrent");
    std::fs::write(&path, private_torrent("v1-single")).unwrap();
    let own = "http://127.0.0.1:8/announce".to_owned();
    let (mut engine, _events) = helper_with(with_extra_tracker());
    let id = engine
        .add(spec(TorrentSource::File { path }, &dir.0, vec![own]))
        .unwrap();
    let urls: Vec<String> = engine
        .trackers(id)
        .unwrap()
        .into_iter()
        .map(|t| t.url)
        .collect();
    assert_eq!(urls.len(), 1, "only its own tracker: {urls:?}");
    assert!(urls[0].contains(":8"), "{urls:?}");
}

/// A public torrent still gets them: the rule is about private torrents only.
#[test]
fn a_public_torrent_still_gets_the_extra_tracker() {
    let dir = Dir::new("public-file");
    let (mut engine, _events) = helper_with(with_extra_tracker());
    let id = engine
        .add(spec(file("v1-single"), &dir.0, Vec::new()))
        .unwrap();
    assert_eq!(engine.trackers(id).unwrap().len(), 1);
}

/// #559: going online starts the DHT only once its bootstrap nodes are resolved, after the first
/// torrent was added, and libtorrent then waited for its round-robin timer (15 minutes for one
/// torrent) before asking the DHT for that torrent's peers. The helper now asks as soon as the
/// DHT runs. The bootstrap node is a UDP socket that records what it's sent and never answers. It
/// listens on the machine's own address, not loopback, which libtorrent keeps out of the DHT;
/// nothing leaves the machine.
#[test]
fn the_first_torrent_is_looked_up_on_the_dht_as_soon_as_it_starts() {
    let router = std::net::UdpSocket::bind((own_address(), 0)).unwrap();
    router
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let node = router.local_addr().unwrap().to_string();
    let (mut engine, _events) = helper_with(TorrentSettings {
        dht: true,
        dht_bootstrap_nodes: vec![node],
        ..OFF
    });
    let dir = Dir::new("dht-first-torrent");
    let uri = manifest()["magnets"]["v1-multi"]
        .as_str()
        .unwrap()
        .to_owned();
    let hash = uri["magnet:?xt=urn:btih:".len()..][..40].to_owned();
    engine
        .add(spec(TorrentSource::Magnet { uri }, &dir.0, Vec::new()))
        .unwrap();

    let mut packet = [0u8; 2048];
    let mut queries = Vec::new();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(20) {
        let Ok(n) = router.recv(&mut packet) else {
            continue;
        };
        let query = String::from_utf8_lossy(&packet[..n]).into_owned();
        if query.contains("get_peers") && hex(&packet[..n]).contains(&hash) {
            return;
        }
        queries.push(query);
    }
    panic!("no DHT lookup of {hash} in 20 s; the node was sent {queries:?}");
}

/// The machine's IPv4 address on its default route. Connecting a UDP socket sends nothing: it
/// only picks the local address, here towards TEST-NET-1 (RFC 5737).
fn own_address() -> std::net::IpAddr {
    let probe = std::net::UdpSocket::bind(("0.0.0.0", 0)).unwrap();
    probe
        .connect(("192.0.2.1", 9))
        .expect("this test needs an IPv4 network address other than loopback");
    let address = probe.local_addr().unwrap().ip();
    assert!(
        !address.is_unspecified() && !address.is_loopback(),
        "{address}"
    );
    address
}
