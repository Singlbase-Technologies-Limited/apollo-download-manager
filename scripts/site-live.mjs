#!/usr/bin/env node
// The Pages workflow's check that the website it deployed is the one people see (#584): a release's deploy once
// reported success while the site kept the version before.
//
// `node scripts/site-live.mjs built <site-out>`: prints `version=<v>`, the version the built download page names, for
//   $GITHUB_OUTPUT; nothing when it names none.
// `node scripts/site-live.mjs check <page_url> <version>`: reads <page_url>download/ until it names <version>, at most
//   10 times 30 s apart, and fails if it never does.
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { livePageVersion } from './site-lib.mjs';

const [mode, where, expected] = process.argv.slice(2);
if (mode === 'built' && where) {
  const version = livePageVersion(readFileSync(join(where, 'download', 'index.html'), 'utf8'));
  if (version) console.log(`version=${version}`);
} else if (mode === 'check' && where && expected) {
  process.exitCode = await check(where, expected);
} else {
  console.error('usage: site-live.mjs built <site-out> | check <page_url> <version>');
  process.exitCode = 2;
}

/**
 * 0 once the download page under `where` names `expected`; 1 if it doesn't after 10 attempts. Sets an exit code rather
 * than exiting, so an open connection is closed first (Node on Windows aborts otherwise).
 * @param {string} where
 * @param {string} expected
 */
async function check(where, expected) {
  const page = new URL('download/', where.endsWith('/') ? where : `${where}/`);
  let seen = null;
  for (let attempt = 1; attempt <= 10; attempt += 1) {
    // A query of its own each time, so no cache in between answers with an older page.
    page.search = `?check=${String(Date.now())}`;
    try {
      const answer = await fetch(page, { headers: { 'cache-control': 'no-cache' } });
      seen = answer.ok ? livePageVersion(await answer.text()) : `HTTP ${String(answer.status)}`;
    } catch (e) {
      seen = e instanceof Error ? e.message : String(e);
    }
    if (seen === expected) {
      console.log(`site-live: ${page.origin}${page.pathname} names ${expected}`);
      return 0;
    }
    console.log(`site-live: attempt ${String(attempt)}: the page names ${String(seen)}, not ${expected}`);
    if (attempt < 10) await new Promise((r) => setTimeout(r, 30_000));
  }
  console.error(`site-live: after 10 attempts the live download page still names ${String(seen)}, not ${expected}`);
  return 1;
}
