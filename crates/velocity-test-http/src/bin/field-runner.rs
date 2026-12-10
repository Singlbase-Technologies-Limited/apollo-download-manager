//! Serves the field campaign's controlled cases to the installed app (#576): each case is a
//! [`TestServer`] (or an FTP server) on 127.0.0.1 that misbehaves the way the case needs, until
//! the runner is stopped. Test code, used by hand; see `tests/field/README.md`.
//!
//! ```text
//! cargo run -p velocity-test-http --bin field-runner -- --out <folder> [--control <file>]
//! ```
//!
//! It writes `<folder>/cases.json` (each case's id, link, file name, size and reference copy) and
//! `<folder>/ref/`, the bytes each link should end as. Lines on standard input, or appended to the --control file:
//! `stop <id>`, `start <id>` (the same port again), `change <id>` (the case's next version of the
//! file, on the same port), `list` and `quit`.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use velocity_test_http::ftp::{FtpOptions, FtpServer};
use velocity_test_http::{
    seeded_bytes, AnsweringLimit, CutRanges, FileHeaders, FirstStatuses, Freeze, RangeMode,
    ServerOptions, TestServer,
};

const MIB: usize = 1024 * 1024;

/// One version of what a case's server serves: its files and how it behaves.
#[derive(Clone)]
struct Setup {
    files: Vec<(String, Vec<u8>)>,
    options: ServerOptions,
}

/// A case served over HTTP: its versions, in the order `change` goes through them.
struct HttpCase {
    id: &'static str,
    note: &'static str,
    /// The file the link names.
    file: String,
    versions: Vec<Setup>,
    /// Which version is served now.
    version: usize,
    addr: SocketAddr,
    server: Option<TestServer>,
}

impl HttpCase {
    fn link(&self) -> String {
        format!("http://{}/{}", self.addr, self.file)
    }

    fn setup(&self) -> Setup {
        self.versions[self.version].clone()
    }
}

fn plain(name: &str, data: Vec<u8>, options: ServerOptions) -> Setup {
    Setup {
        files: vec![(name.to_owned(), data)],
        options,
    }
}

fn etag(tag: &str) -> FileHeaders {
    FileHeaders {
        etag: Some(format!("\"{tag}\"")),
        last_modified: Some("Wed, 09 Dec 2026 10:00:00 GMT".to_owned()),
        ..FileHeaders::default()
    }
}

/// Throttles every connection to `kib` KiB/s, so a case lasts long enough to pause or watch.
fn slow(kib: u64) -> ServerOptions {
    ServerOptions {
        throttle_bytes_per_sec: Some(kib * 1024),
        ..ServerOptions::default()
    }
}

fn main() {
    let (out, control) = match parse_args() {
        Ok(args) => args,
        Err(e) => {
            eprintln!("{e}\nusage: field-runner --out <folder> [--control <file>]");
            std::process::exit(2);
        }
    };
    let refs = out.join("ref");
    std::fs::create_dir_all(&refs).expect("create the reference folder");

    let mut cases = http_cases();
    // Mirrors for C23, started first so the main server can name them.
    let c23 = seeded_bytes(8 * MIB, 23);
    let good_mirror = TestServer::start(vec![("mirrored.bin".into(), c23.clone())], slow(1024));
    let wrong_mirror = TestServer::start(
        vec![("mirrored.bin".into(), seeded_bytes(8 * MIB, 99))],
        slow(1024),
    );
    cases.push(case(
        "C23",
        "Link: rel=duplicate names a good mirror and a mirror with another file",
        "mirrored.bin",
        vec![plain(
            "mirrored.bin",
            c23,
            ServerOptions {
                throttle_bytes_per_sec: Some(1024 * 1024),
                file_headers: FileHeaders {
                    links: vec![
                        format!("<{}>; rel=duplicate", good_mirror.url("mirrored.bin")),
                        format!("<{}>; rel=duplicate", wrong_mirror.url("mirrored.bin")),
                    ],
                    ..etag("c23")
                },
                ..ServerOptions::default()
            },
        )],
    ));
    // M06: a Metalink set, served as plain files; its mirrors are the C23 servers and a closed port.
    let metalinks = metalink_set(&good_mirror, &wrong_mirror);
    let mut m06 = case(
        "M06",
        "Metalink set: set.meta4 (good, dead and wrong-file mirrors), dead.meta4, badhash.meta4, malformed.meta4, doctype.meta4, traversal.meta4",
        "set.meta4",
        vec![Setup {
            files: metalinks,
            options: ServerOptions::default(),
        }],
    );
    m06.server = Some(TestServer::start(m06.setup().files, m06.setup().options));
    m06.addr = m06.server.as_ref().unwrap().addr();
    for c in cases.iter_mut() {
        if c.server.is_none() {
            let s = c.setup();
            let server = TestServer::start(s.files, s.options);
            c.addr = server.addr();
            c.server = Some(server);
        }
    }
    cases.push(m06);

    // F12: FTP, the first RETR's data connection closed at 40%.
    let f12 = seeded_bytes(50_000_000, 12);
    let ftp = FtpServer::start(
        vec![("/cut.bin".into(), f12.clone())],
        FtpOptions {
            cut_first: Some(20_000_000),
            throttle_bytes_per_sec: Some(5 * MIB as u64),
            ..FtpOptions::default()
        },
    );
    let f12_link = format!("ftp://{}/cut.bin", ftp.addr());

    // The reference copies and cases.json.
    let mut listing = Vec::new();
    for c in &cases {
        let setup = c.setup();
        let data = &setup
            .files
            .iter()
            .find(|(n, _)| *n == c.file)
            .expect("the case's file")
            .1;
        let reference = refs.join(format!("{}-{}", c.id, c.file.replace('/', "_")));
        std::fs::write(&reference, data).expect("write a reference copy");
        listing.push(entry(
            c.id,
            &c.link(),
            &c.file,
            data.len(),
            &reference,
            c.note,
        ));
    }
    let reference = refs.join("F12-cut.bin");
    std::fs::write(&reference, &f12).expect("write a reference copy");
    listing.push(entry(
        "F12",
        &f12_link,
        "cut.bin",
        f12.len(),
        &reference,
        "FTP: the first RETR's data connection closes at 40% (426)",
    ));
    let json = format!("[\n{}\n]\n", listing.join(",\n"));
    std::fs::write(out.join("cases.json"), json).expect("write cases.json");

    for c in &cases {
        println!("{:4} {:56} {}", c.id, c.link(), c.note);
    }
    println!("F12  {f12_link:56} FTP cut at 40%");
    println!(
        "Ready: {} cases. Commands: stop|start|change <id>, list, quit.",
        cases.len() + 1
    );

    let mut by_id: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, c) in cases.iter().enumerate() {
        by_id.insert(c.id, i);
    }
    for line in commands(control) {
        let mut words = line.split_whitespace();
        let (command, id) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
        let case = by_id.get(id).map(|&i| &mut cases[i]);
        match (command, case) {
            ("quit", _) => break,
            ("list", _) => {
                for c in &cases {
                    let state = if c.server.is_some() {
                        "serving"
                    } else {
                        "stopped"
                    };
                    println!("{:4} {state} version {} {}", c.id, c.version + 1, c.link());
                }
            }
            ("stop", Some(c)) => {
                c.server = None;
                println!("{} stopped", c.id);
            }
            ("start" | "change", Some(c)) => {
                if command == "change" {
                    c.version = (c.version + 1) % c.versions.len();
                }
                c.server = None;
                let s = c.setup();
                match TestServer::start_on(c.addr, s.files, s.options) {
                    Ok(server) => {
                        c.server = Some(server);
                        println!("{} serving version {} on {}", c.id, c.version + 1, c.addr);
                    }
                    Err(e) => println!("{} couldn't start on {}: {e}", c.id, c.addr),
                }
            }
            _ => println!("Commands: stop|start|change <id>, list, quit."),
        }
    }
    drop(ftp);
}

fn case(id: &'static str, note: &'static str, file: &str, versions: Vec<Setup>) -> HttpCase {
    HttpCase {
        id,
        note,
        file: file.to_owned(),
        versions,
        version: 0,
        addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        server: None,
    }
}

/// The HTTP cases that need no other server. Sizes are small enough to keep in memory, and the
/// rates slow enough to pause or watch on 127.0.0.1.
fn http_cases() -> Vec<HttpCase> {
    let bin = |seed: u64| seeded_bytes(8 * MIB, seed);
    let name = "file.bin";
    vec![
        case(
            "C01",
            "Range ignored: 200 to every range",
            name,
            vec![plain(
                name,
                bin(1),
                ServerOptions {
                    range_mode: RangeMode::Ignore,
                    ..slow(1024)
                },
            )],
        ),
        case(
            "C02",
            "Content-Length larger than the body: the first answer stops at 40%",
            name,
            vec![plain(
                name,
                bin(2),
                ServerOptions {
                    cut_first: Some(8 * MIB as u64 * 2 / 5),
                    ..slow(2048)
                },
            )],
        ),
        case(
            "C03",
            "ETag changes while paused: `change C03` serves another file with another ETag",
            name,
            vec![
                plain(
                    name,
                    bin(3),
                    ServerOptions {
                        file_headers: etag("v1"),
                        ..slow(512)
                    },
                ),
                plain(
                    name,
                    bin(33),
                    ServerOptions {
                        file_headers: etag("v2"),
                        ..slow(512)
                    },
                ),
            ],
        ),
        case(
            "C04",
            "The file changes during the download, twice: `change C04` twice",
            name,
            vec![
                plain(
                    name,
                    bin(4),
                    ServerOptions {
                        file_headers: etag("v1"),
                        ..slow(512)
                    },
                ),
                plain(
                    name,
                    bin(44),
                    ServerOptions {
                        file_headers: etag("v2"),
                        ..slow(512)
                    },
                ),
                plain(
                    name,
                    bin(444),
                    ServerOptions {
                        file_headers: etag("v3"),
                        ..slow(512)
                    },
                ),
            ],
        ),
        case(
            "C05",
            "416 past the end: `change C05` serves the file cut to its first half, same ETag",
            name,
            vec![
                plain(
                    name,
                    bin(5),
                    ServerOptions {
                        file_headers: etag("c05"),
                        ..slow(512)
                    },
                ),
                plain(
                    name,
                    bin(5)[..4 * MIB].to_vec(),
                    ServerOptions {
                        file_headers: etag("c05"),
                        ..slow(512)
                    },
                ),
            ],
        ),
        case(
            "C06",
            "429 with Retry-After: 20 on the first 3 requests",
            name,
            vec![plain(
                name,
                bin(6),
                ServerOptions {
                    first_statuses: Some(FirstStatuses {
                        status: 429,
                        count: 3,
                        retry_after: Some("20".into()),
                    }),
                    ..slow(2048)
                },
            )],
        ),
        case(
            "C07",
            "500 on the first 3 requests",
            name,
            vec![plain(
                name,
                bin(7),
                ServerOptions {
                    first_statuses: Some(FirstStatuses {
                        status: 500,
                        count: 3,
                        retry_after: None,
                    }),
                    ..slow(2048)
                },
            )],
        ),
        case(
            "C08",
            "503 with Retry-After: 20 on the first 6 requests (about 2 minutes)",
            name,
            vec![plain(
                name,
                bin(8),
                ServerOptions {
                    first_statuses: Some(FirstStatuses {
                        status: 503,
                        count: 6,
                        retry_after: Some("20".into()),
                    }),
                    ..slow(2048)
                },
            )],
        ),
        case(
            "C09",
            "The first range after byte 0 sends 1 MiB, then nothing for 40 s",
            name,
            vec![plain(
                name,
                bin(9),
                ServerOptions {
                    freeze_later_range: Some(Freeze {
                        after: MIB as u64,
                        hold: Duration::from_secs(40),
                    }),
                    ..slow(1024)
                },
            )],
        ),
        case(
            "C10",
            "Two ranges after byte 0 close after 1 MiB",
            name,
            vec![plain(
                name,
                bin(10),
                ServerOptions {
                    cut_ranges: Some(CutRanges {
                        count: 2,
                        after: MIB as u64,
                        every: 1,
                    }),
                    ..slow(1024)
                },
            )],
        ),
        case(
            "C11",
            "The first 2 connections close without an answer",
            name,
            vec![plain(
                name,
                bin(11),
                ServerOptions {
                    drop_first: 2,
                    ..slow(2048)
                },
            )],
        ),
        case(
            "C12",
            "A malformed Content-Range on the first 2 ranges after byte 0",
            name,
            vec![plain(
                name,
                bin(12),
                ServerOptions {
                    range_mode: RangeMode::MalformedLaterRanges(2),
                    ..slow(1024)
                },
            )],
        ),
        case(
            "C13",
            "Redirect loop: loop-a -> loop-b -> loop-a",
            "loop-a",
            vec![Setup {
                files: vec![("loop-a".into(), Vec::new())],
                options: ServerOptions {
                    redirects: vec![
                        ("/loop-a".into(), "/loop-b".into()),
                        ("/loop-b".into(), "/loop-a".into()),
                    ],
                    ..ServerOptions::default()
                },
            }],
        ),
        case(
            "C15",
            "Basic login: user name field, password field-pass-576",
            name,
            vec![plain(
                name,
                bin(15),
                ServerOptions {
                    login: Some(("field".into(), "field-pass-576".into())),
                    ..slow(2048)
                },
            )],
        ),
        case(
            "C16",
            "400 to any request with an X-Field-Test header",
            name,
            vec![plain(
                name,
                bin(16),
                ServerOptions {
                    refuse_header: Some(("X-Field-Test".into(), 400)),
                    ..slow(2048)
                },
            )],
        ),
        case(
            "C17",
            "A plain file: give a wrong checksum when adding",
            name,
            vec![plain(name, bin(17), slow(4096))],
        ),
        case(
            "C18",
            "Content-Disposition: attachment; filename=\"../../evil.exe\"",
            "download",
            vec![plain(
                "download",
                bin(18),
                ServerOptions {
                    file_headers: FileHeaders {
                        content_disposition: Some("attachment; filename=\"../../evil.exe\"".into()),
                        ..FileHeaders::default()
                    },
                    ..ServerOptions::default()
                },
            )],
        ),
        case(
            "C18b",
            "Content-Disposition: attachment; filename=\"CON.txt\"",
            "download",
            vec![plain(
                "download",
                bin(181),
                ServerOptions {
                    file_headers: FileHeaders {
                        content_disposition: Some("attachment; filename=\"CON.txt\"".into()),
                        ..FileHeaders::default()
                    },
                    ..ServerOptions::default()
                },
            )],
        ),
        case(
            "C19",
            "A plain file at 512 KiB/s: `stop C19`, then `start C19`",
            name,
            vec![plain(
                name,
                bin(19),
                ServerOptions {
                    file_headers: etag("c19"),
                    ..slow(512)
                },
            )],
        ),
        case(
            "C20",
            "429 to a second connection at once",
            name,
            vec![plain(
                name,
                bin(20),
                ServerOptions {
                    limit_answering: Some(AnsweringLimit {
                        max: 1,
                        status: 429,
                        retry_after: None,
                    }),
                    ..slow(2048)
                },
            )],
        ),
        case(
            "C21",
            "512 KiB/s per connection: more connections help",
            name,
            vec![plain(name, bin(21), slow(512))],
        ),
        case(
            "C22",
            "Chunked, without a length; ranges ignored",
            name,
            vec![plain(
                name,
                bin(22),
                ServerOptions {
                    chunked_whole: true,
                    ..slow(2048)
                },
            )],
        ),
        case(
            "C24",
            "One byte (at 5 MiB) sent flipped, once",
            name,
            vec![plain(
                name,
                bin(24),
                ServerOptions {
                    corrupt_once: Some(5 * MIB as u64),
                    ..slow(4096)
                },
            )],
        ),
        case(
            "C25",
            "Any file, for the browser's link to 127.0.0.1",
            name,
            vec![plain(name, bin(25), ServerOptions::default())],
        ),
    ]
}

/// The M06 Metalink files: `set.meta4` lists the good mirror, a closed port and the wrong-file
/// mirror; the others are each wrong in one way.
fn metalink_set(good: &TestServer, wrong: &TestServer) -> Vec<(String, Vec<u8>)> {
    let dead = "http://127.0.0.1:9/mirrored.bin";
    let file = |name: &str, urls: &[String], hash: Option<&str>| {
        let hash = hash
            .map(|h| format!("    <hash type=\"sha-256\">{h}</hash>\n"))
            .unwrap_or_default();
        let urls: String = urls
            .iter()
            .enumerate()
            .map(|(i, u)| format!("    <url priority=\"{}\">{u}</url>\n", i + 1))
            .collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<metalink xmlns=\"urn:ietf:params:xml:ns:metalink\">\n  <file name=\"{name}\">\n    <size>{}</size>\n{hash}{urls}  </file>\n</metalink>\n",
            8 * MIB
        )
    };
    let good_url = good.url("mirrored.bin");
    let wrong_url = wrong.url("mirrored.bin");
    vec![
        ("set.meta4".into(), file("m06-set.bin", &[dead.to_owned(), wrong_url.clone(), good_url.clone()], None).into_bytes()),
        ("dead.meta4".into(), file("m06-dead.bin", &[dead.to_owned(), "http://127.0.0.1:7/mirrored.bin".to_owned()], None).into_bytes()),
        ("badhash.meta4".into(), file("m06-badhash.bin", std::slice::from_ref(&good_url), Some(&"0".repeat(64))).into_bytes()),
        ("malformed.meta4".into(), b"<?xml version=\"1.0\"?>\n<metalink xmlns=\"urn:ietf:params:xml:ns:metalink\"><file name=\"x\"><url>".to_vec()),
        ("doctype.meta4".into(), format!("<?xml version=\"1.0\"?>\n<!DOCTYPE metalink [<!ENTITY x \"y\">]>\n{}", file("m06-doctype.bin", std::slice::from_ref(&good_url), None).split_once('\n').unwrap().1).into_bytes()),
        ("traversal.meta4".into(), file("../m06-evil.bin", &[good_url], None).into_bytes()),
    ]
}

/// One `cases.json` entry. The values are the runner's own, so only quotes and backslashes need
/// escaping.
fn entry(id: &str, link: &str, file: &str, size: usize, reference: &Path, note: &str) -> String {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "  {{\"id\": \"{id}\", \"link\": \"{}\", \"file\": \"{}\", \"size\": {size}, \"reference\": \"{}\", \"note\": \"{}\"}}",
        esc(link),
        esc(file),
        esc(&reference.display().to_string()),
        esc(note)
    )
}

/// `--out <folder>`, and `--control <file>` when given.
fn parse_args() -> Result<(PathBuf, Option<PathBuf>), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .map(PathBuf::from)
    };
    let out = value("--out").ok_or("missing --out <folder>")?;
    Ok((out, value("--control")))
}

/// The command lines, from standard input and, with `--control`, from lines appended to that file
/// (read every half second), so a runner started in the background can be driven too. Ends at the
/// end of standard input when there is no control file.
fn commands(control: Option<PathBuf>) -> std::sync::mpsc::Receiver<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let stdin_tx = tx.clone();
    let has_control = control.is_some();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if stdin_tx.send(line).is_err() {
                return;
            }
        }
        if !has_control {
            let _ = stdin_tx.send("quit".to_owned());
        }
    });
    if let Some(path) = control {
        // Start after what the file already holds.
        let mut seen = std::fs::read_to_string(&path).map(|s| s.len()).unwrap_or(0);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(500));
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if text.len() < seen {
                seen = 0;
            }
            let (new, complete) = match text[seen..].rfind('\n') {
                Some(end) => (&text[seen..seen + end + 1], seen + end + 1),
                None => continue,
            };
            for line in new.lines() {
                if tx.send(line.to_owned()).is_err() {
                    return;
                }
            }
            seen = complete;
        });
    }
    rx
}
