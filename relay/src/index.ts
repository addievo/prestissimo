import { OAuthProvider, getOAuthApi, type OAuthProviderOptions } from "@cloudflare/workers-oauth-provider";
import { handleConnect, handleRevokeAll, handleStatus } from "./admin";
import { SCOPE, handleAuthorize } from "./authorize";
import { hub, type RelayEnv } from "./env";
import { mcpHandler } from "./mcp";

export { RelayHub } from "./relay-hub";

/**
 * prestissimo relay: claude.ai reaches the prestissimo MCP tools on your PC through this Worker.
 *
 *   claude.ai --HTTPS + OAuth--> this Worker <--WebSocket-- prestissimo-relay on your PC
 *
 * Contract: docs/remote-mcp.md, "Wire contract (v1)". The Worker never logs message bodies,
 * tokens or secrets: nothing in it writes a log line at all.
 */

const ACCESS_TOKEN_TTL_SECONDS = 60 * 60;
const REFRESH_TOKEN_TTL_SECONDS = 30 * 24 * 60 * 60;

/**
 * The OAuth provider for one origin. The relay's public URL is not known when it is built (it is
 * `prestissimo-relay.<your account>.workers.dev`, or a custom domain), and every token is bound to the
 * resource `<origin>/mcp`, so the provider is built for the origin a request arrived on. Only
 * hostnames routed to this Worker by Cloudflare can arrive.
 */
function providerOptions(origin: string): OAuthProviderOptions<RelayEnv> {
  return {
    apiRoute: "/mcp",
    apiHandler: mcpHandler,
    defaultHandler: { fetch: (request, env) => defaultRoutes(request, env as RelayEnv, origin) },
    authorizeEndpoint: "/authorize",
    tokenEndpoint: "/token",
    clientRegistrationEndpoint: "/register",
    accessTokenTTL: ACCESS_TOKEN_TTL_SECONDS,
    refreshTokenTTL: REFRESH_TOKEN_TTL_SECONDS,
    scopesSupported: [SCOPE],
    requiredScopes: [SCOPE],
    resourceMetadata: {
      resource: `${origin}/mcp`,
      authorization_servers: [origin],
      resource_name: "prestissimo",
    },
    // Clients that publish a Client ID Metadata Document (an https client_id) are shown with their
    // verified domain on the consent page; others register dynamically at /register.
    clientIdMetadataDocumentEnabled: true,
    // No last-good copy of each fetched document in KV: /token looks clients up before any
    // credential is checked, so with copies on, anyone could spend a KV write per request by
    // naming fresh document URLs, and the daily KV writes are what refreshing a connection needs.
    // Validated documents are still cached (Cache API) as their Cache-Control allows.
    clientIdMetadataDocumentFallback: false,
    // The library's default logs each error's description; the relay keeps no logs.
    onError: () => undefined,
  };
}

const PROVIDER_CACHE_LIMIT = 8;
const providers = new Map<string, OAuthProvider<RelayEnv>>();

function providerFor(origin: string): OAuthProvider<RelayEnv> {
  let provider = providers.get(origin);
  if (!provider) {
    if (providers.size >= PROVIDER_CACHE_LIMIT) providers.clear();
    provider = new OAuthProvider<RelayEnv>(providerOptions(origin));
    providers.set(origin, provider);
  }
  return provider;
}

/** Routes outside /mcp and the OAuth protocol endpoints (which the provider serves itself). */
async function defaultRoutes(request: Request, env: RelayEnv, origin: string): Promise<Response> {
  const path = new URL(request.url).pathname;
  if (path === "/authorize") return handleAuthorize(request, env);
  if (path === "/" && request.method === "GET") {
    return new Response(
      `prestissimo relay. In claude.ai, add ${origin}/mcp as a custom connector (Settings, Connectors).\n`,
      { headers: { "Content-Type": "text/plain; charset=utf-8", "Cache-Control": "no-store" } },
    );
  }
  return new Response("not found\n", { status: 404, headers: { "Content-Type": "text/plain; charset=utf-8" } });
}

/** `429` for `/register` past its limit, readable by browser-based clients like the library's own errors. */
function registrationLimited(request: Request, retryAfterSeconds: number): Response {
  const headers = new Headers({
    "Content-Type": "application/json",
    "Cache-Control": "no-store",
    "Retry-After": String(retryAfterSeconds),
  });
  const origin = request.headers.get("Origin");
  if (origin) {
    headers.set("Access-Control-Allow-Origin", origin);
    headers.set("Access-Control-Expose-Headers", "Retry-After");
    headers.set("Vary", "Origin");
  }
  const body = {
    error: "temporarily_unavailable",
    error_description: "Too many client registrations. Try again later.",
  };
  return new Response(JSON.stringify(body), { status: 429, headers });
}

function isLoopback(hostname: string): boolean {
  return hostname === "localhost" || hostname === "[::1]" || /^127(?:\.\d{1,3}){3}$/.test(hostname);
}

export default {
  async fetch(request: Request, env: RelayEnv, ctx: ExecutionContext): Promise<Response> {
    const url = new URL(request.url);
    const isRelayRoute = url.pathname.startsWith("/relay/");

    // OAuth 2.1 and the relay secret need https; plain http is only for local development.
    if (url.protocol !== "https:" && !isLoopback(url.hostname)) {
      if (isRelayRoute) return new Response("use https\n", { status: 400 });
      url.protocol = "https:";
      return Response.redirect(url.toString(), 308);
    }

    switch (url.pathname) {
      case "/relay/connect":
        return handleConnect(request, env);
      case "/relay/status":
        return handleStatus(request, env, getOAuthApi(providerOptions(url.origin), env));
      case "/relay/revoke-all":
        return handleRevokeAll(request, env, getOAuthApi(providerOptions(url.origin), env));
      case "/register":
        // Each registration stores a client in KV; see RATE_LIMITS in relay-hub.ts.
        if (request.method === "POST") {
          const admission = await hub(env).admit("register");
          if (!admission.allowed) return registrationLimited(request, admission.retryAfterSeconds);
        }
        break;
    }

    // A copy of env per request: the provider stores its helpers on env as OAUTH_PROVIDER, and
    // they belong to this request's origin.
    return providerFor(url.origin).fetch(request, { ...env }, ctx);
  },
} satisfies ExportedHandler<RelayEnv>;
