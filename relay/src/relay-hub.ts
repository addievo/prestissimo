import { DurableObject } from "cloudflare:workers";
import type { RelayEnv } from "./env";
import { isWellFormedApprovalCode, normalizeApprovalCode, timingSafeEqualStrings } from "./security";

/** Keepalive frames of the PC link (docs/remote-mcp.md, "PC link"). */
export const PING_FRAME = '{"type":"ping"}';
export const PONG_FRAME = '{"type":"pong"}';

/** WebSocket close code for a link replaced by a newer one. */
export const CLOSE_REPLACED = 4000;

/** How long a forwarded request waits for the PC's answer. */
export const RPC_TIMEOUT_MS = 15_000;

/**
 * The PC answer timeout for a configured `RPC_TIMEOUT_MS` binding (test-only): a positive number
 * of milliseconds up to 15 s shortens the wait; anything else, or nothing, gives the real 15 s.
 */
export function rpcTimeoutMs(configured: string | undefined): number {
  const value = Number(configured);
  return Number.isFinite(value) && value > 0 && value <= RPC_TIMEOUT_MS ? value : RPC_TIMEOUT_MS;
}

/** Approval-code lockout: this many wrong codes within the window lock the form for LOCK_MS. */
export const MAX_WRONG_CODES = 5;
export const WRONG_CODE_WINDOW_MS = 10 * 60_000;
export const LOCK_MS = 10 * 60_000;

/**
 * Anonymous OAuth traffic that can write to KV: every `/authorize` request may store a consent
 * transaction and every `/register` a client. The free plan allows 1,000 KV writes a day, and an
 * existing connection needs some of them to refresh its token (two an hour), so strangers must
 * not be able to use them up. Worst case these limits leave 250 writes a day to anonymous traffic.
 */
export type RateBucket = "authorize" | "register";

export interface RateLimit {
  /** Admitted within any RATE_WINDOW_MS. */
  perWindow: number;
  /** Admitted within one UTC day, the period of Cloudflare's daily quotas. */
  perDay: number;
}

export const RATE_LIMITS: Readonly<Record<RateBucket, RateLimit>> = {
  authorize: { perWindow: 30, perDay: 200 },
  register: { perWindow: 10, perDay: 50 },
};
export const RATE_WINDOW_MS = 10 * 60_000;
const DAY_MS = 24 * 60 * 60_000;

/** Storage key of a bucket's state (exported for tests that age or clear it). */
export function rateKey(bucket: RateBucket): string {
  return `rate:${bucket}`;
}

export type Admission = { allowed: true } | { allowed: false; retryAfterSeconds: number };

interface RateState {
  /** Times (ms) of admitted requests inside the current window. */
  recent: number[];
  /** The UTC day (days since the epoch) that `today` counts. */
  day: number;
  /** Requests admitted on that day. */
  today: number;
}

/** What forwarding one JSON-RPC message to the PC came to. */
export type ForwardResult =
  /** A notification was handed to the PC (it answers nothing). */
  | { kind: "sent" }
  /** The PC's JSON-RPC response, as JSON text. */
  | { kind: "result"; message: string }
  /** No PC is linked. */
  | { kind: "no_pc" }
  /** The PC did not answer in time, or its link dropped before it answered. */
  | { kind: "timeout" }
  /** The PC answered with something that is not a JSON-RPC message object. */
  | { kind: "bad_reply" };

/** The verdict on an approval code typed on the consent page. */
export type CodeCheck =
  | { kind: "ok" }
  | { kind: "empty" }
  | { kind: "wrong"; triesLeft: number }
  | { kind: "locked"; retryAfterSeconds: number }
  | { kind: "not_configured" };

export interface LockStatus {
  locked: boolean;
  retryAfterSeconds: number;
}

interface LinkAttachment {
  /** Random id of this link, so answers and drops are matched to the link a request went out on. */
  link: string;
  since: number;
}

interface Pending {
  link: string;
  resolve: (result: ForwardResult) => void;
  timer: ReturnType<typeof setTimeout>;
}

interface LockoutState {
  /** Times (ms) of wrong codes inside the current window. */
  wrong: number[];
  /** Until when (ms) the form is locked; 0 when it is not. */
  lockedUntil: number;
}

const LOCKOUT_KEY = "lockout";

/**
 * The one Durable Object of a deployment. It holds the PC's WebSocket link (hibernation API, so an
 * idle link costs nothing: pings are answered by the runtime's auto-response without waking it),
 * forwards JSON-RPC messages to the PC and matches the answers by envelope id, and keeps the
 * approval-code lockout state and the sign-in rate limits in its SQLite-backed storage.
 */
export class RelayHub extends DurableObject<RelayEnv> {
  /** Requests waiting for the PC. Empty whenever the object can hibernate. */
  private readonly pending = new Map<string, Pending>();

  constructor(ctx: DurableObjectState, env: RelayEnv) {
    super(ctx, env);
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair(PING_FRAME, PONG_FRAME));
  }

  /** Accepts the PC's link (the Worker has already checked RELAY_SECRET), replacing any older one. */
  override async fetch(request: Request): Promise<Response> {
    if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
      return new Response("expected a WebSocket upgrade", { status: 426 });
    }
    for (const old of this.ctx.getWebSockets()) {
      this.dropLink(old);
      try {
        old.close(CLOSE_REPLACED, "replaced by a newer link");
      } catch {
        // Already closing.
      }
    }
    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server);
    const attachment: LinkAttachment = { link: crypto.randomUUID(), since: Date.now() };
    server.serializeAttachment(attachment);
    return new Response(null, { status: 101, webSocket: client });
  }

  /**
   * Sends one JSON-RPC message to the PC. A request (`expectsReply`) waits for the PC's answer for
   * at most 15 s; a notification returns as soon as it is sent.
   */
  async forward(message: unknown, expectsReply: boolean): Promise<ForwardResult> {
    const ws = this.currentLink();
    if (!ws) return { kind: "no_pc" };
    const id = crypto.randomUUID();
    const frame = JSON.stringify({ type: "rpc", id, message });
    if (!expectsReply) {
      try {
        ws.send(frame);
      } catch {
        return { kind: "no_pc" };
      }
      return { kind: "sent" };
    }
    const link = linkOf(ws);
    return new Promise<ForwardResult>((resolve) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        resolve({ kind: "timeout" });
      }, this.timeoutMs());
      this.pending.set(id, { link, resolve, timer });
      try {
        ws.send(frame);
      } catch {
        clearTimeout(timer);
        this.pending.delete(id);
        resolve({ kind: "no_pc" });
      }
    });
  }

  /** Whether a PC is linked right now. */
  async linked(): Promise<boolean> {
    return this.currentLink() !== null;
  }

  override async webSocketMessage(ws: WebSocket, data: string | ArrayBuffer): Promise<void> {
    if (typeof data !== "string") return; // The contract uses text frames only.
    let frame: unknown;
    try {
      frame = JSON.parse(data);
    } catch {
      return;
    }
    if (!isObject(frame)) return;
    if (frame.type === "ping") {
      // A ping the auto-response did not match byte for byte (other spacing, say).
      ws.send(PONG_FRAME);
      return;
    }
    if (frame.type !== "rpc_result" || typeof frame.id !== "string") return;
    const waiting = this.pending.get(frame.id);
    if (!waiting || waiting.link !== linkOf(ws)) return; // Late, unknown or from another link.
    this.pending.delete(frame.id);
    clearTimeout(waiting.timer);
    if (!isObject(frame.message)) {
      waiting.resolve({ kind: "bad_reply" });
      return;
    }
    waiting.resolve({ kind: "result", message: JSON.stringify(frame.message) });
  }

  override async webSocketClose(ws: WebSocket, code: number): Promise<void> {
    this.dropLink(ws);
    try {
      // 1005 and 1006 are reserved and cannot be sent back.
      ws.close(code === 1005 || code === 1006 ? 1000 : code, "closed");
    } catch {
      // The runtime already completed the close handshake.
    }
  }

  override async webSocketError(ws: WebSocket): Promise<void> {
    this.dropLink(ws);
  }

  /**
   * Checks an approval code against APPROVAL_CODE and keeps the lockout state. Runs without
   * awaiting anything, so concurrent attempts are counted one at a time.
   */
  async checkApprovalCode(input: string): Promise<CodeCheck> {
    const now = Date.now();
    const state = this.lockout(now);
    if (state.lockedUntil > now) {
      return { kind: "locked", retryAfterSeconds: secondsUntil(state.lockedUntil, now) };
    }
    const expected = normalizeApprovalCode(this.env.APPROVAL_CODE ?? "");
    if (!isWellFormedApprovalCode(expected)) return { kind: "not_configured" };
    const given = normalizeApprovalCode(input);
    if (given === "") return { kind: "empty" };
    if (timingSafeEqualStrings(given, expected)) {
      this.ctx.storage.kv.delete(LOCKOUT_KEY);
      return { kind: "ok" };
    }
    state.wrong.push(now);
    if (state.wrong.length >= MAX_WRONG_CODES) {
      state.wrong = [];
      state.lockedUntil = now + LOCK_MS;
    }
    this.ctx.storage.kv.put(LOCKOUT_KEY, state);
    if (state.lockedUntil > now) {
      return { kind: "locked", retryAfterSeconds: secondsUntil(state.lockedUntil, now) };
    }
    return { kind: "wrong", triesLeft: MAX_WRONG_CODES - state.wrong.length };
  }

  /**
   * Admits one anonymous OAuth request of `bucket`, or refuses it while the bucket is over its
   * limit. The state lives in storage, not memory, because the object hibernates (and forgets its
   * memory) after a few idle seconds, so a slow trickle would never trip an in-memory limit. Only
   * an admitted request writes (one row), so refusals cost no storage writes. Like the lockout it
   * runs without awaiting anything, so concurrent requests are counted one at a time.
   */
  async admit(bucket: RateBucket): Promise<Admission> {
    const limit = RATE_LIMITS[bucket];
    const now = Date.now();
    const day = Math.floor(now / DAY_MS);
    const stored = this.ctx.storage.kv.get<RateState>(rateKey(bucket));
    const today = stored?.day === day ? stored.today : 0;
    if (today >= limit.perDay) {
      return { allowed: false, retryAfterSeconds: secondsUntil((day + 1) * DAY_MS, now) };
    }
    const recent = (stored?.recent ?? []).filter((at) => at <= now && now - at < RATE_WINDOW_MS);
    if (recent.length >= limit.perWindow) {
      return { allowed: false, retryAfterSeconds: secondsUntil(Math.min(...recent) + RATE_WINDOW_MS, now) };
    }
    recent.push(now);
    const next: RateState = { recent, day, today: today + 1 };
    this.ctx.storage.kv.put(rateKey(bucket), next);
    return { allowed: true };
  }

  /** Whether the consent form is locked after too many wrong codes. */
  async lockStatus(): Promise<LockStatus> {
    const now = Date.now();
    const state = this.lockout(now);
    return state.lockedUntil > now
      ? { locked: true, retryAfterSeconds: secondsUntil(state.lockedUntil, now) }
      : { locked: false, retryAfterSeconds: 0 };
  }

  /** The lockout state with expired entries dropped. */
  private lockout(now: number): LockoutState {
    const stored = this.ctx.storage.kv.get<LockoutState>(LOCKOUT_KEY);
    const state: LockoutState = {
      wrong: (stored?.wrong ?? []).filter((at) => now - at < WRONG_CODE_WINDOW_MS),
      lockedUntil: stored?.lockedUntil ?? 0,
    };
    if (state.lockedUntil <= now) state.lockedUntil = 0;
    return state;
  }

  /** The open link, the newest if (briefly) there are two. */
  private currentLink(): WebSocket | null {
    let best: WebSocket | null = null;
    let bestSince = -1;
    for (const ws of this.ctx.getWebSockets()) {
      if (ws.readyState !== WebSocket.READY_STATE_OPEN) continue;
      const since = attachmentOf(ws)?.since ?? 0;
      if (since > bestSince) {
        best = ws;
        bestSince = since;
      }
    }
    return best;
  }

  /** Fails at once every request still waiting on a link that is going away. */
  private dropLink(ws: WebSocket): void {
    const link = linkOf(ws);
    for (const [id, waiting] of this.pending) {
      if (waiting.link !== link) continue;
      this.pending.delete(id);
      clearTimeout(waiting.timer);
      waiting.resolve({ kind: "timeout" });
    }
  }

  private timeoutMs(): number {
    return rpcTimeoutMs(this.env.RPC_TIMEOUT_MS);
  }
}

function attachmentOf(ws: WebSocket): LinkAttachment | null {
  const value: unknown = ws.deserializeAttachment();
  return isObject(value) && typeof value.link === "string" && typeof value.since === "number"
    ? { link: value.link, since: value.since }
    : null;
}

function linkOf(ws: WebSocket): string {
  return attachmentOf(ws)?.link ?? "";
}

function secondsUntil(until: number, now: number): number {
  return Math.max(1, Math.ceil((until - now) / 1000));
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
