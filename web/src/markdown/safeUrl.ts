const SAFE_SCHEMES = new Set(["http:", "https:", "mailto:"]);

/** The url unchanged when its scheme is safe to follow, else none. */
export function safeUrl(url: string): string | undefined {
  try {
    return SAFE_SCHEMES.has(new URL(url).protocol) ? url : undefined;
  } catch {
    // A relative url has no scheme of its own; the page has no place for it.
    return undefined;
  }
}
