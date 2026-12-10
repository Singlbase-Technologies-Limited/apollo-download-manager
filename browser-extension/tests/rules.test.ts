import { describe, expect, it } from 'vitest';
import { candidateName, decide, extensionOf, hostMatches, RecentUrls } from '../src/shared/rules';
import { DEFAULT_SETTINGS, sanitizeSettings } from '../src/shared/settings';

const s = (over: Partial<typeof DEFAULT_SETTINGS> = {}) => ({ ...DEFAULT_SETTINGS, ...over });

describe('interception rules', () => {
  it('intercepts configured file types over http(s)', () => {
    expect(decide({ url: 'https://cdn.test/a/file.ZIP' }, s(), 'me')).toEqual({ intercept: true });
    expect(decide({ url: 'https://cdn.test/dl?id=1', filename: '/home/u/Downloads/setup.exe' }, s(), 'me').intercept).toBe(true);
  });

  // #406: GitHub's archive links end in /zip/refs/tags/…, and the name isn't known yet when the download starts.
  it('intercepts a file whose name says nothing, by its type, when that type is in the list', () => {
    const github = { url: 'https://github.com/curl/curl/archive/refs/tags/curl-8_11_0.zip', finalUrl: 'https://codeload.github.com/curl/curl/zip/refs/tags/curl-8_11_0', filename: '' };
    expect(decide({ ...github, mime: 'application/zip' }, s(), 'me')).toEqual({ intercept: true });
    expect(decide({ url: 'https://cdn.test/get?id=2', mime: 'application/x-iso9660-image' }, s(), 'me').intercept).toBe(true);
    expect(decide({ url: 'https://cdn.test/get?id=3', mime: 'Video/MP4; codecs=avc1' }, s(), 'me').intercept).toBe(true);
    // Only types whose extension is in "File types to send".
    expect(decide({ ...github, mime: 'application/zip' }, s({ fileTypes: ['iso'] }), 'me').intercept).toBe(false);
    // Unknown or generic types decide nothing.
    expect(decide({ url: 'https://cdn.test/get?id=4', mime: 'application/octet-stream' }, s(), 'me').intercept).toBe(false);
    expect(decide({ url: 'https://cdn.test/get?id=5', mime: 'text/html' }, s(), 'me').intercept).toBe(false);
  });

  // #586: every GitHub release link redirects to a signed CDN address with no name in it, and the browser has no
  // name and only a generic type when the download starts. The link the user clicked names the file.
  it('judges a link that redirects to a CDN by the name in the link the user clicked', () => {
    const release = {
      url: 'https://www.7-zip.org/a/7z2409-x64.exe',
      finalUrl: 'https://release-assets.githubusercontent.com/github-production-release-asset/466446150/1d9b2c3e?sp=r&sv=2018-11-09&sig=x',
      filename: '',
      mime: 'application/octet-stream',
      fileSize: 1_600_000,
    };
    expect(candidateName(release)).toBe('7z2409-x64.exe');
    expect(decide(release, s(), 'me')).toEqual({ intercept: true });
    // A name in the final address still wins over the link's, as the browser saves it under that name.
    expect(candidateName({ url: 'https://site.test/download?id=5', finalUrl: 'https://cdn.test/files/tool.zip' })).toBe('tool.zip');
  });

  it('intercepts large files by size when the type is unknown', () => {
    expect(decide({ url: 'https://cdn.test/blob', fileSize: 25 * 1024 * 1024 }, s(), 'me').intercept).toBe(true);
    expect(decide({ url: 'https://cdn.test/blob', fileSize: 5 * 1024 * 1024 }, s(), 'me').intercept).toBe(false);
    expect(decide({ url: 'https://cdn.test/blob', fileSize: 25 * 1024 * 1024 }, s({ minSizeMib: 0 }), 'me').intercept).toBe(false);
  });

  it('never intercepts browser-only schemes, private windows, or its own fallback downloads', () => {
    expect(decide({ url: 'blob:https://x.test/abc', filename: 'a.zip' }, s(), 'me').intercept).toBe(false);
    expect(decide({ url: 'data:application/zip;base64,AA', filename: 'a.zip' }, s(), 'me').intercept).toBe(false);
    expect(decide({ url: 'https://x.test/a.zip', incognito: true }, s(), 'me').intercept).toBe(false);
    expect(decide({ url: 'https://x.test/a.zip', incognito: true }, s({ includePrivate: true }), 'me').intercept).toBe(true);
    expect(decide({ url: 'https://x.test/a.zip', byExtensionId: 'me' }, s(), 'me').intercept).toBe(false);
    expect(decide({ url: 'https://x.test/a.zip' }, s({ mode: 'off' }), 'me').intercept).toBe(false);
  });

  it('applies allow and deny lists including subdomains', () => {
    expect(decide({ url: 'https://dl.bank.test/a.zip' }, s({ denyDomains: ['bank.test'] }), 'me').intercept).toBe(false);
    expect(decide({ url: 'https://notbank.test/a.zip' }, s({ denyDomains: ['bank.test'] }), 'me').intercept).toBe(true);
    expect(decide({ url: 'https://other.test/a.zip' }, s({ allowDomains: ['cdn.test'] }), 'me').intercept).toBe(false);
    expect(decide({ url: 'https://eu.cdn.test/a.zip' }, s({ allowDomains: ['cdn.test'] }), 'me').intercept).toBe(true);
    expect(hostMatches('EXAMPLE.test', ['example.test'])).toBe(true);
  });

  it('derives names and extensions', () => {
    expect(extensionOf('C:\\Users\\a\\file.tar.GZ')).toBe('gz');
    expect(extensionOf('.bashrc')).toBe('');
    expect(candidateName({ url: 'https://x.test/a%20b.iso?x=1' })).toBe('a b.iso');
  });

  it('deduplicates repeated URLs within the window', () => {
    const r = new RecentUrls(1000);
    expect(r.check('u', 0)).toBe(false);
    expect(r.check('u', 500)).toBe(true);
    expect(r.check('u', 2000)).toBe(false);
  });
});

describe('settings sanitization', () => {
  it('falls back to defaults for invalid values', () => {
    expect(sanitizeSettings(null)).toEqual(DEFAULT_SETTINGS);
    const out = sanitizeSettings({ mode: 'hack', minSizeMib: -5, fileTypes: ['.ZIP', 'bad ext', 3, 'zip'], denyDomains: ['*.Bank.test', 'not a domain', 'bad_domain!'], includePrivate: 'yes' });
    expect(out.mode).toBe('auto');
    expect(out.minSizeMib).toBe(0);
    expect(out.fileTypes).toEqual(['zip']);
    expect(out.denyDomains).toEqual(['bank.test']);
    expect(out.includePrivate).toBe(false);
  });

  it('leaves .torrent downloads alone unless torrent capture is on', () => {
    const t = { url: 'https://tracker.test/dl/linux.torrent', mime: 'application/x-bittorrent', fileSize: 30_000 };
    expect(decide(t, DEFAULT_SETTINGS, 'self')).toMatchObject({ intercept: false });
    expect(decide(t, { ...DEFAULT_SETTINGS, captureTorrents: true }, 'self')).toEqual({ intercept: true });
    expect(decide({ url: 'https://x.test/get?id=1', mime: 'application/x-bittorrent', fileSize: 100 }, { ...DEFAULT_SETTINGS, captureTorrents: true }, 'self')).toEqual({ intercept: true });
    expect(decide(t, { ...DEFAULT_SETTINGS, captureTorrents: true, mode: 'off' }, 'self')).toMatchObject({ intercept: false });
    expect(decide(t, { ...DEFAULT_SETTINGS, captureTorrents: true, denyDomains: ['tracker.test'] }, 'self')).toMatchObject({ intercept: false });
  });

  it('keeps torrent capture off by default and sanitizes it', () => {
    expect(DEFAULT_SETTINGS.captureTorrents).toBe(false);
    expect(sanitizeSettings({ captureTorrents: true }).captureTorrents).toBe(true);
    expect(sanitizeSettings({ captureTorrents: 'yes' }).captureTorrents).toBe(false);
  });
});
