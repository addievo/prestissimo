import { runInDurableObject } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type { RelayHub } from "../src/relay-hub";
import { TEST_RELAY_SECRET, TEST_RPC_TIMEOUT_MS } from "./constants";
import { FakePc, authorize, call, mcp, relayAuth, resetRelay } from "./helpers";

/** docs/remote-mcp.md, "PC link: GET /relay/connect (WebSocket)". */
describe("PC link", () => {
  const open: FakePc[] = [];
  beforeEach(resetRelay);
  afterEach(() => {
    for (const pc of open.splice(0)) pc.close();
  });

  async function link(secret?: string): Promise<FakePc> {
    const pc = await FakePc.connect(secret);
    open.push(pc);
    return pc;
  }

  it("refuses a link without the relay secret, before the upgrade", async () => {
    const none = await call("/relay/connect", { headers: { Upgrade: "websocket" } });
    expect(none.status).toBe(401);
    expect(none.webSocket).toBeNull();
    expect(none.headers.get("WWW-Authenticate")).toMatch(/^Bearer/);

    const wrong = await call("/relay/connect", {
      headers: { Upgrade: "websocket", ...relayAuth(`${TEST_RELAY_SECRET}x`) },
    });
    expect(wrong.status).toBe(401);
    expect(wrong.webSocket).toBeNull();

    const basic = await call("/relay/connect", {
      headers: { Upgrade: "websocket", Authorization: `Basic ${btoa(`pc:${TEST_RELAY_SECRET}`)}` },
    });
    expect(basic.status).toBe(401);

    // The secret in the query string is not accepted either.
    const query = await call(`/relay/connect?secret=${TEST_RELAY_SECRET}`, { headers: { Upgrade: "websocket" } });
    expect(query.status).toBe(401);
  });

  it("accepts a link with the relay secret", async () => {
    const pc = await link();
    expect(pc.ws.readyState).toBe(WebSocket.READY_STATE_OPEN);
    const status = await call("/relay/status", { headers: relayAuth() });
    expect(await status.json()).toEqual({ linked: true, grants: 0 });
  });

  it("asks for an upgrade when the secret is right but the request is plain HTTP", async () => {
    const response = await call("/relay/connect", { headers: relayAuth() });
    expect(response.status).toBe(426);
  });

  it("answers the keepalive ping with a pong", async () => {
    const pc = await link();
    pc.ws.send('{"type":"ping"}');
    await pc.waitForFrame((frame) => frame.type === "pong");
    // The runtime's auto-response answered it, so an idle link never wakes the Durable Object.
    const answeredByRuntime = await runInDurableObject(env.RELAY.getByName("main"), (_: RelayHub, state) =>
      state.getWebSockets().some((ws) => state.getWebSocketAutoResponseTimestamp(ws) !== null),
    );
    expect(answeredByRuntime).toBe(true);
    // Not byte for byte the auto-response pattern: the Durable Object answers it itself.
    pc.ws.send('{ "type": "ping" }');
    await pc.waitForFrame((frame) => frame.type === "pong" && pc.frames.filter((f) => f.type === "pong").length === 2);
  });

  it("replaces the old link with a new one, closing it with code 4000", async () => {
    const { access_token } = await authorize();
    const first = await link();
    first.answering = false;

    // A request is in flight on the first link when the second one arrives.
    const started = Date.now();
    const inFlight = mcp(access_token, { jsonrpc: "2.0", id: 1, method: "tools/list" });
    await first.waitForFrame((frame) => frame.type === "rpc");
    const second = await link();
    const closed = await first.closed;
    expect(closed.code).toBe(4000);
    expect(second.ws.readyState).toBe(WebSocket.READY_STATE_OPEN);

    // It fails at once with -32001, without waiting out the answer timeout.
    expect(await (await inFlight).json()).toEqual({
      jsonrpc: "2.0",
      id: 1,
      error: { code: -32001, message: "your PC did not answer in time" },
    });
    expect(Date.now() - started).toBeLessThan(TEST_RPC_TIMEOUT_MS);

    // Later requests go to the new link only.
    const next = await mcp(access_token, { jsonrpc: "2.0", id: 2, method: "tools/list" });
    expect(await next.json()).toEqual({ jsonrpc: "2.0", id: 2, result: { method: "tools/list", params: null } });
    expect(first.frames.filter((frame) => frame.type === "rpc")).toHaveLength(1);
    const seconds = second.frames.filter((frame) => frame.type === "rpc");
    expect(seconds).toHaveLength(1);
    expect(seconds[0]!.message).toMatchObject({ id: 2 });

    const status = await call("/relay/status", { headers: relayAuth() });
    expect(((await status.json()) as { linked: boolean }).linked).toBe(true);
  });

  it("reports no link once the PC disconnects", async () => {
    const pc = await link();
    pc.close();
    await pc.closed;
    // The close reaches the Durable Object asynchronously.
    const deadline = Date.now() + 2000;
    let linked = true;
    while (linked && Date.now() < deadline) {
      const status = await call("/relay/status", { headers: relayAuth() });
      linked = ((await status.json()) as { linked: boolean }).linked;
    }
    expect(linked).toBe(false);
  });
});
