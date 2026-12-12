/**
 * Small security helpers: constant-time comparison, the approval code format, bearer parsing and
 * HTML escaping. Nothing here logs.
 */

const encoder = new TextEncoder();

/**
 * Compares two strings in time that depends only on their lengths. The lengths of what is compared
 * here (a 16-character approval code, a SHA-256 digest) are public, so only the contents need
 * protecting.
 */
export function timingSafeEqualStrings(a: string, b: string): boolean {
  const left = encoder.encode(a);
  const right = encoder.encode(b);
  if (left.byteLength !== right.byteLength) {
    // Do the same amount of work as a real comparison, then refuse.
    crypto.subtle.timingSafeEqual(right, right);
    return false;
  }
  return crypto.subtle.timingSafeEqual(left, right);
}

async function sha256(value: string): Promise<ArrayBuffer> {
  return crypto.subtle.digest("SHA-256", encoder.encode(value));
}

/**
 * Whether a presented secret equals the configured one. Both are hashed first, so the comparison
 * runs over two 32-byte digests and leaks neither content nor length.
 */
export async function secretMatches(presented: string, expected: string): Promise<boolean> {
  const [a, b] = await Promise.all([sha256(presented), sha256(expected)]);
  return crypto.subtle.timingSafeEqual(a, b);
}

/** RELAY_SECRET is 32 random bytes in base64url (43 characters); anything much shorter is refused. */
export const MIN_RELAY_SECRET_LENGTH = 32;

/** The token of an `Authorization: Bearer <token>` header, or null. */
export function bearerToken(header: string | null): string | null {
  if (!header) return null;
  const match = /^Bearer[\t ]+(\S+)[\t ]*$/i.exec(header);
  return match ? match[1]! : null;
}

/** Crockford base32: digits and capitals without I, L, O and U. */
const APPROVAL_CODE_PATTERN = /^[0-9A-HJKMNP-TV-Z]{16}$/;

/**
 * Canonical form of an approval code: case, spaces and dashes are ignored, and the letters
 * Crockford base32 reads as digits (O as 0, I and L as 1) are mapped, so `abcd-efgh jkmn-pqrs`
 * and `ABCDEFGHJKMNPQRS` are the same code.
 */
export function normalizeApprovalCode(input: string): string {
  return input
    .toUpperCase()
    .replace(/[\s\-\u2010-\u2015]/g, "")
    .replace(/O/g, "0")
    .replace(/[IL]/g, "1");
}

/** Whether a normalized code has the APPROVAL_CODE format (16 Crockford base32 characters). */
export function isWellFormedApprovalCode(normalized: string): boolean {
  return APPROVAL_CODE_PATTERN.test(normalized);
}

const HTML_ESCAPES: Record<string, string> = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&#39;",
  "`": "&#96;",
  "=": "&#61;",
};

/** Escapes a value for HTML text and for double-quoted attribute values. */
export function escapeHtml(value: string): string {
  return value.replace(/[&<>"'`=]/g, (char) => HTML_ESCAPES[char]!);
}

/**
 * Text that came from a client (its self-chosen name, say), made safe to show: control characters
 * and bidirectional overrides removed (they can make one name look like another), whitespace
 * collapsed, and cut to `max` characters. Escape the result before putting it in HTML.
 */
export function displayText(value: string, max = 80): string {
  const cleaned = value
    .replace(/[\u0000-\u001f\u007f-\u009f\u061C\u200B-\u200F\u202A-\u202E\u2066-\u2069\uFEFF]/g, "")
    .replace(/\s+/g, " ")
    .trim();
  const chars = Array.from(cleaned);
  return chars.length > max ? `${chars.slice(0, max - 1).join("")}\u2026` : cleaned;
}
