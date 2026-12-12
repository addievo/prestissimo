import { describe, expect, it } from "vitest";
import { formActionSource, htmlHeaders } from "../src/pages";
import {
  bearerToken,
  displayText,
  escapeHtml,
  isWellFormedApprovalCode,
  normalizeApprovalCode,
  secretMatches,
  timingSafeEqualStrings,
} from "../src/security";

describe("approval code", () => {
  it("ignores case, spaces and dashes", () => {
    const canonical = "ABCDEFGHJKMNPQRS";
    for (const typed of ["ABCD-EFGH-JKMN-PQRS", "abcd efgh jkmn pqrs", " aBcD-eFgH  jKmN-pQrS ", "abcdefghjkmnpqrs"]) {
      expect(normalizeApprovalCode(typed)).toBe(canonical);
    }
    expect(isWellFormedApprovalCode(canonical)).toBe(true);
  });

  it("reads O as 0 and I and L as 1, as Crockford base32 does", () => {
    expect(normalizeApprovalCode("0OIl-1111-0000-ZZZZ")).toBe("001111110000ZZZZ");
  });

  it("rejects codes of the wrong length or alphabet", () => {
    expect(isWellFormedApprovalCode("ABCDEFGHJKMNPQR")).toBe(false);
    expect(isWellFormedApprovalCode("ABCDEFGHJKMNPQRST")).toBe(false);
    expect(isWellFormedApprovalCode("ABCDEFGHJKMNPQRU")).toBe(false); // U is not in the alphabet
    expect(isWellFormedApprovalCode("")).toBe(false);
  });
});

describe("constant-time comparison", () => {
  it("compares strings of equal and different lengths", () => {
    expect(timingSafeEqualStrings("ABCD", "ABCD")).toBe(true);
    expect(timingSafeEqualStrings("ABCD", "ABCE")).toBe(false);
    expect(timingSafeEqualStrings("ABCD", "ABC")).toBe(false);
    expect(timingSafeEqualStrings("", "")).toBe(true);
  });

  it("compares secrets through their digests", async () => {
    expect(await secretMatches("s3cret-value", "s3cret-value")).toBe(true);
    expect(await secretMatches("s3cret-valuf", "s3cret-value")).toBe(false);
    expect(await secretMatches("", "s3cret-value")).toBe(false);
  });
});

describe("bearer tokens", () => {
  it("takes only a well-formed Bearer header", () => {
    expect(bearerToken("Bearer abc")).toBe("abc");
    expect(bearerToken("bearer abc")).toBe("abc");
    expect(bearerToken("Bearer  abc ")).toBe("abc");
    expect(bearerToken("Bearer")).toBeNull();
    expect(bearerToken("Bearer a b")).toBeNull();
    expect(bearerToken("Basic abc")).toBeNull();
    expect(bearerToken(null)).toBeNull();
  });
});

describe("HTML output", () => {
  it("escapes markup and attribute breakers", () => {
    expect(escapeHtml(`<a href="x" onclick='y'>&\`=`)).toBe(
      "&lt;a href&#61;&quot;x&quot; onclick&#61;&#39;y&#39;&gt;&amp;&#96;&#61;",
    );
  });

  it("strips control and bidirectional characters from client text and shortens it", () => {
    expect(displayText("Clau\u202Ede\u0000\u200B   Desktop\n")).toBe("Claude Desktop");
    expect(Array.from(displayText("x".repeat(200), 10))).toHaveLength(10);
  });

  it("escapes a 64 KB hostile name quickly", async () => {
    const hostile = `<script>${"\"'<>&".repeat(13_000)}</script>`;
    const started = await wallClock();
    const out = escapeHtml(displayText(hostile, 100_000));
    expect((await wallClock()) - started).toBeLessThan(200);
    expect(out).not.toMatch(/[<>"']/);
  });
});

describe("consent page form-action", () => {
  it("names the origin of an http(s) redirect URI", () => {
    expect(formActionSource("https://claude.ai/api/mcp/auth_callback")).toBe("https://claude.ai");
    expect(formActionSource("http://127.0.0.1:33418/callback")).toBe("http://127.0.0.1:33418");
    expect(formActionSource("http://[::1]:8080/cb")).toBe("http://[::1]:8080");
  });

  it("names the scheme of a private-use redirect URI, so the redirect after a submit is allowed", () => {
    expect(formActionSource("com.example.app:/oauth/callback")).toBe("com.example.app:");
    expect(formActionSource("cursor://anysphere.cursor-mcp/oauth/callback")).toBe("cursor:");
    const csp = htmlHeaders({ formTarget: formActionSource("com.example.app:/oauth/callback") }).get("Content-Security-Policy")!;
    expect(csp).toContain("form-action 'self' com.example.app:;");
  });

  it("never names a dangerous scheme or something that is not a URI", () => {
    for (const uri of ["javascript:alert(1)", "data:text/html,x", "vbscript:x", "file:///c:/x", "blob:https://a/x", "about:blank", "not a uri", ""]) {
      expect(formActionSource(uri)).toBeUndefined();
    }
    expect(htmlHeaders().get("Content-Security-Policy")).toContain("form-action 'self';");
  });
});

/**
 * Date.now() after a timer turn. Inside workerd the clock only moves between I/O events, so a
 * measurement of pure computation has to end on one.
 */
async function wallClock(): Promise<number> {
  await new Promise((resolve) => setTimeout(resolve, 0));
  return Date.now();
}
