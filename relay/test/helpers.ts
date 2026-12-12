import { abortAllDurableObjects, reset, runInDurableObject } from "cloudflare:test";
import { env, exports } from "cloudflare:workers";
import { rateKey, type RateBucket, type RelayHub } from "../src/relay-hub";
import { TEST_APPROVAL_CODE, TEST_RELAY_SECRET } from "./constants";

/** The relay's origin in tests. Any https origin works: the provider is built per origin. */
export const BASE = "https://relay.example.com";
export const RESOURCE = `${BASE}/mcp`;
export const REDIRECT_URI = "https://client.example.org/oauth/callback";

/** Sends a request to the Worker under test, never following redirects. */
export function call(path: string, init: RequestInit = {}): Promise<Response> {
  return exports.default.fetch(new Request(`${BASE}${path}`, { redirect: "manual", ...init }));
}

/** Clears KV, the Durable Object's storage and its in-memory state (and so any PC link). */
export async function resetRelay(): Promise<void> {
  await abortAllDurableObjects();
  await reset();
  // Wipe KV (OAuth clients, grants, tokens) and the hub's own storage (the lockout state)
  // explicitly as well, so no test depends on what reset() covers.
  let cursor: string | undefined;
  do {
    const page = await env.OAUTH_KV.list(cursor ? { cursor } : {});
    await Promise.all(page.keys.map((key) => env.OAUTH_KV.delete(key.name)));
    cursor = page.list_complete ? undefined : page.cursor;
  } while (cursor);
  await runInDurableObject(hubStub(), async (_: RelayHub, state) => {
    await state.storage.deleteAll();
  });
}

/** The single Durable Object instance, for reading or ageing its stored state. */
export function hubStub(): DurableObjectStub<RelayHub> {
  return env.RELAY.getByName("main");
}

/** Clears the sign-in rate limits, for tests that run many OAuth flows on purpose. */
export async function forgetRateLimits(): Promise<void> {
  await runInDurableObject(hubStub(), (_: RelayHub, state) => {
    for (const bucket of ["authorize", "register"] satisfies RateBucket[]) state.storage.kv.delete(rateKey(bucket));
  });
}

export function relayAuth(secret = TEST_RELAY_SECRET): Record<string, string> {
  return { Authorization: `Bearer ${secret}` };
}

// ---------------------------------------------------------------------------------------------
// A fake PC: the prestissimo-relay side of the WebSocket link.

export interface Envelope {
  type: string;
  id?: string;
  message?: Record<string, unknown>;
}

export type Responder = (request: Record<string, unknown>) => unknown;

/** Answers like prestissimo-mcp would: the result echoes the method and params. */
export const echo: Responder = (request) => ({ method: request.method, params: request.params ?? null });

export class FakePc {
  readonly frames: Envelope[] = [];
  /** Whether to answer `rpc` requests; switched off to test the timeout. */
  answering = true;
  respond: Responder = echo;
  readonly closed: Promise<{ code: number; reason: string }>;
  private waiters: Array<() => void> = [];

  private constructor(readonly ws: WebSocket) {
    this.closed = new Promise((resolve) => {
      ws.addEventListener("close", (event) => resolve({ code: event.code, reason: event.reason }));
    });
    ws.addEventListener("message", (event) => this.onMessage(event.data));
    ws.accept();
  }

  /** Opens the link with `GET /relay/connect`. */
  static async connect(secret = TEST_RELAY_SECRET): Promise<FakePc> {
    const response = await call("/relay/connect", { headers: { Upgrade: "websocket", ...relayAuth(secret) } });
    if (response.status !== 101 || !response.webSocket) {
      throw new Error(`link refused: ${response.status}`);
    }
    return new FakePc(response.webSocket);
  }

  private onMessage(data: unknown): void {
    if (typeof data !== "string") return;
    const frame = JSON.parse(data) as Envelope;
    this.frames.push(frame);
    for (const wake of this.waiters.splice(0)) wake();
    const request = frame.message;
    if (frame.type !== "rpc" || !request || !("id" in request) || !this.answering) return;
    this.ws.send(
      JSON.stringify({
        type: "rpc_result",
        id: frame.id,
        message: { jsonrpc: "2.0", id: request.id, result: this.respond(request) },
      }),
    );
  }

  /** Resolves once a frame matching `predicate` has arrived (or rejects after `timeoutMs`). */
  async waitForFrame(predicate: (frame: Envelope) => boolean, timeoutMs = 2000): Promise<Envelope> {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      const found = this.frames.find(predicate);
      if (found) return found;
      const left = deadline - Date.now();
      if (left <= 0) throw new Error("timed out waiting for a frame");
      await new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, left);
        this.waiters.push(() => {
          clearTimeout(timer);
          resolve();
        });
      });
    }
  }

  close(): void {
    try {
      this.ws.close(1000, "test done");
    } catch {
      // Already closed.
    }
  }
}

// ---------------------------------------------------------------------------------------------
// The AI client side: OAuth with PKCE, then MCP over POST /mcp.

function base64url(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export async function pkcePair(): Promise<{ verifier: string; challenge: string }> {
  const verifier = base64url(crypto.getRandomValues(new Uint8Array(32)));
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier));
  return { verifier, challenge: base64url(new Uint8Array(digest)) };
}

/** POST /register with client metadata (a public client unless `overrides` say otherwise). */
export function register(overrides: Record<string, unknown> = {}): Promise<Response> {
  return call("/register", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      client_name: "Claude",
      redirect_uris: [REDIRECT_URI],
      token_endpoint_auth_method: "none",
      grant_types: ["authorization_code", "refresh_token"],
      response_types: ["code"],
      ...overrides,
    }),
  });
}

export async function registerClient(clientName = "Claude", redirectUri = REDIRECT_URI): Promise<string> {
  const response = await register({ client_name: clientName, redirect_uris: [redirectUri] });
  if (response.status !== 201) throw new Error(`registration failed: ${response.status} ${await response.text()}`);
  const body = (await response.json()) as { client_id: string };
  return body.client_id;
}

export interface AuthorizationStart {
  clientId: string;
  verifier: string;
  state: string;
  url: string;
}

export async function startAuthorization(clientId: string, redirectUri = REDIRECT_URI): Promise<AuthorizationStart> {
  const { verifier, challenge } = await pkcePair();
  const state = base64url(crypto.getRandomValues(new Uint8Array(12)));
  const query = new URLSearchParams({
    response_type: "code",
    client_id: clientId,
    redirect_uri: redirectUri,
    state,
    code_challenge: challenge,
    code_challenge_method: "S256",
    scope: "prestissimo",
    resource: RESOURCE,
  });
  return { clientId, verifier, state, url: `/authorize?${query}` };
}

/** The consent form as a browser holds it: the page, its handle and the cookies it set. */
export interface ConsentForm {
  status: number;
  html: string;
  handle: string | null;
  cookies: string;
  response: Response;
}

function cookieHeader(response: Response, previous = ""): string {
  const jar = new Map<string, string>();
  for (const pair of previous.split("; ").filter(Boolean)) {
    const at = pair.indexOf("=");
    jar.set(pair.slice(0, at), pair.slice(at + 1));
  }
  for (const cookie of response.headers.getSetCookie()) {
    const pair = cookie.split(";")[0]!;
    const at = pair.indexOf("=");
    const name = pair.slice(0, at);
    const value = pair.slice(at + 1);
    if (value === "") jar.delete(name);
    else jar.set(name, value);
  }
  return [...jar].map(([name, value]) => `${name}=${value}`).join("; ");
}

async function readForm(response: Response, previousCookies = ""): Promise<ConsentForm> {
  const html = await response.text();
  const match = /name="handle" value="([^"]+)"/.exec(html);
  return {
    status: response.status,
    html,
    handle: match ? match[1]!.replace(/&#61;/g, "=") : null,
    cookies: cookieHeader(response, previousCookies),
    response,
  };
}

export async function openConsent(start: AuthorizationStart): Promise<ConsentForm> {
  return readForm(await call(start.url));
}

/** Submits the consent form the way a browser would (same URL, form encoding, cookies). */
export async function submitConsent(
  start: AuthorizationStart,
  form: ConsentForm,
  fields: { code?: string; decision?: "approve" | "deny"; handle?: string; cookies?: string },
): Promise<ConsentForm> {
  const body = new URLSearchParams({
    handle: fields.handle ?? form.handle ?? "",
    code: fields.code ?? "",
    decision: fields.decision ?? "approve",
  });
  const response = await call(start.url, {
    method: "POST",
    headers: {
      "Content-Type": "application/x-www-form-urlencoded",
      Cookie: fields.cookies ?? form.cookies,
    },
    body: body.toString(),
  });
  return readForm(response, fields.cookies ?? form.cookies);
}

export interface Tokens {
  access_token: string;
  refresh_token?: string;
  expires_in: number;
  token_type: string;
  scope: string;
}

export async function exchangeCode(start: AuthorizationStart, code: string, redirectUri = REDIRECT_URI): Promise<Response> {
  return call("/token", {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      grant_type: "authorization_code",
      code,
      redirect_uri: redirectUri,
      client_id: start.clientId,
      code_verifier: start.verifier,
      resource: RESOURCE,
    }).toString(),
  });
}

/** Runs the whole OAuth flow with the right approval code and returns the tokens. */
export async function authorize(clientName = "Claude"): Promise<Tokens & { clientId: string }> {
  const clientId = await registerClient(clientName);
  const start = await startAuthorization(clientId);
  const form = await openConsent(start);
  if (form.status !== 200) throw new Error(`consent page: ${form.status}`);
  const approved = await submitConsent(start, form, { code: TEST_APPROVAL_CODE });
  const location = approved.response.headers.get("Location");
  if (approved.status !== 302 || !location) throw new Error(`approval failed: ${approved.status}`);
  const code = new URL(location).searchParams.get("code");
  if (!code) throw new Error("no authorization code");
  const response = await exchangeCode(start, code);
  if (response.status !== 200) throw new Error(`token exchange failed: ${response.status}`);
  return { ...((await response.json()) as Tokens), clientId };
}

/** POSTs one JSON-RPC message (or raw text) to /mcp with a bearer token. */
export function mcp(token: string | null, body: unknown, init: RequestInit = {}): Promise<Response> {
  const headers: Record<string, string> = {
    "Content-Type": "application/json",
    Accept: "application/json, text/event-stream",
  };
  if (token) headers.Authorization = `Bearer ${token}`;
  return call("/mcp", {
    method: "POST",
    headers,
    body: typeof body === "string" ? body : JSON.stringify(body),
    ...init,
  });
}
