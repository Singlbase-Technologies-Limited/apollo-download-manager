# Security policy

## Reporting a vulnerability

**Please don't report security problems in a public issue.** Report them privately, through GitHub: on the repository's **Security** tab, choose **Report a vulnerability** ([GitHub's guide](https://docs.github.com/en/code-security/security-advisories/guidance-on-reporting-and-writing-information-about-vulnerabilities/privately-reporting-a-security-vulnerability)). Only the maintainers see the report.

Please include what you found, how to reproduce it, the version (Settings, About and diagnostics), and the operating system. A diagnostics export helps; it has passwords, cookies, tokens and keys removed already ([docs/DIAGNOSTICS.md](docs/DIAGNOSTICS.md)).

**What happens next:**

- **Within 7 days,** the maintainers answer the report: they confirm they have it and say what happens next.
- **Within 30 days,** they release a fix for a serious problem: one rated High or Critical, a [CVSS](https://www.first.org/cvss/) base score of 7.0 or higher. When a fix takes longer, they say why in public, in the advisory, without the details an attacker would need.
- They keep you informed while they fix it, and credit you in the advisory unless you'd rather not be named. A fix is released before the advisory is made public.

## Supported versions

Apollo Download Manager is before 1.0. Only the latest release gets security fixes; please update before reporting.

| Version | Security fixes |
|---|---|
| The latest 0.x release | Yes |
| Earlier releases | No |

## What is in scope

Apollo Download Manager: the app, the transfer engine, the torrent helper, the browser extension and its native host, and the installers. What it protects, and how, is in [docs/SECURITY.md](docs/SECURITY.md): TLS verification, the link and redirect rules, secrets kept out of storage, and file safety.

Vulnerabilities in a library Apollo Download Manager uses, such as libcurl, OpenSSL or libtorrent, are best reported to that project. Tell us too if Apollo Download Manager is affected; it tracks its libraries' advisories ([docs/SECURITY_SUPPLY_CHAIN.md](docs/SECURITY_SUPPLY_CHAIN.md)).

V1, the download manager Apollo Download Manager grew out of, is a separate project.
