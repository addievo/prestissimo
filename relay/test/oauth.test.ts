import { runInDurableObject } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RelayHub } from "../src/relay-hub";
import { TEST_APPROVAL_CODE } from "./constants";
import {
  FakePc,
  REDIRECT_URI,
  RESOURCE,
  call,
  exchangeCode,
  mcp,
  openConsent,
  register,
  registerClient,
  resetRelay,
  startAuthorization,
  submitConsent,
  type AuthorizationStart,
  type ConsentForm,
  type Tokens,
} from "./helpers";

/** docs/remote-mcp.md, "OAuth", and the /authorize consent page. */
describe("OAuth", () => {
  const open: FakePc[] = [];
  beforeEach(resetRelay);
  afterEach(() => {
    for (const pc of open.splice(0)) pc.close();
  });

  async function begin(clientName = "Claude"): Promise<{ start: AuthorizationStart; form: ConsentForm }> {
    const clientId = await registerClient(clientName);
    const start = await startAuthorization(clientId);
    return { start, form: await openConsent(start) };
  }

  /** The DO's stored lockout state, for checking and ageing it. */
  function hubStub() {
    return env.RELAY.getByName("main");
  }

  it("publishes discovery metadata for the authorization server and the resource", async () => {
    const as = await call("/.well-known/oauth-authorization-server");
    expect(as.status).toBe(200);
    const metadata = (await as.json()) as Record<string, unknown>;
    expect(metadata).toMatchObject({
      issuer: "https://relay.example.com",
      authorization_endpoint: "https://relay.example.com/authorize",
      token_endpoint: "https://relay.example.com/token",
      registration_endpoint: "https://relay.example.com/register",
    });
    expect(metadata.code_challenge_methods_supported).toEqual(["S256"]);
    expect(metadata.grant_types_supported).toEqual(expect.arrayContaining(["authorization_code", "refresh_token"]));

    const resource = await call("/.well-known/oauth-protected-resource/mcp");
    expect(await resource.json()).toMatchObject({ resource: RESOURCE });
  });

  it("runs the full flow: register, authorize with PKCE (wrong code, then right), token, /mcp", async () => {
    const { start, form } = await begin();
    expect(form.status).toBe(200);
    expect(form.html).toContain("Allow <span class=\"who\">Claude</span> to control prestissimo?");
    expect(form.html).toContain("client.example.org"); // where access goes
    expect(form.html).toContain("not verified");
    expect(form.handle).toBeTruthy();
    expect(form.cookies).toMatch(/__Host-oauth-consent-/);
    const page = form.response.headers;
    expect(page.get("X-Frame-Options")).toBe("DENY");
    expect(page.get("Content-Security-Policy")).toContain("frame-ancestors 'none'");
    expect(page.get("Content-Security-Policy")).toContain("default-src 'none'");
    expect(page.get("Cache-Control")).toBe("no-store");

    // A wrong code is refused, the form comes back with a fresh handle.
    const wrong = await submitConsent(start, form, { code: "ZZZZ-ZZZZ-ZZZZ-ZZZZ" });
    expect(wrong.status).toBe(403);
    expect(wrong.html).toContain("That code is not right. 4 tries left");
    expect(wrong.handle).toBeTruthy();
    expect(wrong.handle).not.toBe(form.handle);

    // The spent handle cannot be used again, even with the right code.
    const replay = await submitConsent(start, form, { code: TEST_APPROVAL_CODE, cookies: wrong.cookies });
    expect(replay.status).toBe(400);

    // The right code, typed loosely (case, spaces, dashes do not matter).
    const approved = await submitConsent(start, wrong, { code: " abcd efgh-jkmn pqrs " });
    expect(approved.status).toBe(302);
    const location = new URL(approved.response.headers.get("Location")!);
    expect(`${location.origin}${location.pathname}`).toBe(REDIRECT_URI);
    expect(location.searchParams.get("state")).toBe(start.state);
    expect(location.searchParams.get("iss")).toBe("https://relay.example.com");
    const code = location.searchParams.get("code")!;
    expect(code).toBeTruthy();

    // PKCE: the code is worthless without the verifier.
    const stolen = await exchangeCode({ ...start, verifier: "x".repeat(43) }, code);
    expect(stolen.status).toBe(400);

    // (Whether a failed exchange burns the code is the library's call; use a fresh one.)
    const fresh = await startAuthorization(start.clientId);
    const freshForm = await openConsent(fresh);
    const freshApproved = await submitConsent(fresh, freshForm, { code: TEST_APPROVAL_CODE });
    const freshCode = new URL(freshApproved.response.headers.get("Location")!).searchParams.get("code")!;
    const tokenResponse = await exchangeCode(fresh, freshCode);
    expect(tokenResponse.status).toBe(200);
    const tokens = (await tokenResponse.json()) as Tokens & { resource?: string };
    expect(tokens.token_type.toLowerCase()).toBe("bearer");
    expect(tokens.expires_in).toBe(3600);
    expect(tokens.refresh_token).toBeTruthy();
    expect(tokens.scope).toBe("prestissimo");
    expect(tokens.resource).toBe(RESOURCE);

    // The token works at /mcp.
    const pc = await FakePc.connect();
    open.push(pc);
    const response = await mcp(tokens.access_token, { jsonrpc: "2.0", id: 1, method: "ping" });
    expect(await response.json()).toEqual({ jsonrpc: "2.0", id: 1, result: { method: "ping", params: null } });

    // The refresh token is good for 30 days and rotates.
    const refreshed = await call("/token", {
      method: "POST",
      headers: { "Content-Type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "refresh_token",
        refresh_token: tokens.refresh_token!,
        client_id: fresh.clientId,
      }).toString(),
    });
    expect(refreshed.status).toBe(200);
    const next = (await refreshed.json()) as Tokens;
    expect(next.access_token).not.toBe(tokens.access_token);
    expect((await mcp(next.access_token, { jsonrpc: "2.0", id: 2, method: "ping" })).status).toBe(200);

    const grants = await env.OAUTH_KV.list({ prefix: "grant:owner:" });
    expect(grants.keys.length).toBeGreaterThan(0);
    const expiration = grants.keys[0]!.expiration!;
    const days = (expiration - Date.now() / 1000) / 86400;
    expect(days).toBeGreaterThan(29.9);
    expect(days).toBeLessThanOrEqual(30);
  });

  it("refuses an authorization request without PKCE", async () => {
    const clientId = await registerClient();
    const start = await startAuthorization(clientId);
    const url = start.url.replace(/&code_challenge=[^&]+&code_challenge_method=S256/, "");
    const response = await call(url);
    // The client and redirect URI are valid, so the error goes back to the client.
    expect(response.status).toBe(302);
    const location = new URL(response.headers.get("Location")!);
    expect(location.searchParams.get("error")).toBe("invalid_request");
  });

  it("requires PKCE of confidential clients too", async () => {
    const registered = await register({ client_name: "Server app", token_endpoint_auth_method: "client_secret_basic" });
    expect(registered.status).toBe(201);
    const client = (await registered.json()) as { client_id: string; client_secret?: string };
    expect(client.client_secret).toBeTruthy();

    const start = await startAuthorization(client.client_id);
    const response = await call(start.url.replace(/&code_challenge=[^&]+&code_challenge_method=S256/, ""));
    expect(response.status).toBe(302);
    const location = new URL(response.headers.get("Location")!);
    expect(`${location.origin}${location.pathname}`).toBe(REDIRECT_URI);
    expect(location.searchParams.get("error")).toBe("invalid_request");
    expect(location.searchParams.get("state")).toBe(start.state);
    // Refused before any consent transaction was started.
    expect(response.headers.getSetCookie()).toHaveLength(0);
    expect((await env.OAUTH_KV.list({ prefix: "transaction:" })).keys).toHaveLength(0);

    // With PKCE the same client gets the form.
    const form = await openConsent(start);
    expect(form.status).toBe(200);
    expect(form.handle).toBeTruthy();
  });

  it("keeps private-use redirect URIs out of authorization requests", async () => {
    // Registering one next to an https callback is allowed (Cursor does), using it is not: MCP
    // asks for https or a loopback address, so the form never targets a private-use scheme.
    const nativeUri = "com.example.app:/oauth/callback";
    const registered = await register({ client_name: "Native", redirect_uris: [REDIRECT_URI, nativeUri] });
    expect(registered.status).toBe(201);
    const { client_id } = (await registered.json()) as { client_id: string };
    const form = await openConsent(await startAuthorization(client_id, nativeUri));
    expect(form.status).toBe(400);
    expect(form.response.headers.get("Location")).toBeNull();
    expect(form.handle).toBeNull();
  });

  it("renders unknown clients and foreign redirect URIs locally, never redirecting", async () => {
    const unknown = await openConsent(await startAuthorization("no-such-client"));
    expect(unknown.status).toBe(400);
    expect(unknown.response.headers.get("Location")).toBeNull();

    const clientId = await registerClient();
    const evil = await openConsent(await startAuthorization(clientId, "https://evil.example.net/cb"));
    expect(evil.status).toBe(400);
    expect(evil.response.headers.get("Location")).toBeNull();
    expect(evil.handle).toBeNull();
  });

  it("locks the form for 10 minutes after 5 wrong codes", async () => {
    let { start, form } = await begin();
    for (let attempt = 1; attempt <= 4; attempt++) {
      form = await submitConsent(start, form, { code: `WRONG${attempt}` });
      expect(form.status).toBe(403);
      expect(form.html).toContain(`${5 - attempt} ${5 - attempt === 1 ? "try" : "tries"} left`);
    }
    const fifth = await submitConsent(start, form, { code: "WRONG5" });
    expect(fifth.status).toBe(429);
    expect(fifth.html).toContain("Too many wrong codes");
    expect(fifth.html).toContain("10 more minutes");
    expect(Number(fifth.response.headers.get("Retry-After"))).toBeGreaterThan(590);
    expect(fifth.handle).toBeNull();

    // Locked: a new attempt with the right code is refused, and so is the page itself.
    const again = await begin();
    expect(again.form.status).toBe(429);
    expect(again.form.handle).toBeNull();

    // The lock lasts 10 minutes.
    const stored = await runInDurableObject(hubStub(), (_: RelayHub, state) =>
      state.storage.kv.get<{ wrong: number[]; lockedUntil: number }>("lockout"),
    );
    const minutes = (stored!.lockedUntil - Date.now()) / 60_000;
    expect(minutes).toBeGreaterThan(9.9);
    expect(minutes).toBeLessThanOrEqual(10);

    // Ten minutes later the form works again.
    await runInDurableObject(hubStub(), (_: RelayHub, state) => {
      state.storage.kv.put("lockout", { wrong: [], lockedUntil: Date.now() - 1 });
    });
    ({ start, form } = await begin());
    expect(form.status).toBe(200);
    const approved = await submitConsent(start, form, { code: TEST_APPROVAL_CODE });
    expect(approved.status).toBe(302);
  });

  it("counts concurrent wrong codes one at a time", async () => {
    const clientId = await registerClient();
    async function openForms(count: number): Promise<Array<{ start: AuthorizationStart; form: ConsentForm }>> {
      return Promise.all(
        Array.from({ length: count }, async () => {
          const start = await startAuthorization(clientId);
          const form = await openConsent(start);
          expect(form.status).toBe(200);
          return { start, form };
        }),
      );
    }
    function storedLockout() {
      return runInDurableObject(hubStub(), (_: RelayHub, state) =>
        state.storage.kv.get<{ wrong: number[]; lockedUntil: number }>("lockout"),
      );
    }

    // Four at once: each is counted exactly once.
    const four = await Promise.all((await openForms(4)).map(({ start, form }) => submitConsent(start, form, { code: "WRONG" })));
    expect(four.map((r) => r.status)).toEqual([403, 403, 403, 403]);
    const triesLeft = four.map((r) => Number(/(\d) tr(?:y|ies) left/.exec(r.html)![1])).sort();
    expect(triesLeft).toEqual([1, 2, 3, 4]);
    expect((await storedLockout())!.wrong).toHaveLength(4);

    // From a clean slate, eight at once: exactly five count, the fifth locks the form, the other
    // three find it locked, and none gets through.
    await runInDurableObject(hubStub(), (_: RelayHub, state) => {
      state.storage.kv.delete("lockout");
    });
    const eight = await Promise.all((await openForms(8)).map(({ start, form }) => submitConsent(start, form, { code: "WRONG" })));
    const statuses = eight.map((r) => r.status);
    expect(statuses.filter((s) => s === 403)).toHaveLength(4);
    expect(statuses.filter((s) => s === 429)).toHaveLength(4);
    expect(statuses).not.toContain(302);
    const stored = (await storedLockout())!;
    expect(stored.wrong).toEqual([]);
    expect(stored.lockedUntil).toBeGreaterThan(Date.now() + 9 * 60_000);
  });

  it("counts wrong codes over a sliding 10-minute window", async () => {
    // Four wrong codes eleven minutes ago no longer count.
    const old = Date.now() - 11 * 60_000;
    await runInDurableObject(hubStub(), (_: RelayHub, state) => {
      state.storage.kv.put("lockout", { wrong: [old, old, old, old], lockedUntil: 0 });
    });
    const { start, form } = await begin();
    const wrong = await submitConsent(start, form, { code: "NOPE" });
    expect(wrong.status).toBe(403);
    expect(wrong.html).toContain("4 tries left");
  });

  it("does not count an empty code as a wrong one", async () => {
    const { start, form } = await begin();
    const empty = await submitConsent(start, form, { code: "  - " });
    expect(empty.status).toBe(400);
    expect(empty.html).toContain("Enter the approval code.");
    const wrong = await submitConsent(start, empty, { code: "NOPE" });
    expect(wrong.html).toContain("4 tries left");
  });

  it("rejects a forged submission (no binding cookie) without checking or counting the code", async () => {
    const { start, form } = await begin();
    // Another site posting the form: it cannot send the SameSite binding cookie.
    const forged = await submitConsent(start, form, { code: TEST_APPROVAL_CODE, cookies: "" });
    expect(forged.status).toBe(400);
    expect(forged.response.headers.get("Location")).toBeNull();
    // A made-up handle with the real cookie fails the same way.
    const madeUp = await submitConsent(start, form, { code: "WRONG", handle: "made-up-handle" });
    expect(madeUp.status).toBe(400);
    // Neither counted against the lockout, and the real form still works.
    const wrong = await submitConsent(start, form, { code: "WRONG" });
    expect(wrong.html).toContain("4 tries left");
    const approved = await submitConsent(start, wrong, { code: TEST_APPROVAL_CODE });
    expect(approved.status).toBe(302);
  });

  it("sends the user back with access_denied on Deny", async () => {
    const { start, form } = await begin();
    const denied = await submitConsent(start, form, { decision: "deny" });
    expect(denied.status).toBe(302);
    const location = new URL(denied.response.headers.get("Location")!);
    expect(location.searchParams.get("error")).toBe("access_denied");
    expect(location.searchParams.get("state")).toBe(start.state);
  });

  it("escapes a malicious client name on the consent page", async () => {
    const evil = `<script>alert(1)</script>"><img src=x onerror=alert(2)>'\u202Egnp.exe`;
    const { start, form } = await begin(evil);
    expect(form.status).toBe(200);
    expect(form.html).not.toContain("<script>alert");
    expect(form.html).not.toContain("<img");
    expect(form.html).not.toContain("onerror=alert");
    expect(form.html).not.toContain("\u202E");
    expect(form.html).toContain("&lt;script&gt;alert(1)&lt;/script&gt;&quot;&gt;&lt;img src&#61;x onerror&#61;alert(2)&gt;&#39;");
    // The page has no scripts of its own at all.
    expect(form.html).not.toMatch(/<script/i);

    // The page shown after a wrong code escapes it too.
    const wrong = await submitConsent(start, form, { code: "NOPE" });
    expect(wrong.html).not.toContain("<script>alert");
    expect(wrong.html).toContain("&lt;script&gt;");
  });

  it("shortens a very long client name", async () => {
    const { form } = await begin("A".repeat(5000));
    expect(form.html).not.toContain("A".repeat(81));
    expect(form.html).toContain(`${"A".repeat(79)}\u2026`);
  });

  it("shows the verified domain of a client with a metadata document (CIMD)", async () => {
    const clientId = "https://claude.example.ai/oauth/mcp-client-metadata.json";
    const redirect = "https://claude.example.ai/api/mcp/auth_callback";
    const document = {
      client_id: clientId,
      client_name: "Claude",
      redirect_uris: [redirect],
      token_endpoint_auth_method: "none",
      grant_types: ["authorization_code", "refresh_token"],
      response_types: ["code"],
    };
    // The Worker shares this isolate, so its outbound fetch of the document can be stubbed here.
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = input instanceof Request ? input.url : String(input);
      if (url !== clientId) throw new Error(`unexpected fetch of ${url}`);
      return new Response(JSON.stringify(document), {
        headers: { "Content-Type": "application/json", "Cache-Control": "no-store" },
      });
    });
    try {
      const start = await startAuthorization(clientId, redirect);
      const form = await openConsent(start);
      expect(form.status).toBe(200);
      expect(form.html).toContain('Published by <span class="who">claude.example.ai</span>');
      expect(form.html).not.toContain("not verified");
      const approved = await submitConsent(start, form, { code: TEST_APPROVAL_CODE });
      expect(approved.status).toBe(302);
      expect(approved.response.headers.get("Location")!.startsWith(`${redirect}?`)).toBe(true);
    } finally {
      fetchSpy.mockRestore();
    }
  });

  it("warns when access goes to a local app", async () => {
    const clientId = await registerClient("Local", "http://127.0.0.1:33418/callback");
    const form = await openConsent(await startAuthorization(clientId, "http://127.0.0.1:33418/callback"));
    expect(form.status).toBe(200);
    expect(form.html).toContain("an app on a computer");
    expect(form.response.headers.get("Content-Security-Policy")).toContain("form-action 'self' http://127.0.0.1:33418");
  });
});
