/** The extensions typed for a category, as Rust keeps them: lowercase, without the dot, each once (V1's rule). */
export function parseExtensions(text: string): string[] {
  return [
    ...new Set(
      text
        .split(/[\s,;]+/)
        .map((e) => e.trim().replace(/^\.+/, '').toLowerCase())
        .filter(Boolean),
    ),
  ];
}

/** Extensions a category shares with `others`, and the category that takes their files: `null` for this one. */
export interface ExtensionOverlap {
  extensions: string[];
  others: string[];
  wins: string | null;
}

/**
 * The `extensions` of the category `id` (`null` for a new one, which is added last) that other `categories`
 * also list (#599). Rust gives a file to the first category in the list's order that has its extension.
 */
export function extensionOverlaps(
  extensions: readonly string[],
  id: string | null,
  categories: readonly { id: string; name: string; extensions: readonly string[] }[],
): ExtensionOverlap[] {
  const found = id === null ? -1 : categories.findIndex((c) => c.id === id);
  const at = found === -1 ? categories.length : found;
  const groups = new Map<string, ExtensionOverlap>();
  for (const ext of extensions) {
    const having = categories.map((c, i) => ({ c, i })).filter(({ c }) => c.id !== id && c.extensions.includes(ext));
    const first = having[0];
    if (first === undefined) continue;
    const others = having.map(({ c }) => c.name);
    const wins = first.i < at ? first.c.name : null;
    const key = JSON.stringify([others, wins]);
    const group = groups.get(key);
    if (group) group.extensions.push(ext);
    else groups.set(key, { extensions: [ext], others, wins });
  }
  return [...groups.values()];
}

const and = (items: readonly string[]) => (items.length <= 1 ? (items[0] ?? '') : `${items.slice(0, -1).join(', ')} and ${items.at(-1) ?? ''}`);

/** An overlap in words: “csv is also in Documents; Documents wins.” */
export function overlapText(o: ExtensionOverlap): string {
  return `${and(o.extensions)} ${o.extensions.length === 1 ? 'is' : 'are'} also in ${and(o.others)}; ${o.wins ?? 'this category'} wins.`;
}
