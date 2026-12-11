import { describe, expect, it } from 'vitest';
import { extensionOverlaps, overlapText, parseExtensions } from './parseExtensions';

describe('parseExtensions', () => {
  it('splits on spaces, commas and semicolons, without dots, lowercase, each once', () => {
    expect(parseExtensions(' .ZIP, 7z;rar  zip ..tar ')).toEqual(['zip', '7z', 'rar', 'tar']);
  });

  it('is empty for nothing typed', () => {
    expect(parseExtensions('  , ; ')).toEqual([]);
  });
});

// #599 (PO decision: warn, keep the order): the first category in the list that has an extension takes its files.
describe('extensionOverlaps', () => {
  const documents = { id: 'documents', name: 'Documents', extensions: ['pdf', 'csv', 'txt'] };
  const data = { id: 'c-1', name: 'Data', extensions: ['csv', 'json'] };
  const later = { id: 'c-2', name: 'Later', extensions: ['json', 'xml'] };

  it('says which category a shared extension goes to, the one listed first', () => {
    expect(extensionOverlaps(['csv', 'tsv', 'txt'], null, [documents, data])).toEqual([
      { extensions: ['csv'], others: ['Documents', 'Data'], wins: 'Documents' },
      { extensions: ['txt'], others: ['Documents'], wins: 'Documents' },
    ]);
  });

  it('lets the edited category win over one listed after it', () => {
    expect(extensionOverlaps(['csv', 'json', 'xml'], 'c-1', [documents, data, later])).toEqual([
      { extensions: ['csv'], others: ['Documents'], wins: 'Documents' },
      { extensions: ['json', 'xml'], others: ['Later'], wins: null },
    ]);
  });

  it('says it in words', () => {
    expect(overlapText({ extensions: ['csv'], others: ['Documents', 'Data'], wins: 'Documents' })).toBe('csv is also in Documents and Data; Documents wins.');
    expect(overlapText({ extensions: ['json', 'xml'], others: ['Later'], wins: null })).toBe('json and xml are also in Later; this category wins.');
  });

  it('is empty when no other category has them', () => {
    expect(extensionOverlaps(['csv', 'json'], 'c-1', [data])).toEqual([]);
  });
});
