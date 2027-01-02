/**
 * Return a normalized URL string only when `raw` uses `http:` or `https:`.
 * Blocks `javascript:`, `data:`, and other non-web schemes on dynamic links.
 */
export function safeExternalHref(raw: string | null | undefined): string | null {
  if (!raw) return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
      return trimmed;
    }
    return null;
  } catch {
    return null;
  }
}
