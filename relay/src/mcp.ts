import { hub, type RelayEnv } from "./env";
import type { ForwardResult } from "./relay-hub";

/** Largest accepted `POST /mcp` body: 256 KB. */
export const MAX_MCP_BODY_BYTES = 256 * 1024;

export const ERROR_NOT_RUNNING = -32002;
export const ERROR_NO_ANSWER = -32001;
export const MESSAGE_NOT_RUNNING = "prestissimo is not running on your PC";
export const MESSAGE_NO_ANSWER = "your PC did not answer in time";
export const ERROR_RELAY_FAILED = -32603;
export const MESSAGE_RELAY_FAILED = "the relay hit a temporary error, try again";

type JsonRpcId = string | number;

const JSON_HEADERS = {
  "Content-Type": "application/json",
  "Cache-Control": "no-store",
};

/**
 * `/mcp`, reached only with a valid OAuth access token (the OAuth provider checks it first).
 * MCP Streamable HTTP without sessions or server-initiated streams: each POST carries one JSON-RPC
 * message, which goes to the PC; a request gets the PC's response as `application/json`.
 */
export const mcpHandler = {
  async fetch(request: Request, env: RelayEnv): Promise<Response> {
    if (request.method !== "POST") {
      return new Response(null, { status: 405, headers: { Allow: "POST" } });
    }
    const body = await readBodyLimited(request, MAX_MCP_BODY_BYTES);
    if (body === TOO_LARGE) {
      return new Response("request body is larger than 256 KB", {
        status: 413,
        headers: { "Content-Type": "text/plain; charset=utf-8" },
      });
    }
    let message: unknown;
    try {
      message = body === NOT_UTF8 ? undefined : JSON.parse(body);
    } catch {
      message = undefined;
    }
    if (message === undefined) return rpcError(null, -32700, "Parse error", 400);
    if (!isObject(message) || message.jsonrpc !== "2.0") {
      return rpcError(validId(message) ?? null, -32600, "Invalid Request", 400);
    }

    if (typeof message.method !== "string") {
      // A JSON-RPC response from the client. The PC never sends requests to the client, so
      // there is nothing waiting for it; accept it as the transport requires.
      if ("id" in message && ("result" in message || "error" in message)) {
        return new Response(null, { status: 202 });
      }
      return rpcError(validId(message) ?? null, -32600, "Invalid Request", 400);
    }

    if (!("id" in message)) {
      // A notification: handed to the PC when one is linked, answered 202 either way (the PC
      // keeps no session state a lost notification could break), even when the Durable Object
      // call fails.
      try {
        await hub(env).forward(message, false);
      } catch {
        // Lost, like a notification sent while no PC is linked.
      }
      return new Response(null, { status: 202 });
    }

    const id = validId(message);
    if (id === undefined) return rpcError(null, -32600, "Invalid Request", 400);
    let result: ForwardResult;
    try {
      result = await hub(env).forward(message, true);
    } catch {
      // The Durable Object call failed (it restarted after a redeploy, was overloaded, or hit a
      // transient internal error). Not retried, since the PC may already have run the tool call,
      // and the exception text is never passed on: the client gets a fixed JSON-RPC error.
      return rpcError(id, ERROR_RELAY_FAILED, MESSAGE_RELAY_FAILED, 200);
    }
    switch (result.kind) {
      case "result":
        return new Response(result.message, { status: 200, headers: JSON_HEADERS });
      case "no_pc":
        return rpcError(id, ERROR_NOT_RUNNING, MESSAGE_NOT_RUNNING, 200);
      case "timeout":
      case "sent":
        return rpcError(id, ERROR_NO_ANSWER, MESSAGE_NO_ANSWER, 200);
      case "bad_reply":
        return rpcError(id, -32603, "your PC sent an answer the relay could not read", 200);
    }
  },
};

function rpcError(id: JsonRpcId | null, code: number, message: string, status: number): Response {
  return new Response(JSON.stringify({ jsonrpc: "2.0", id, error: { code, message } }), {
    status,
    headers: JSON_HEADERS,
  });
}

/** A JSON-RPC id the relay accepts (MCP forbids null ids), or undefined. */
function validId(message: unknown): JsonRpcId | undefined {
  if (!isObject(message)) return undefined;
  const id = message.id;
  if (typeof id === "string") return id;
  if (typeof id === "number" && Number.isFinite(id)) return id;
  return undefined;
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export const TOO_LARGE: unique symbol = Symbol("too large");
export const NOT_UTF8: unique symbol = Symbol("not UTF-8");

/**
 * Reads a request body as UTF-8 text, giving up as soon as it passes `limit` bytes (a declared
 * Content-Length over the limit is refused without reading anything).
 */
export async function readBodyLimited(
  request: Request,
  limit: number,
): Promise<string | typeof TOO_LARGE | typeof NOT_UTF8> {
  const declared = request.headers.get("Content-Length");
  if (declared !== null && Number(declared) > limit) {
    await request.body?.cancel();
    return TOO_LARGE;
  }
  if (!request.body) return "";
  const reader = request.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    total += value.byteLength;
    if (total > limit) {
      await reader.cancel();
      return TOO_LARGE;
    }
    chunks.push(value);
  }
  const bytes = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  try {
    return new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(bytes);
  } catch {
    return NOT_UTF8;
  }
}
