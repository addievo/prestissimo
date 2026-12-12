import {
  AuthorizationError,
  CimdFetchError,
  authorizationErrorRedirect,
  type AuthRequest,
  type OAuthHelpers,
} from "@cloudflare/workers-oauth-provider";
import { hub, type RelayEnv } from "./env";
import { NOT_UTF8, TOO_LARGE, readBodyLimited } from "./mcp";
import { consentPage, formActionSource, htmlHeaders, lockedPage, messagePage, rateLimitedPage } from "./pages";
import { isWellFormedApprovalCode, normalizeApprovalCode } from "./security";

/** The one scope this relay grants: full use of the prestissimo tools. */
export const SCOPE = "prestissimo";

/** Every grant belongs to the PC's owner; the relay serves exactly one person. */
export const OWNER = "owner";

const MAX_FORM_BYTES = 8 * 1024;

/**
 * `/authorize`: the consent page. GET shows which client asks and the approval-code form; POST
 * checks the code (in the Durable Object, with the lockout) and completes the authorization.
 *
 * The form carries only the library's consent handle: the authorization request itself stays in
 * KV, the handle works once, for ten minutes, and only in the browser holding its SameSite
 * binding cookie, so another site cannot forge or replay a submission.
 *
 * Every GET and POST is first admitted by the Durable Object's rate limit, before anything is
 * parsed, fetched or stored: each can write a consent transaction to KV (and start a fetch of a
 * client metadata document), and strangers must not use up the daily KV writes an existing
 * connection needs.
 */
export async function handleAuthorize(request: Request, env: RelayEnv): Promise<Response> {
  const oauth = env.OAUTH_PROVIDER;
  if (!oauth) throw new Error("the OAuth provider did not set OAUTH_PROVIDER");
  if (request.method !== "GET" && request.method !== "POST") {
    return new Response(null, { status: 405, headers: { Allow: "GET, POST" } });
  }
  const admission = await hub(env).admit("authorize");
  if (!admission.allowed) return rateLimited(admission.retryAfterSeconds);
  try {
    if (request.method === "GET") return await showConsent(request, env, oauth);
    return await submitConsent(request, env, oauth);
  } catch (error) {
    return authorizationFailure(error);
  }
}

async function showConsent(request: Request, env: RelayEnv, oauth: OAuthHelpers): Promise<Response> {
  const authRequest = await oauth.parseAuthRequest(request);
  if (!authRequest.codeChallenge) {
    // The library requires PKCE only of public clients; this relay requires it of every client,
    // confidential ones included. The client and redirect URI are validated, so the error goes back.
    return redirect(authorizationErrorRedirect(authRequest, "invalid_request", "PKCE (S256) is required."));
  }
  if (!isWellFormedApprovalCode(normalizeApprovalCode(env.APPROVAL_CODE ?? ""))) return notConfigured();
  const lock = await hub(env).lockStatus();
  if (lock.locked) return locked(lock.retryAfterSeconds);
  return renderConsent(oauth, authRequest);
}

async function submitConsent(request: Request, env: RelayEnv, oauth: OAuthHelpers): Promise<Response> {
  const body = await readBodyLimited(request, MAX_FORM_BYTES);
  if (body === TOO_LARGE) return page(413, messagePage("Form too large", "Start connecting again from your AI client."));
  const form = new URLSearchParams(body === NOT_UTF8 ? "" : body);
  const handle = form.get("handle") ?? "";

  if (form.get("decision") === "deny") {
    const denied = await oauth.denyConsent(request, handle);
    return new Response(null, { status: 302, headers: denied.headers });
  }

  // Consume the handle first: it proves this browser opened the page, so a forged submission
  // never reaches the code check (and never counts against the lockout).
  const opened = await oauth.approveConsent(request, handle);
  const check = await hub(env).checkApprovalCode(form.get("code") ?? "");
  switch (check.kind) {
    case "ok": {
      const { redirectTo } = await oauth.completeAuthorization({
        request: opened.request,
        userId: OWNER,
        metadata: {},
        scope: [SCOPE],
        props: { owner: OWNER },
      });
      opened.headers.set("Location", redirectTo);
      return new Response(null, { status: 302, headers: opened.headers });
    }
    case "empty":
      return renderConsent(oauth, opened.request, "Enter the approval code.", 400, opened.headers);
    case "wrong":
      return renderConsent(
        oauth,
        opened.request,
        `That code is not right. ${check.triesLeft} ${check.triesLeft === 1 ? "try" : "tries"} left before the form locks for 10 minutes.`,
        403,
        opened.headers,
      );
    case "locked":
      return locked(check.retryAfterSeconds, opened.headers);
    case "not_configured":
      return notConfigured();
  }
}

/**
 * Renders the form for a validated authorization request with a fresh handle. `carry` holds
 * cookies from the previous step (clearing the spent handle's binding).
 */
async function renderConsent(
  oauth: OAuthHelpers,
  authRequest: AuthRequest,
  error?: string,
  status = 200,
  carry?: Headers,
): Promise<Response> {
  const details = await oauth.describeConsent(authRequest);
  const consent = await oauth.beginConsent(authRequest);
  const headers = htmlHeaders({ formTarget: formActionSource(details.redirectUri) });
  for (const cookie of carry?.getSetCookie() ?? []) headers.append("Set-Cookie", cookie);
  for (const cookie of consent.headers.getSetCookie()) headers.append("Set-Cookie", cookie);
  return new Response(consentPage(details, consent.handle, { error }), { status, headers });
}

function locked(retryAfterSeconds: number, carry?: Headers): Response {
  const headers = htmlHeaders();
  headers.set("Retry-After", String(retryAfterSeconds));
  for (const cookie of carry?.getSetCookie() ?? []) headers.append("Set-Cookie", cookie);
  return new Response(lockedPage(retryAfterSeconds), { status: 429, headers });
}

function rateLimited(retryAfterSeconds: number): Response {
  const headers = htmlHeaders();
  headers.set("Retry-After", String(retryAfterSeconds));
  return new Response(rateLimitedPage(retryAfterSeconds), { status: 429, headers });
}

function redirect(location: string): Response {
  return new Response(null, { status: 302, headers: { Location: location, "Cache-Control": "no-store" } });
}

function notConfigured(): Response {
  return page(
    503,
    messagePage(
      "This relay is not set up",
      "It has no approval code yet. On your PC, run: prestissimo connect claude-web",
    ),
  );
}

function page(status: number, html: string): Response {
  return new Response(html, { status, headers: htmlHeaders() });
}

/**
 * Errors from the OAuth helpers. A redirect back to the client is used only when the library
 * validated the client and its redirect URI; everything else is shown here.
 */
function authorizationFailure(error: unknown): Response {
  if (error instanceof AuthorizationError) {
    if (error.redirectTo) return redirect(error.redirectTo);
    return page(400, messagePage("This sign-in cannot go on", `${error.description} Start connecting again from your AI client.`));
  }
  if (error instanceof CimdFetchError) {
    return page(400, messagePage("This app could not be verified", "Its published details could not be read. Try again later."));
  }
  throw error;
}
