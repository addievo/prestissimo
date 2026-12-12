import type { OAuthHelpers } from "@cloudflare/workers-oauth-provider";
import { OWNER } from "./authorize";
import { hub, type RelayEnv } from "./env";
import { MIN_RELAY_SECRET_LENGTH, bearerToken, secretMatches } from "./security";

/**
 * The routes for the PC, all authenticated with `Authorization: Bearer <RELAY_SECRET>`:
 * `GET /relay/connect` (the WebSocket link), `GET /relay/status` and `POST /relay/revoke-all`.
 */

const JSON_HEADERS = { "Content-Type": "application/json", "Cache-Control": "no-store" };

function json(status: number, value: unknown, headers: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(value), { status, headers: { ...JSON_HEADERS, ...headers } });
}

/** Null when the request carries RELAY_SECRET; otherwise the refusal to send. */
export async function refuseUnlessRelaySecret(request: Request, env: RelayEnv): Promise<Response | null> {
  const secret = env.RELAY_SECRET ?? "";
  if (secret.length < MIN_RELAY_SECRET_LENGTH) {
    return json(503, { error: "relay_not_configured" });
  }
  const presented = bearerToken(request.headers.get("Authorization"));
  if (presented === null || !(await secretMatches(presented, secret))) {
    return json(401, { error: "unauthorized" }, { "WWW-Authenticate": 'Bearer realm="prestissimo-relay"' });
  }
  return null;
}

/** `GET /relay/connect`: the PC's WebSocket. Refused with 401 before the upgrade without the secret. */
export async function handleConnect(request: Request, env: RelayEnv): Promise<Response> {
  if (request.method !== "GET") return new Response(null, { status: 405, headers: { Allow: "GET" } });
  const refusal = await refuseUnlessRelaySecret(request, env);
  if (refusal) return refusal;
  if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
    return new Response("expected a WebSocket upgrade", { status: 426, headers: { Upgrade: "websocket" } });
  }
  // The Durable Object gets a bare upgrade request: the secret goes no further than this check.
  return hub(env).fetch(new Request("https://relay.internal/connect", { headers: { Upgrade: "websocket" } }));
}

/** `GET /relay/status`: `{"linked": bool, "grants": number}`. */
export async function handleStatus(request: Request, env: RelayEnv, oauth: OAuthHelpers): Promise<Response> {
  if (request.method !== "GET") return new Response(null, { status: 405, headers: { Allow: "GET" } });
  const refusal = await refuseUnlessRelaySecret(request, env);
  if (refusal) return refusal;
  const [linked, grants] = await Promise.all([hub(env).linked(), grantIds(oauth)]);
  return json(200, { linked, grants: grants.length });
}

/** `POST /relay/revoke-all`: revokes every OAuth grant (and its tokens); `{"revoked": number}`. */
export async function handleRevokeAll(request: Request, env: RelayEnv, oauth: OAuthHelpers): Promise<Response> {
  if (request.method !== "POST") return new Response(null, { status: 405, headers: { Allow: "POST" } });
  const refusal = await refuseUnlessRelaySecret(request, env);
  if (refusal) return refusal;
  // Collect first, then revoke, so deleting does not shift the listing under its cursor.
  const ids = await grantIds(oauth);
  for (const id of ids) await oauth.revokeGrant(id, OWNER);
  return json(200, { revoked: ids.length });
}

async function grantIds(oauth: OAuthHelpers): Promise<string[]> {
  const ids: string[] = [];
  let cursor: string | undefined;
  do {
    const page = await oauth.listUserGrants(OWNER, { limit: 1000, ...(cursor ? { cursor } : {}) });
    for (const grant of page.items) ids.push(grant.id);
    cursor = page.cursor;
  } while (cursor);
  return ids;
}
