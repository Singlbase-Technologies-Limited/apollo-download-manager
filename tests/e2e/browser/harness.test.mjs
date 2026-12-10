import { describe, expect, it } from 'vitest';
import { pageFixture, scriptJson } from './harness.mjs';

/** The text between each inline `<script>` and its closing tag. */
const scripts = (html) => [...html.matchAll(/<script>([\s\S]*?)<\/script>/g)].map((m) => m[1]);

// #610 (CodeQL js/bad-code-sanitization): JSON placed inside an inline script must never close the script element.
describe('JSON for an inline script', () => {
  it('escapes what could end the script or the string, and reads back the same', () => {
    // U+2028 and U+2029 end a line in older JavaScript, though not in JSON.
    const separators = String.fromCharCode(0x2028, 0x2029);
    const hostile = `</script><script>alert(1)</script>${separators}<!--`;
    const json = scriptJson(hostile);
    expect(json).not.toMatch(/[<>]/);
    for (const c of separators) expect(json).not.toContain(c);
    expect(JSON.parse(json)).toBe(hostile);
  });

  it('keeps every page fixture’s inline script free of markup', () => {
    for (const url of ['/page/late', '/page/big']) {
      const found = scripts(pageFixture(url));
      expect(found.length, url).toBe(1);
      expect(found[0], url).not.toContain('<');
    }
  });
});
