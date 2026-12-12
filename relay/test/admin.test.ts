import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { TEST_RELAY_SECRET } from "./constants";
import { FakePc, authorize, call, forgetRateLimits, mcp, relayAuth, resetRelay } from "./helpers";

/** docs/remote-mcp.md, "Admin (Bearer RELAY_SECRET)". */
describe("admin endpoints", () => {
  const open: FakePc[] = [];
  beforeEach(resetRelay);
  afterEach(() => {
    for (const pc of open.splice(0)) pc.close();
  });

  it("refuses status and revoke-all without the relay secret", async () => {
    for (const [path, method] of [
      ["/relay/status", "GET"],
      ["/relay/revoke-all", "POST"],
    ] as const) {
      expect((await call(path, { method })).status).toBe(401);
      expect((await call(path, { method, headers: relayAuth("x".repeat(43)) })).status).toBe(401);
      expect((await call(path, { method, headers: relayAuth(TEST_RELAY_SECRET.slice(0, -1)) })).status).toBe(401);
      // An OAuth access token is not the relay secret.
      const { access_token } = await authorize();
      expect((await call(path, { method, headers: { Authorization: `Bearer ${access_token}` } })).status).toBe(401);
    }
  });

  it("only takes GET for status and POST for revoke-all", async () => {
    expect((await call("/relay/status", { method: "POST", headers: relayAuth() })).status).toBe(405);
    expect((await call("/relay/revoke-all", { method: "GET", headers: relayAuth() })).status).toBe(405);
  });

  it("reports the link and the number of grants", async () => {
    const empty = await call("/relay/status", { headers: relayAuth() });
    expect(empty.status).toBe(200);
    expect(empty.headers.get("Content-Type")).toBe("application/json");
    expect(await empty.json()).toEqual({ linked: false, grants: 0 });

    await authorize("Claude");
    await authorize("Another client");
    open.push(await FakePc.connect());
    const status = await call("/relay/status", { headers: relayAuth() });
    expect(await status.json()).toEqual({ linked: true, grants: 2 });
  });

  it("revokes every grant, after which the old tokens are refused", async () => {
    const first = await authorize("Claude");
    const second = await authorize("Another client");
    open.push(await FakePc.connect());
    const ping = { jsonrpc: "2.0", id: 1, method: "ping" };
    expect((await mcp(first.access_token, ping)).status).toBe(200);

    const revoked = await call("/relay/revoke-all", { method: "POST", headers: relayAuth() });
    expect(revoked.status).toBe(200);
    expect(await revoked.json()).toEqual({ revoked: 2 });

    for (const tokens of [first, second]) {
      expect((await mcp(tokens.access_token, ping)).status).toBe(401);
      const refresh = await call("/token", {
        method: "POST",
        headers: { "Content-Type": "application/x-www-form-urlencoded" },
        body: new URLSearchParams({
          grant_type: "refresh_token",
          refresh_token: tokens.refresh_token!,
          client_id: tokens.clientId,
        }).toString(),
      });
      expect(refresh.status).toBe(400);
    }
    const status = await call("/relay/status", { headers: relayAuth() });
    expect(await status.json()).toEqual({ linked: true, grants: 0 });
    expect(await (await call("/relay/revoke-all", { method: "POST", headers: relayAuth() })).json()).toEqual({ revoked: 0 });
  });

  it("revokes a large number of grants within a time budget", async () => {
    // Far more than one person ever connects; each authorize() is a full OAuth flow, so the
    // sign-in rate limits are cleared between them.
    const count = 40;
    for (let i = 0; i < count; i++) {
      await forgetRateLimits();
      await authorize(`Client ${i}`);
    }
    const started = Date.now();
    const revoked = await call("/relay/revoke-all", { method: "POST", headers: relayAuth() });
    const elapsed = Date.now() - started;
    expect(await revoked.json()).toEqual({ revoked: count });
    expect(elapsed).toBeLessThan(5000);
  });

  it("sends plain-http requests to https, and refuses relay routes over plain http", async () => {
    const redirect = await exportsFetch("http://relay.example.com/authorize?x=1");
    expect(redirect.status).toBe(308);
    expect(redirect.headers.get("Location")).toBe("https://relay.example.com/authorize?x=1");
    const relay = await exportsFetch("http://relay.example.com/relay/status", relayAuth());
    expect(relay.status).toBe(400);
  });
});

async function exportsFetch(url: string, headers: Record<string, string> = {}): Promise<Response> {
  const { exports } = await import("cloudflare:workers");
  return exports.default.fetch(new Request(url, { headers, redirect: "manual" }));
}
