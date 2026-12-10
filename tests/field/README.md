# Field test

The installed app, used the way a person uses it, with real downloads from real servers and real settings (#262). It finds what the automated tests can't: servers that cut connections, long downloads, pause and resume, crashes. Every problem it finds becomes an issue in epic #1, Phase I. It runs by hand on Windows, before each release candidate, and never in CI. The test levels are in [docs/TESTING.md](../../docs/TEST_FIXTURES.md#the-field-test-262).

## Before a session

1. **Build and install the app from `main`:** `pnpm native:build`, then `pnpm package:windows` ([docs/PACKAGING.md](../../docs/PACKAGING.md#the-windows-installer)). Install it per-user with `/S`, or by hand. It replaces the V2 already installed; its settings and downloads are kept.
2. **Quit the app** from the tray if it's running. It runs one instance, so a running app without the debugging port can't be driven.
3. **Not as administrator:** WebView2 ignores the debugging port in an elevated app by design (WebView2Feedback #5640, #5645), so `pnpm field start` refuses at once when the terminal, or the editor it runs in, runs as administrator (#397). Start it normally.
4. **From a terminal that leaves the app running:** PowerShell or a normal terminal. A tool that ends every program a command started once the command finishes, such as an AI agent's Git Bash tool, ends the app too.
5. **Agree the data budget with the PO:** at most 20 GB a session unless the PO says otherwise. Delete the big files after each scenario, with the app's own *Delete files of selected…*.

## Running a session

```sh
pnpm field start                       # the installed app, with WebView2's debugging port on 127.0.0.1
pnpm field onboard [folder]            # the first-run setup, after a clean install
pnpm field add <link> [<link>…] [--connections N] [--checksum sha-256=HEX] [--folder DIR]
               [--user NAME --password] [--ftps] [--answer "Add anyway"]
pnpm field watch --every 5 --for 600   # one line per download every 5 s, and samples.jsonl
pnpm field pause|resume|cancel|retry|remove <name>
pnpm field delete <name> | --all       # the app's Delete files, confirmed
pnpm field click <role> "<name>"       # any other control, by its accessible role and name
pnpm field status | log --last 50 | export | shot <file>
pnpm field quit                        # as the tray's Quit
pnpm field kill [app|engine|torrent]   # end a process at once, as a crash does
```

- **Actions are real clicks** in the real window ([`session.mjs`](session.mjs), Playwright over the Chrome DevTools Protocol).
- **`add` reports what the dialog asks** (#279). It says "Added" only once the dialog has closed, and "Skipped" when the dialog closed after **Skip** (#311). A question it can't answer, such as "This was added before", is printed with its buttons, without the dialog's title and hint, and `add` exits with code 2; `--answer "<button>"` clicks that button when the question comes, or `pnpm field click button "<button>"` answers it after. When only Done is left, it prints what the app says and clicks Done.
- **Logins:** `--user NAME --password` fills the Advanced options' login. The password is typed at a hidden prompt, never given as an argument or an environment variable, and the tool doesn't write it anywhere. `--ftps` ticks *Require encryption (FTPS)*, shown for plain `ftp://` links.
- **`delete --all`** selects every download shown with Ctrl+A in the list, and waits until the bar says they're all selected, before *Delete files of selected…*. The view must be a list, not Settings.
- **`shot <file>`** writes a relative path into the session folder (#311).
- **Readings use the app's read-only commands** (`get_snapshot`, `get_diagnostics`), plus the part file's length on disk and the app's processes and TCP connections (PowerShell's `Get-Process` and `Get-NetTCPConnection`).
- **`watch` flags what looks wrong** ([`field-lib.mjs`](field-lib.mjs)) and takes a screenshot each time:
  - progress that goes backwards without a cancel or retry;
  - a size that changes;
  - a completed download that changes again;
  - 30 s without a byte while it still shows downloading.
- **Everything a session writes** goes to `%TEMP%\velocity-field\<date>\`, or `--out`: samples, findings, screenshots, the diagnostics export and the session's notes. Nothing goes into the repository.

## Controlled servers

Some cases need a server that misbehaves on demand. `field-runner` (#576) serves them from `velocity-test-http` on `127.0.0.1` until it's stopped:

```sh
cargo run -p velocity-test-http --bin field-runner -- --out <folder> [--control <file>]
```

- **What it writes:** `<folder>/cases.json` lists each case's `id`, `link`, `file`, `size`, `note` and `reference`. The reference is a copy in `<folder>/ref/` of the bytes the download should end as, so the result can be checked with `Get-FileHash` or `sha256sum`. The runner also prints the same list.
- **Commands, one per line,** on standard input or appended to the `--control` file (for a runner started in the background):
  - `stop <id>`: stop the case's server.
  - `start <id>`: start it again on the same port.
  - `change <id>`: serve the case's next version of the file, on the same port.
  - `list`: show each case's state.
  - `quit`: stop the runner.
- **The cases:**
  - Ranges: ignored (C01); a first answer shorter than its length (C02); a malformed `Content-Range` (C12); 416 past the end (C05, after `change`).
  - A file that changes while paused or during the download (C03, C04, with `change`).
  - Error answers: 429 with `Retry-After` (C06), 500 (C07), 503 (C08).
  - Broken connections: a stalled range (C09), cut ranges (C10), connections closed unanswered (C11), and a server stopped and started (C19).
  - A redirect loop (C13), a Basic login (C15), and a refused header (C16).
  - A plain file for a wrong checksum (C17), and unsafe `Content-Disposition` names (C18, C18b).
  - A second connection refused (C20), a per-connection limit (C21), and a chunked answer without a length (C22).
  - Announced mirrors, one with another file (C23); one corrupt byte (C24); any file (C25).
  - A Metalink set (M06), and an FTP transfer cut at 40% (F12).
- **Each case lists only its own file.** Most share the name `file.bin`, so give each its own folder.
- **Test code:** it trusts its caller and isn't hardened. It listens on `127.0.0.1` only.

## Keeping it safe

- **The debugging port** listens on `127.0.0.1` only, and only while an app started by `pnpm field start` runs. While it's open, any program on this PC can control the app, so sessions run only with the PO's knowledge. Quit the app when the session ends. The installed app and its configuration are never changed.
- **Links stay private.** The PO's own links, such as tokenised file hosts, are pasted in the session they're for. Nothing the tool writes holds a link, only its scheme and host (`hideLinks`); a magnet link keeps only `magnet:?…`. Screenshots can show the details panel's link, so they stay in the session folder: crop or skip them before attaching one to an issue.
- **The PO's data:** the tool never edits the app's database. To read a checkpoint, copy `velocity.sqlite3` with its `-wal` file and open the copy read-only. Only files the session downloaded are deleted, through the app.

## After a session

- **One issue per bug,** in epic #1, Phase I, with its milestone, its steps and its evidence. New evidence for a bug that's already open goes on that issue as a comment.
- **A report on #262:** the build, the scenarios run (PASS, FAIL or NOT RUN, from [CHECKLIST.md](CHECKLIST.md)), what was found, and the issues filed or updated.
