#!/usr/bin/env node
// `pnpm site [-- --releases <file>] [--release <file>] [--guide-from-release]`: builds the product website (#353) into site-out/, which is
// git-ignored. `--releases` is a JSON file of GitHub's releases API answer (the Pages workflow fetches it); without it
// the download page points to the releases page. With it, the user guide comes from the newest release's tag (#549),
// or from docs/user/ as it is now if that tag can't be read here; `--guide-from-release` (the workflow) makes that an
// error instead. `--release` is the one release whose publishing started the build (#573), as the API answers for its tag:
// it is added to the list, which may not show it yet, and must be published. See docs/WEBSITE.md.
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { buildSite, guideAt, pickGuideTag, siteFiles, withRelease } from './site-lib.mjs';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const out = join(root, 'site-out');
const at = process.argv.indexOf('--releases');
const listed = at > 0 ? JSON.parse(readFileSync(process.argv[at + 1], 'utf8')) : null;
const one = process.argv.indexOf('--release');
const releases = one > 0 ? withRelease(listed, JSON.parse(readFileSync(process.argv[one + 1], 'utf8'))) : listed;

const tag = pickGuideTag(releases);
const git = (args) => execFileSync('git', args, { cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'], maxBuffer: 16 * 1024 * 1024 });
const files = tag ? guideAt(tag, git) : null;
if (tag && !files && process.argv.includes('--guide-from-release')) {
  console.error(`site: the user guide of ${tag} can't be read: is the tag fetched?`);
  process.exit(1);
}
const notices = [];
const site = buildSite({ releases, guide: files ? { tag, files } : undefined, notices });
for (const n of notices) console.log(`site: ${n}`);
console.log(files ? `site: the user guide is ${tag}'s` : `site: the user guide is docs/user/ as it is now${tag ? ` (${tag} can't be read here)` : releases ? ' (no release from 0.3.0 on)' : ' (no release given)'}`);
rmSync(out, { recursive: true, force: true });
for (const [path, body] of Object.entries(site)) {
  mkdirSync(dirname(join(out, path)), { recursive: true });
  writeFileSync(join(out, path), body);
}
const assets = siteFiles();
for (const { from, to } of assets) {
  mkdirSync(dirname(join(out, to)), { recursive: true });
  copyFileSync(from, join(out, to));
}
// GitHub Pages serves the files as they are, without Jekyll.
writeFileSync(join(out, '.nojekyll'), '');
console.log(`built ${String(Object.keys(site).length + assets.length + 1)} files into site-out/${releases ? '' : ' (no releases given: the download page links to GitHub)'}`);
