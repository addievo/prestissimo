import { evictDurableObject, runInDurableObject } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type { RelayEnv } from "../src/env";
import { mcpHandler } from "../src/mcp";
import { RPC_TIMEOUT_MS, rpcTimeoutMs, type RelayHub } from "../src/relay-hub";
import { TEST_RPC_TIMEOUT_MS } from "./constants";
import { FakePc, RESOURCE, authorize, call, hubStub, mcp, resetRelay } from "./helpers";

/** docs/remote-mcp.md, "AI client side: POST /mcp (MCP Streamable HTTP)". */
describe("POST /mcp", () => {
  const open: FakePc[] = [];
  let token = "";

  beforeEach(async () => {
    await resetRelay();
    token = (await authorize()).access_token;
  });
  afterEach(() => {
    for (const pc of open.splice(0)) pc.close();
  });

  async function link(): Promise<FakePc> {
    const pc = await FakePc.connect();
    open.push(pc);
    return pc;
  }

  const toolsList = { jsonrpc: "2.0", id: 7, method: "tools/list", params: {} };

  it("forwards a request to the PC in an envelope and returns its response", async () => {
    const pc = await link();
    pc.respond = (request) => ({ tools: [{ name: "now_playing" }], echoed: request.method });

    const response = await mcp(token, toolsList);
    expect(response.status).toBe(200);
    expect(response.headers.get("Content-Type")).toBe("application/json");
    expect(await response.json()).toEqual({
      jsonrpc: "2.0",
      id: 7,
      result: { tools: [{ name: "now_playing" }], echoed: "tools/list" },
    });

    // What the PC saw: {"type":"rpc","id":"<opaque>","message":<the JSON-RPC request>}.
    const frame = pc.frames.find((f) => f.type === "rpc")!;
    expect(Object.keys(frame).sort()).toEqual(["id", "message", "type"]);
    expect(typeof frame.id).toBe("string");
    expect(frame.id!.length).toBeGreaterThan(0);
    expect(frame.message).toEqual(toolsList);
  });

  it("gives each forwarded request its own envelope id", async () => {
    await link();
    for (let i = 0; i < 3; i++) expect((await mcp(token, { ...toolsList, id: i })).status).toBe(200);
    const ids = open[0]!.frames.filter((f) => f.type === "rpc").map((f) => f.id);
    expect(new Set(ids).size).toBe(3);
  });

  it("keeps string request ids as they are", async () => {
    await link();
    const response = await mcp(token, { ...toolsList, id: "abc-1" });
    expect(((await response.json()) as { id: unknown }).id).toBe("abc-1");
  });

  it("answers a notification with 202 and no body, and forwards it", async () => {
    const pc = await link();
    const response = await mcp(token, { jsonrpc: "2.0", method: "notifications/initialized" });
    expect(response.status).toBe(202);
    expect(await response.text()).toBe("");
    const frame = await pc.waitForFrame((f) => f.type === "rpc");
    expect(frame.message).toEqual({ jsonrpc: "2.0", method: "notifications/initialized" });
  });

  it("answers a notification with 202 also when no PC is linked", async () => {
    const response = await mcp(token, { jsonrpc: "2.0", method: "notifications/initialized" });
    expect(response.status).toBe(202);
  });

  it("answers -32002 when no PC is linked", async () => {
    const response = await mcp(token, toolsList);
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({
      jsonrpc: "2.0",
      id: 7,
      error: { code: -32002, message: "prestissimo is not running on your PC" },
    });
  });

  it("answers -32001 when the PC does not answer in time", async () => {
    const pc = await link();
    pc.answering = false;
    const started = Date.now();
    const response = await mcp(token, toolsList);
    const waited = Date.now() - started;
    expect(await response.json()).toEqual({
      jsonrpc: "2.0",
      id: 7,
      error: { code: -32001, message: "your PC did not answer in time" },
    });
    // The test binding shortens the 15 s wait to TEST_RPC_TIMEOUT_MS.
    expect(waited).toBeGreaterThanOrEqual(TEST_RPC_TIMEOUT_MS - 50);
    expect(waited).toBeLessThan(TEST_RPC_TIMEOUT_MS + 3000);

    // A late answer is dropped; the next request still works.
    const frame = pc.frames.find((f) => f.type === "rpc")!;
    pc.ws.send(JSON.stringify({ type: "rpc_result", id: frame.id, message: { jsonrpc: "2.0", id: 7, result: {} } }));
    pc.answering = true;
    expect((await (await mcp(token, { ...toolsList, id: 8 })).json()) as object).toMatchObject({ id: 8 });
  });

  it("waits 15 s for the PC unless the test-only binding shortens it", async () => {
    expect(RPC_TIMEOUT_MS).toBe(15_000);
    expect(rpcTimeoutMs(undefined)).toBe(15_000);
    expect(rpcTimeoutMs("")).toBe(15_000);
    expect(rpcTimeoutMs("abc")).toBe(15_000);
    expect(rpcTimeoutMs("0")).toBe(15_000);
    expect(rpcTimeoutMs("-1000")).toBe(15_000);
    expect(rpcTimeoutMs("Infinity")).toBe(15_000);
    // Never longer than the contract's 15 s.
    expect(rpcTimeoutMs("60000")).toBe(15_000);
    expect(rpcTimeoutMs("15001")).toBe(15_000);
    expect(rpcTimeoutMs("15000")).toBe(15_000);
    expect(rpcTimeoutMs("1000")).toBe(1000);
    // The Durable Object uses it with this run's binding.
    const used = await runInDurableObject(hubStub(), (hub: RelayHub) =>
      (hub as unknown as { timeoutMs(): number }).timeoutMs(),
    );
    expect(used).toBe(TEST_RPC_TIMEOUT_MS);
  });

  it("answers a fixed JSON-RPC error, or 202, when the Durable Object call fails", async () => {
    const failure = "Durable Object reset because its code was updated. secret-detail-1234";
    const failingEnv = {
      RELAY: { getByName: () => ({ forward: () => Promise.reject(new Error(failure)) }) },
    } as unknown as RelayEnv;
    const post = (body: unknown) =>
      mcpHandler.fetch(
        new Request(RESOURCE, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(body),
        }),
        failingEnv,
      );

    const response = await post(toolsList);
    expect(response.status).toBe(200);
    const text = await response.text();
    expect(JSON.parse(text)).toEqual({
      jsonrpc: "2.0",
      id: 7,
      error: { code: -32603, message: "the relay hit a temporary error, try again" },
    });
    expect(text).not.toContain("secret-detail");

    const notification = await post({ jsonrpc: "2.0", method: "notifications/initialized" });
    expect(notification.status).toBe(202);
    expect(await notification.text()).toBe("");
  });

  it("answers -32001 at once when the link drops before the PC answers", async () => {
    const pc = await link();
    pc.answering = false;
    const started = Date.now();
    const pending = mcp(token, toolsList);
    await pc.waitForFrame((f) => f.type === "rpc");
    pc.close();
    const response = await pending;
    expect(((await response.json()) as { error: { code: number } }).error.code).toBe(-32001);
    expect(Date.now() - started).toBeLessThan(TEST_RPC_TIMEOUT_MS);
  });

  it("keeps the link and forwards after the Durable Object hibernates", async () => {
    const pc = await link();
    expect((await mcp(token, toolsList)).status).toBe(200);
    // Tear down the object's memory; the WebSocket hibernates and survives.
    await evictDurableObject(env.RELAY.getByName("main"));
    const response = await mcp(token, { ...toolsList, id: 9 });
    expect(await response.json()).toMatchObject({ id: 9, result: { method: "tools/list" } });
    expect(pc.frames.filter((f) => f.type === "rpc")).toHaveLength(2);
  });

  it("refuses GET and DELETE with 405", async () => {
    for (const method of ["GET", "DELETE"]) {
      const response = await call("/mcp", { method, headers: { Authorization: `Bearer ${token}` } });
      expect(response.status).toBe(405);
      expect(response.headers.get("Allow")).toBe("POST");
    }
  });

  it("refuses a body over 256 KB with 413 and forwards one of exactly 256 KB", async () => {
    const pc = await link();
    const limit = 256 * 1024;
    const shell = JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { pad: "" } });
    const exact = shell.replace('"pad":""', `"pad":"${"x".repeat(limit - shell.length)}"`);
    expect(new TextEncoder().encode(exact).byteLength).toBe(limit);

    const accepted = await mcp(token, exact);
    expect(accepted.status).toBe(200);
    const forwarded = pc.frames.find((f) => f.type === "rpc")!;
    expect(((forwarded.message!.params as { pad: string }).pad).length).toBe(limit - shell.length);

    const over = exact.replace('"pad":"', '"pad":"x');
    const refused = await mcp(token, over);
    expect(refused.status).toBe(413);
    expect(pc.frames.filter((f) => f.type === "rpc")).toHaveLength(1);

    // Also without a Content-Length header (a streamed body).
    const bytes = new TextEncoder().encode(over);
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        for (let at = 0; at < bytes.length; at += 16 * 1024) controller.enqueue(bytes.slice(at, at + 16 * 1024));
        controller.close();
      },
    });
    const streamed = await call("/mcp", {
      method: "POST",
      headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
      body: stream,
    });
    expect(streamed.status).toBe(413);
  });

  it("answers malformed JSON with a parse error and a batch with Invalid Request", async () => {
    await link();
    const garbage = await mcp(token, "{not json");
    expect(garbage.status).toBe(400);
    expect(((await garbage.json()) as { error: { code: number } }).error.code).toBe(-32700);

    const batch = await mcp(token, [toolsList, toolsList]);
    expect(batch.status).toBe(400);
    expect(((await batch.json()) as { error: { code: number } }).error.code).toBe(-32600);

    const noVersion = await mcp(token, { id: 1, method: "tools/list" });
    expect(noVersion.status).toBe(400);
    expect(await noVersion.json()).toMatchObject({ id: 1, error: { code: -32600 } });

    expect(open[0]!.frames.filter((f) => f.type === "rpc")).toHaveLength(0);
  });

  it("requires a bearer token: 401 with WWW-Authenticate naming the resource metadata", async () => {
    await link();
    const response = await mcp(null, toolsList);
    expect(response.status).toBe(401);
    const challenge = response.headers.get("WWW-Authenticate") ?? "";
    expect(challenge).toMatch(/^Bearer /);
    expect(challenge).toContain('resource_metadata="https://relay.example.com/.well-known/oauth-protected-resource/mcp"');

    const bogus = await mcp("owner:nothing:forged", toolsList);
    expect(bogus.status).toBe(401);
    expect(open[0]!.frames.filter((f) => f.type === "rpc")).toHaveLength(0);

    const metadata = await call("/.well-known/oauth-protected-resource/mcp");
    expect(metadata.status).toBe(200);
    expect(await metadata.json()).toMatchObject({
      resource: RESOURCE,
      authorization_servers: ["https://relay.example.com"],
    });
  });

  it("returns a large PC answer (1 MB) quickly", async () => {
    const pc = await link();
    const big = "y".repeat(1024 * 1024);
    pc.respond = () => ({ content: [{ type: "text", text: big }] });
    const started = performance.now();
    const response = await mcp(token, { jsonrpc: "2.0", id: 3, method: "tools/call", params: { name: "queue" } });
    const body = (await response.json()) as { result: { content: Array<{ text: string }> } };
    const elapsed = performance.now() - started;
    expect(body.result.content[0]!.text.length).toBe(big.length);
    expect(elapsed).toBeLessThan(2000);
  });
});
