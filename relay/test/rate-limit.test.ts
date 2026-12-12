import { evictDurableObject, runInDurableObject } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { RATE_LIMITS, rateKey, type RateBucket, type RelayHub } from "../src/relay-hub";
import { TEST_APPROVAL_CODE } from "./constants";
import {
  FakePc,
  authorize,
  call,
  hubStub,
  mcp,
  openConsent,
  register,
  registerClient,
  resetRelay,
  startAuthorization,
  submitConsent,
  type Tokens,
} from "./helpers";

interface RateState {
  recent: number[];
  day: number;
  today: number;
}

const DAY_MS = 24 * 60 * 60_000;

/** Anonymous /authorize and /register traffic must not use up the daily KV writes. */
describe("sign-in rate limits", () => {
  const open: FakePc[] = [];
  beforeEach(resetRelay);
  afterEach(() => {
    for (const pc of open.splice(0)) pc.close();
  });

  async function kvCount(prefix: string): Promise<number> {
    let count = 0;
    let cursor: string | undefined;
    do {
      const page = await env.OAUTH_KV.list({ prefix, ...(cursor ? { cursor } : {}) });
      count += page.keys.length;
      cursor = page.list_complete ? undefined : page.cursor;
    } while (cursor);
    return count;
  }

  function storedRate(bucket: RateBucket): Promise<RateState | undefined> {
    return runInDurableObject(hubStub(), (_: RelayHub, state) => state.storage.kv.get<RateState>(rateKey(bucket)));
  }

  function setRate(bucket: RateBucket, value: RateState): Promise<void> {
    return runInDurableObject(hubStub(), (_: RelayHub, state) => {
      state.storage.kv.put(rateKey(bucket), value);
    });
  }

  it("admits 30 /authorize requests per 10 minutes and stores nothing for the rest", async () => {
    const limit = RATE_LIMITS.authorize.perWindow;
    expect(limit).toBe(30);
    const start = await startAuthorization(await registerClient());
    const form = await openConsent(start);
    expect(form.status).toBe(200);
    for (let i = 1; i < limit; i++) expect((await call(start.url)).status).toBe(200);
    expect(await kvCount("transaction:")).toBe(limit);

    const refused = await call(start.url);
    expect(refused.status).toBe(429);
    const retryAfter = Number(refused.headers.get("Retry-After"));
    expect(retryAfter).toBeGreaterThan(0);
    expect(retryAfter).toBeLessThanOrEqual(600);
    expect(await refused.text()).toContain("Too many sign-in requests");
    expect(refused.headers.get("Content-Security-Policy")).toContain("default-src 'none'");
    expect(refused.headers.getSetCookie()).toHaveLength(0);

    // Submitting the form is refused the same way, before its handle is spent.
    const post = await submitConsent(start, form, { code: TEST_APPROVAL_CODE });
    expect(post.status).toBe(429);
    expect(post.response.headers.get("Location")).toBeNull();
    expect(await kvCount("transaction:")).toBe(limit);
    expect((await storedRate("authorize"))!.today).toBe(limit);

    // The limit lives in storage, so it survives the object hibernating.
    await evictDurableObject(hubStub());
    expect((await call(start.url)).status).toBe(429);

    // Once the window has passed, the same form goes through.
    const stored = (await storedRate("authorize"))!;
    await setRate("authorize", { ...stored, recent: stored.recent.map((at) => at - 10 * 60_000) });
    const approved = await submitConsent(start, form, { code: TEST_APPROVAL_CODE });
    expect(approved.status).toBe(302);
    expect(new URL(approved.response.headers.get("Location")!).searchParams.get("code")).toBeTruthy();
  });

  it("admits 10 registrations per 10 minutes", async () => {
    const limit = RATE_LIMITS.register.perWindow;
    expect(limit).toBe(10);
    for (let i = 0; i < limit; i++) expect((await register({ client_name: `Client ${i}` })).status).toBe(201);

    const refused = await call("/register", {
      method: "POST",
      headers: { "Content-Type": "application/json", Origin: "https://app.example.com" },
      body: JSON.stringify({ client_name: "One too many", redirect_uris: ["https://client.example.org/cb"] }),
    });
    expect(refused.status).toBe(429);
    expect(Number(refused.headers.get("Retry-After"))).toBeGreaterThan(0);
    expect(refused.headers.get("Access-Control-Allow-Origin")).toBe("https://app.example.com");
    expect(await refused.json()).toMatchObject({ error: "temporarily_unavailable" });
    expect(await kvCount("client:")).toBe(limit);

    // Only POST registers, so only POST counts: a preflight is still answered.
    const preflight = await call("/register", {
      method: "OPTIONS",
      headers: { Origin: "https://app.example.com", "Access-Control-Request-Method": "POST" },
    });
    expect(preflight.status).toBe(204);
    expect((await storedRate("register"))!.today).toBe(limit);
  });

  it("caps each UTC day until the next UTC midnight", async () => {
    const now = Date.now();
    const today = Math.floor(now / DAY_MS);
    const start = await startAuthorization(await registerClient());

    await setRate("authorize", { recent: [], day: today, today: RATE_LIMITS.authorize.perDay });
    const refused = await call(start.url);
    expect(refused.status).toBe(429);
    const untilMidnight = ((today + 1) * DAY_MS - now) / 1000;
    expect(Math.abs(Number(refused.headers.get("Retry-After")) - untilMidnight)).toBeLessThan(30);

    await setRate("register", { recent: [], day: today, today: RATE_LIMITS.register.perDay });
    expect((await register()).status).toBe(429);

    // Yesterday's count does not carry over.
    await setRate("authorize", { recent: [], day: today - 1, today: RATE_LIMITS.authorize.perDay });
    expect((await call(start.url)).status).toBe(200);
    expect((await storedRate("authorize"))!).toMatchObject({ day: today, today: 1 });
  });

  it("keeps an existing connection working while sign-ins are limited", async () => {
    const tokens = await authorize();
    const pc = await FakePc.connect();
    open.push(pc);

    // A stranger uses up both limits.
    const start = await startAuthorization(tokens.clientId);
    let authorizeStatus = 200;
    for (let i = 0; i < 100 && authorizeStatus !== 429; i++) authorizeStatus = (await call(start.url)).status;
    expect(authorizeStatus).toBe(429);
    let registerStatus = 201;
    for (let i = 0; i < 100 && registerStatus !== 429; i++) registerStatus = (await register()).status;
    expect(registerStatus).toBe(429);

    // The connected app still works, and still refreshes its token.
    const ping = { jsonrpc: "2.0", id: 1, method: "ping" };
    expect(await (await mcp(tokens.access_token, ping)).json()).toMatchObject({ id: 1, result: { method: "ping" } });
    const refreshed = await call("/token", {
      method: "POST",
      headers: { "Content-Type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "refresh_token",
        refresh_token: tokens.refresh_token!,
        client_id: tokens.clientId,
      }).toString(),
    });
    expect(refreshed.status).toBe(200);
    const next = (await refreshed.json()) as Tokens;
    expect(await (await mcp(next.access_token, { ...ping, id: 2 })).json()).toMatchObject({ id: 2 });
  });
});
