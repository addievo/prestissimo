import type { ConsentDescription } from "@cloudflare/workers-oauth-provider";
import { displayText, escapeHtml } from "./security";

/**
 * The consent page and its error pages: plain server-rendered HTML with no scripts and no
 * external assets. Every value that came from a client or a request is passed through
 * `escapeHtml` (and client-chosen text through `displayText` first).
 */

const STYLE = `
:root{color-scheme:light dark;font-family:system-ui,-apple-system,"Segoe UI",sans-serif}
body{margin:0;display:flex;justify-content:center;padding:2rem 1rem}
main{max-width:30rem;width:100%}
h1{font-size:1.35rem;line-height:1.3;margin:0 0 1rem}
p{line-height:1.5}
.who{font-weight:600}
.note{opacity:.8;font-size:.92rem}
.warn{border-left:4px solid #c80;padding:.4rem .8rem}
.error{border-left:4px solid #c22;padding:.4rem .8rem;font-weight:600}
label{display:block;font-weight:600;margin:1.2rem 0 .4rem}
input[type=text]{font:1.2rem ui-monospace,Consolas,monospace;letter-spacing:.08em;width:100%;box-sizing:border-box;padding:.5rem;text-transform:uppercase}
.buttons{display:flex;gap:.6rem;margin-top:1rem}
button{font:inherit;padding:.5rem 1.2rem;cursor:pointer}
`;

export interface PageHeadersOptions {
  /** CSP source the form may hand the browser to after a submit (see `formActionSource`). */
  formTarget?: string;
}

/** Headers for every HTML page: no caching, no framing, no scripts, no referrer. */
export function htmlHeaders(options: PageHeadersOptions = {}): Headers {
  // form-action also governs the redirect that follows a submit, so it names the client's origin.
  const formAction = ["'self'", options.formTarget].filter(Boolean).join(" ");
  return new Headers({
    "Content-Type": "text/html; charset=utf-8",
    "Cache-Control": "no-store",
    "Content-Security-Policy": `default-src 'none'; style-src 'unsafe-inline'; form-action ${formAction}; frame-ancestors 'none'; base-uri 'none'`,
    "X-Frame-Options": "DENY",
    "X-Content-Type-Options": "nosniff",
    "Referrer-Policy": "no-referrer",
  });
}

/** Schemes never allowed as a form target, whatever a client registered. */
const UNSAFE_SCHEMES = new Set(["javascript:", "data:", "vbscript:", "file:", "blob:", "filesystem:", "about:", "mailto:"]);

/**
 * The CSP source for a validated redirect URI, for the page's form-action (which browsers also
 * apply to the redirect that follows a submit): the origin of an http(s) URI, the scheme of a
 * private-use one (`com.example.app:`), or undefined when none can be written in a source list.
 * Today the OAuth library refuses private-use redirect URIs in requests (MCP asks for https or a
 * loopback address), so only the first case is reached; the second keeps the page right if that
 * policy ever changes.
 */
export function formActionSource(redirectUri: string): string | undefined {
  let url: URL;
  try {
    url = new URL(redirectUri);
  } catch {
    return undefined;
  }
  if (url.protocol === "https:" || url.protocol === "http:") {
    return /^https?:\/\/[A-Za-z0-9.\-[\]:]+$/.test(url.origin) ? url.origin : undefined;
  }
  return /^[a-z][a-z0-9+.-]*:$/.test(url.protocol) && !UNSAFE_SCHEMES.has(url.protocol) ? url.protocol : undefined;
}

function page(title: string, body: string): string {
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="referrer" content="no-referrer">
<title>${escapeHtml(title)}</title>
<style>${STYLE}</style>
</head>
<body><main>
${body}
</main></body>
</html>`;
}

export interface ConsentPageOptions {
  /** Shown above the form after a wrong or missing code. */
  error?: string;
}

/** The consent page: who is asking, where access goes, and the approval-code form. */
export function consentPage(details: ConsentDescription, handle: string, options: ConsentPageOptions = {}): string {
  const name = escapeHtml(displayText(details.clientName) || "An unnamed app");
  const origin = details.clientDomain
    ? `<p>Published by <span class="who">${escapeHtml(displayText(details.clientDomain, 120))}</span>.</p>`
    : `<p class="note">This app named itself when it registered, so its name is not verified.</p>`;
  const target = escapeHtml(displayText(details.redirectHost, 120));
  const loopback = details.redirectIsLoopback
    ? `<p class="warn">Access goes to an app on a computer, not to a website. Continue only if you just started connecting from it.</p>`
    : "";
  const error = options.error ? `<p class="error" role="alert">${escapeHtml(options.error)}</p>` : "";
  return page(
    "Allow access to prestissimo?",
    `<h1>Allow <span class="who">${name}</span> to control prestissimo?</h1>
${origin}
<p>After you allow it, access is sent to <span class="who">${target}</span>.</p>
${loopback}
<p class="note">It will be able to play, pause and skip, search your library and Apple Music, and see your queue and playlists. It never gets your Apple Music sign-in, the audio or lyrics.</p>
${error}
<form method="post">
<input type="hidden" name="handle" value="${escapeHtml(handle)}">
<label for="code">Approval code</label>
<input type="text" id="code" name="code" autocomplete="off" autocapitalize="characters" spellcheck="false" maxlength="64" placeholder="XXXX-XXXX-XXXX-XXXX" autofocus>
<p class="note">On your PC, <code>prestissimo connect claude-web --code</code> shows it.</p>
<div class="buttons">
<button type="submit" name="decision" value="approve">Allow</button>
<button type="submit" name="decision" value="deny">Deny</button>
</div>
</form>`,
  );
}

/** Shown while the form is locked after too many wrong codes. */
export function lockedPage(retryAfterSeconds: number): string {
  const minutes = Math.max(1, Math.ceil(retryAfterSeconds / 60));
  return page(
    "Too many wrong codes",
    `<h1>Too many wrong codes</h1>
<p>The form is locked for ${minutes} more minute${minutes === 1 ? "" : "s"}. Then start connecting again from your AI client.</p>`,
  );
}

/** Shown while the relay admits no more sign-in requests (the anonymous rate limit). */
export function rateLimitedPage(retryAfterSeconds: number): string {
  const minutes = Math.max(1, Math.ceil(retryAfterSeconds / 60));
  const wait = minutes >= 120 ? `${Math.ceil(minutes / 60)} hours` : `${minutes} minute${minutes === 1 ? "" : "s"}`;
  return page(
    "Too many sign-in requests",
    `<h1>Too many sign-in requests</h1>
<p>This relay is getting more sign-in requests than it allows. Try again in ${wait}. Apps that are already connected keep working.</p>`,
  );
}

/** A page for a request that cannot go on (expired form, unknown client, relay not set up). */
export function messagePage(title: string, message: string): string {
  return page(title, `<h1>${escapeHtml(title)}</h1>\n<p>${escapeHtml(message)}</p>`);
}
