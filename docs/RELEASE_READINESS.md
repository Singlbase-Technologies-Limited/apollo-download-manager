# Release readiness

Passing tests isn't the same as being ready to release. This checklist covers everything else a release depends on: security, licences, signing, the release pipeline, field testing, privacy, documentation, rollback and known limits (#78). It is the gate before 1.0.0, and it's brought up to date before each release, starting with 0.2.0. Which version closes each gap, and what else 1.0.0 needs, is in [the road to 1.0.0](ROADMAP_TO_1.0.md) (#461).

**How to read it:**

- **Status:** each item is PASS, FAIL, NOT RUN or BLOCKED, from evidence that can be checked: a closed issue, a document, or a command with its result. An item without that evidence is never PASS.
- **Owner:** the **PO** decides and holds accounts. The **agent** keeps the evidence current.
- **Gaps:** every item that isn't PASS is also in [Gaps for the PO](#gaps-for-the-po). The PO accepts each gap or asks for it to be fixed; nothing is accepted on the PO's behalf.
- **Scope:** Windows and Linux. macOS isn't planned, and V1 parity acceptance (#85) was closed as not planned (PO decision, 2026-11-05).

**Last reviewed:** 2026-12-08, for v0.3.0: on `main` at `31a32b5`, on the branch for #553.

## Security

| Item | Owner | Status | Evidence |
|---|---|---|---|
| Dependency advisories (#75) | Agent | PASS | `pnpm check:advisories` with #446 in: Rust PASS, npm PASS. RUSTSEC-2026-0459 (SQLite, Medium), found by this review, was fixed in #446; the rest are fixed or accepted in the register ([SECURITY.md](SECURITY_SUPPLY_CHAIN.md#the-register)) |
| TLS verification on every backend (#69) | Agent | PASS | #69 closed; [SECURITY_NETWORK.md](SECURITY_NETWORK.md#tls-verification-69) |
| Links, redirects and local addresses (#67) | Agent | PASS | #67 closed; [SECURITY.md](SECURITY.md#links-redirects-and-local-addresses-67) |
| Secrets kept out of storage (#70), and the leak scan (#71) | Agent | PASS | #70 and #71 closed; [SECURITY.md](SECURITY.md#secrets-70) |
| Files and folders (#72) | Agent | PASS | #72 closed; [SECURITY.md](SECURITY.md#files-and-folders-72) |
| The browser bridge (#65) | Agent | PASS | #65 closed; [SECURITY.md](SECURITY.md#the-browser-bridge-65) |
| Fuzzing of the protocol parsers (#73) | PO | NOT RUN | #73 open, in v0.4.0 |
| Recovery from a full disk, interrupted writes and crashes (#74) | Agent | PASS | #74 closed |
| Load, stress and long runs (#77, #337) | PO | PASS for 200 files and 20 large downloads; the overnight run NOT RUN | #337's runs on the installed 0.3.0 build, 2026-12-08: 200 files, and 20 disk images (35.13 GiB in 3,870 s, all verified), both PASS; they found #541, fixed. The overnight run is done on the v0.3.0 release candidate (PO decision, 2026-12-08) |

## Licences

| Item | Owner | Status | Evidence |
|---|---|---|---|
| Apollo Download Manager's own licence | PO | PASS | GPL-3.0-only ([ADR-0017](decisions/0017-gpl-3-licence.md), #86) |
| Third-party notices and licence closure (#76) | Agent | PASS | `pnpm check:notices` on `7dce4d1`: "THIRD_PARTY_NOTICES.md is up to date: 6 native libraries, 578 crates, 62 npm packages" |
| Legal review of the licensing | PO | NOT RUN | [LICENSING.md](LICENSING.md): "No legal review was done for this decision" |
| Legal review of the Contributor Licence Agreement | PO | NOT RUN | [OPEN_SOURCE.md](OPEN_SOURCE.md): [`CLA.md`](../CLA.md) is a draft until reviewed by a lawyer |
| Trademark and intellectual-property due diligence (#441) | PO | NOT RUN | #441 closed: the due-diligence report, its risks and the questions for counsel are in PR 519; the searches and counsel's answers are the PO's |

## Packaging and signing

| Item | Owner | Status | Evidence |
|---|---|---|---|
| Windows installer, with install, upgrade and uninstall beside V1 (#81) | Agent | PASS | #81 closed; [PACKAGING.md](PACKAGING.md) |
| Linux deb and rpm, installed in clean containers (#82) | Agent | PASS | #82 closed; the container install tests in [PACKAGING.md](PACKAGING.md) |
| Windows code signing | PO | NOT RUN | The installer isn't signed, so SmartScreen warns on first run ([PACKAGING.md](PACKAGING.md#signing)). The decision is made (#428, closed: SignPath Foundation); the workflow is #429, in v0.4.0, waiting for SignPath |
| Linux package and checksum signing | PO | NOT RUN | Releases carry `SHA256SUMS` and GitHub artifact attestations ([RELEASE_PROCESS.md](RELEASE_PROCESS.md#making-the-release)); the checksums aren't signed. GPG is chosen (#428, closed); the workflow is #429, in v0.4.0 |
| macOS | PO | Not in scope | Not planned (PO decision, 2026-11-05) |

## Release pipeline

| Item | Owner | Status | Evidence |
|---|---|---|---|
| Release-candidate builds (#17) | Agent | PASS | *Release candidate* runs for `v0.1.0-rc.1` (2026-10-31) and `v0.1.1-rc.1` (2026-11-04): success |
| The release workflow, gated on the PO (#18) | PO | PASS | *Release* runs for `v0.1.0` and `v0.1.1`: success. The `release` environment has a required reviewer |
| Versions, changelog, provenance and checksums (#84) | Agent | PASS | #84 closed; [RELEASE_PROCESS.md](RELEASE_PROCESS.md) |
| `main` and release tags protected | PO | PASS | The repository rulesets "Main" and "Release Tags" are active |
| Side by side with V1: identity, data and registrations (#11, #27) | Agent | PASS | #11 and #27 closed; [COEXISTENCE.md](COEXISTENCE.md) |

## Field testing and candidate feedback

| Item | Owner | Status | Evidence |
|---|---|---|---|
| The installed app with real downloads (#262) | PO and agent | PASS | #262 closed (2026-11-04); its session reports are comments on #262 ([TEST_FIXTURES.md](TEST_FIXTURES.md#the-field-test-262)) |
| Feedback on the candidates | PO | PASS | 0.1.0 and 0.1.1 were released from their candidates on the PO's acceptance, as pre-releases |
| Ramp and speed field testing (#330) | 1.0.0 | Done: #330 closed (PR 514) |

## Privacy and accessibility

| Item | Owner | Status | Evidence |
|---|---|---|---|
| No telemetry or analytics | Agent | PASS | [PRIVACY.md](PRIVACY.md): "Apollo Download Manager has none" |
| Accessibility and keyboard use (#66) | Agent | PASS | #66 closed; [ACCESSIBILITY.md](ACCESSIBILITY.md) |

## Documentation

| Item | Owner | Status | Evidence |
|---|---|---|---|
| User guides (#79) | Agent | PASS | #79 closed; [docs/user/](user/README.md), also in the app |
| Engine internals and data (#80) | Agent | PASS | #80 closed; [ENGINE_INTERNALS.md](ENGINE_INTERNALS.md), [DATA_AND_MIGRATIONS.md](DATA_AND_MIGRATIONS.md) |
| Audit of the guide and the developer site (#425) | Agent | PASS | #425 closed: task pages for the user guide and a developer site that links its code (PR 512) |

## Browser extension

| Item | Owner | Status | Evidence |
|---|---|---|---|
| Chrome Web Store | PO | PASS for 0.2.0 | The item is ready to publish; the PO publishes it with v0.2.0. The app allows its ID and links to it (#240, PR 445) |
| Microsoft Edge Add-ons | PO | BLOCKED | The store account isn't approved yet (#240, in v0.4.0) |
| Firefox Add-ons | PO | PASS for 0.3.0 | Approved on 2026-11-12 and public ([listing](https://addons.mozilla.org/firefox/addon/apollo-download-manager/)). The app links to it from 0.3.0 (#240) |

## Rollback

- **Before a release is public:** the release workflow makes a **draft**, and only the PO publishes it ([RELEASE_PROCESS.md](RELEASE_PROCESS.md#making-the-release)). A wrong draft is never published; the fix goes into a new candidate.
- **After a release:** the fix ships in a later version ([Choosing the next version](RELEASE_PROCESS.md#choosing-the-next-version)). For users, going back to the earlier version, with their data, follows [Going back to an earlier version](RELEASE_CANDIDATES.md#going-back-to-an-earlier-version). A database that a newer version upgraded is refused by an older one unchanged, and the backup made before the upgrade restores it ([DATA_AND_MIGRATIONS.md](DATA_AND_MIGRATIONS.md)).
- **The browser extension:** each store keeps its own versions. A bad extension version is replaced by a new upload. The app accepts the store's extension ID, which doesn't change between versions.

## Known limitations

What users meet in this version, with where it is documented:

- **The Windows installer isn't signed:** SmartScreen warns on first run ([PACKAGING.md](PACKAGING.md#signing)).
- **The extension is in the Chrome Web Store and on Firefox Add-ons;** the app links to both. Edge users load it by hand until the Edge Add-ons store approves it (#240, in v0.4.0; [Browser integration](user/browser.md#installing-the-extension)).
- **Nothing is imported from V1** ([V1 and Apollo Download Manager](user/v1-and-v2.md)).
- **Protocols:** FTP and SFTP use one connection each, and SFTP and torrents can't use an HTTPS proxy ([Protocols](user/protocols.md#not-supported)).
- **Torrents through a proxy** have limits ([Torrents](user/torrents.md#different-from-v1)).
- **Snap and Flatpak browsers** may not be able to start the browser connection. Settings, Browser warns beside such a browser; the user guide doesn't mention it yet.
- **On Linux,** browser registrations must be removed before the package ([Installing](user/installing.md#removing-apollo-download-manager)).
- **No macOS build.**

## Gaps for the PO

Each item here needs the PO's decision before the release it blocks: accept it for that release, or have it fixed. Nothing here is accepted yet.

| Gap | Blocks | PO decision |
|---|---|---|
| No fuzzing (#73) | 1.0.0 | Open |
| No overnight run yet (#337): 200 files and 20 large downloads passed | 0.3.0's final release; done on its release candidate | Open |
| No legal review of the licensing or the CLA | 1.0.0; the CLA also blocks the first outside contribution ([OPEN_SOURCE.md](OPEN_SOURCE.md)) | Open |
| Trademark searches and counsel's answers (#441: the report is done, PR 519) | 1.0.0 | Open |
| Unsigned Windows installer and unsigned Linux checksums (#429; the choice, #428, is made) | 1.0.0 | Open |
| Ramp and speed field testing (#330) | 1.0.0 | Open |
| Guide and developer-site audit (#425) | 1.0.0 | Done: #425 closed (PR 512) |
| Edge store listing (#240, in v0.4.0); Firefox's is public since 2026-11-12, and 0.3.0 links to it | Not 0.2.0 or 0.3.0 (PO decisions, 2026-11-10 and 2026-12-08); 1.0.0 | Open |
