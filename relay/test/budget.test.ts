import { runInDurableObject } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { RATE_LIMITS, rateKey, type RelayHub } from "../src/relay-hub";
import {
  FakePc,
  authorize,
  call,
  hubStub,
  mcp,
  register,
  registerClient,
  resetRelay,
  startAuthorization,
} from "./helpers";

/**
 * Speed budgets on the largest plausible load. The clock inside workerd advances with I/O, and
 * every forwarded request is I/O (KV token lookup, Durable Object call, two WebSocket frames), so
 * the measured time is the real wall time of the loop.
 */
describe("budgets", () => {
  const open: FakePc[] = [];
  beforeEach(resetRelay);
  afterEach(() => {
    for (const pc of open.splice(0)) pc.close();
  });

  it("forwards 1,000 sequential requests through the PC link in under 10 s", async () => {
    const { access_token } = await authorize();
    const pc = await FakePc.connect();
    open.push(pc);
    pc.respond = (request) => ({ content: [{ type: "text", text: `ok ${String(request.id)}` }] });

    const total = 1000;
    const started = Date.now();
    for (let i = 0; i < total; i++) {
      const response = await mcp(access_token, {
        jsonrpc: "2.0",
        id: i,
        method: "tools/call",
        params: { name: "now_playing", arguments: {} },
      });
      const body = (await response.json()) as { id: number; result: { content: Array<{ text: string }> } };
      if (body.id !== i || body.result.content[0]!.text !== `ok ${i}`) throw new Error(`wrong answer for ${i}`);
    }
    const elapsed = Date.now() - started;
    console.log(`1,000 forwarded requests: ${elapsed} ms (${(elapsed / total).toFixed(2)} ms each)`);
    expect(pc.frames.filter((frame) => frame.type === "rpc")).toHaveLength(total);
    expect(elapsed).toBeLessThan(10_000);
  });

  it("refuses a flood of 1,000 sign-in and 1,000 registration requests in under 10 s, storing at most the limits", async () => {
    const start = await startAuthorization(await registerClient());
    const total = 1000;
    let consentPages = 0;
    let registrations = 1;
    const started = Date.now();
    for (let i = 0; i < total; i++) {
      const page = await call(start.url);
      if (page.status === 200) consentPages++;
      else if (page.status !== 429) throw new Error(`unexpected /authorize status ${page.status}`);
      await page.body?.cancel();
      const registered = await register({ client_name: `Flood ${i}` });
      if (registered.status === 201) registrations++;
      else if (registered.status !== 429) throw new Error(`unexpected /register status ${registered.status}`);
      await registered.body?.cancel();
    }
    const elapsed = Date.now() - started;
    console.log(`2,000 flood requests: ${elapsed} ms (${(elapsed / (2 * total)).toFixed(2)} ms each)`);

    expect(consentPages).toBe(RATE_LIMITS.authorize.perWindow);
    expect(registrations).toBe(RATE_LIMITS.register.perWindow);
    // KV holds only what the limits admitted; the refused requests wrote nothing anywhere.
    expect((await env.OAUTH_KV.list({ prefix: "transaction:" })).keys).toHaveLength(RATE_LIMITS.authorize.perWindow);
    expect((await env.OAUTH_KV.list({ prefix: "client:" })).keys).toHaveLength(RATE_LIMITS.register.perWindow);
    const counted = await runInDurableObject(hubStub(), (_: RelayHub, state) => [
      state.storage.kv.get<{ today: number }>(rateKey("authorize"))!.today,
      state.storage.kv.get<{ today: number }>(rateKey("register"))!.today,
    ]);
    expect(counted).toEqual([RATE_LIMITS.authorize.perWindow, RATE_LIMITS.register.perWindow]);
    expect(elapsed).toBeLessThan(10_000);
  });
});
