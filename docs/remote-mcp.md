# Remote MCP: prestissimo from claude.ai (web and mobile)

Status: **experimental.** Built and tested locally (the Worker under `wrangler dev`, the PC side
against it), not yet run on a real Cloudflare account. Local clients (Claude Code, Codex, Claude
Desktop) use `prestissimo-mcp` over stdio and need none of this.

## The problem

claude.ai custom connectors call the MCP server from Anthropic's servers, so the server needs a
public HTTPS URL with OAuth. prestissimo is open source and runs on people's own PCs, so the answer must
work for everyone, cost nothing, need no open router ports, and put no project-run server between
users and their music.

## The design: a relay each user deploys to their own Cloudflare account

```
claude.ai  --HTTPS + OAuth-->  Worker (user's own *.workers.dev)  <--outbound WebSocket--  prestissimo-relay  -->  prestissimo / prestissimo --headless
```

- **Worker** (`relay/`, TypeScript, Cloudflare free plan): terminates MCP Streamable HTTP at
  `https://<worker>.<account>.workers.dev/mcp` and OAuth 2.1 at the same origin with
  `@cloudflare/workers-oauth-provider` (authorization code flow with PKCE, dynamic client
  registration, as claude.ai's connector expects). One Durable Object holds the WebSocket from
  the user's PC and forwards each JSON-RPC message to it, matching replies by id.
- **`prestissimo connect claude-web`** deploys the Worker to the user's own account with Wrangler, sets its
  two secrets, and starts `prestissimo-relay`. A "Deploy to Cloudflare" button (relay/README.md) is the
  alternative for people without Node.js.
- **`prestissimo-relay`** (no console window, started at sign-in): connects out to the Worker over a
  WebSocket authenticated with the relay secret and serves the same tools as `prestissimo-mcp` over stdio.
  Outbound only, so it works behind any NAT or carrier network.
- **Approval**: the OAuth consent page asks for an approval code that only the PC shows
  (`prestissimo connect claude-web --code`), so only the person at the PC can let an AI client in.
  `--revoke` signs every client out; tokens expire.

## What crosses the relay

Tool calls and results only: now playing, queue, search results (song names, artists, albums),
playlists, playback commands. Never the Apple Music token, never audio, never lyrics. The Worker
stores nothing but OAuth grants (in its KV) and holds no music data.

## Alternatives considered

- Tailscale Funnel: stable URL, but only for people already on Tailscale. Not built.
- Cloudflare quick tunnels / localhost.run: the URL changes on every run, which breaks the
  connector each time.
- A relay run by the project: shared infrastructure, cost and a trust problem for an open source
  project. Rejected.

## Wire contract (v1)

The Worker (`relay/`) and the PC side (`prestissimo-relay`, crates/mcp) build against exactly this.

### Secrets

Two Worker secrets, generated on the PC by `prestissimo connect claude-web` and set with
`wrangler secret put` (never printed except where noted):

- `RELAY_SECRET`: 32 random bytes, base64url without padding. Authenticates the PC's WebSocket
  and the admin endpoints. Stored on the PC in `%APPDATA%\prestissimo\relay.json` (owner-only).
- `APPROVAL_CODE`: 16 characters from the Crockford base32 alphabet, shown to the user as four
  groups of four (`ABCD-EFGH-JKMN-PQRS`); case, spaces and dashes are ignored when compared.
  Entered on the consent page when an AI client connects. `prestissimo connect claude-web --code` shows it.

### PC link: `GET /relay/connect` (WebSocket)

- Header `Authorization: Bearer <RELAY_SECRET>`; anything else is 401 before the upgrade.
- One link at a time: a new link replaces the old one, which is closed with code 4000.
- Text frames, one JSON object each:
  - Worker to PC: `{"type":"rpc","id":"<opaque string>","message":<JSON-RPC request or notification>}`
  - PC to Worker: `{"type":"rpc_result","id":"<same id>","message":<JSON-RPC response>}`; for a
    notification the PC sends nothing.
  - Keepalive: the PC sends `{"type":"ping"}` every 30 s; the Worker answers `{"type":"pong"}`
    (hibernation auto-response, so an idle link costs nothing).
- The PC answers each `rpc` on its own (no session state): `initialize`, `notifications/initialized`,
  `ping`, `tools/list` and `tools/call` exactly as `prestissimo-mcp` does over stdio, same tools, same
  results. No lyrics.
- The PC reconnects with backoff (1 s doubling to 60 s, with jitter) whenever the link drops.

### AI client side: `POST /mcp` (MCP Streamable HTTP)

- OAuth 2.1 bearer token (issued by the Worker's OAuth provider) required; otherwise 401 with
  `WWW-Authenticate` pointing at the protected-resource metadata.
- Body: one JSON-RPC message. A notification is forwarded and answered `202 Accepted` with no
  body. A request is forwarded and the PC's response returned as `application/json`.
- No PC linked: JSON-RPC error `-32002`, message "prestissimo is not running on your PC". The PC does
  not answer within 15 s: `-32001`, "your PC did not answer in time".
- `GET /mcp` is `405` (no server-initiated stream); `DELETE /mcp` is `405`.
- Body limit 256 KB; larger is `413`.

### OAuth

`@cloudflare/workers-oauth-provider`: `/authorize`, `/token`, `/register` (dynamic client
registration) and the `.well-known` metadata. `/authorize` shows which client asks, and a form
for the approval code. A wrong code is refused; more than 5 wrong codes in 10 minutes locks the
form for 10 minutes (state in the Durable Object). Access tokens live 1 hour, refresh tokens 30
days.

### Limits

Anonymous traffic is limited so nobody can exhaust the free plan's KV writes: `/authorize` 30
per 10 minutes and 200 per day, `/register` 10 per 10 minutes and 50 per day (429 with
`Retry-After` past either); `/token` is never limited. PKCE (S256) is required of every client,
public or confidential. A relay-side failure on `/mcp` is JSON-RPC `-32603` with a fixed message.

### Admin (Bearer `RELAY_SECRET`)

- `GET /relay/status`: `{"linked": bool, "grants": number}`.
- `POST /relay/revoke-all`: revokes every OAuth grant; `{"revoked": number}`.

### Running the PC side

`prestissimo-relay.exe` (no console window) keeps the link up. `prestissimo connect claude-web` sets the two
secrets with `wrangler secret put` (which creates the Worker on a first setup; Wrangler refuses a
first deploy of a Worker that declares required secrets, so the Worker declares none and answers
503 until both exist), then deploys it to the user's own Cloudflare account (after `wrangler
login` in the browser), stores `relay.json`, starts `prestissimo-relay.exe` at sign-in through the
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` key, starts it now, and prints the connector
URL (`https://<worker>/mcp`) and the approval code for claude.ai (Settings, Connectors, Add custom
connector). `prestissimo connect claude-web --new-code` replaces the approval code; `--revoke` revokes every grant; `--remove` also stops prestissimo-relay
and removes the Run entry (the Worker stays in the user's account; deleting it is
`wrangler delete`).

## Status

1. `prestissimo-mcp` over stdio: done.
2. `prestissimo-relay` (the PC side) and `prestissimo connect claude-web`: done, tested against a local fake Worker
   and against the real Worker under `wrangler dev`.
3. The Worker (`relay/`) with OAuth, PKCE, approval code, lockout and limits: done (vitest).
4. Not yet: a deploy to a real Cloudflare account, which each user does with
   `prestissimo connect claude-web`.
