# Remote MCP: amtui from claude.ai (web and mobile)

Status: v1 contract fixed (below); being built. Local clients (Claude Code, Codex, Claude Desktop) use `am-mcp` over stdio and
need none of this.

## The problem

claude.ai custom connectors call the MCP server from Anthropic's servers, so the server needs a
public HTTPS URL with OAuth. amtui is open source and runs on people's own PCs, so the answer must
work for everyone, cost nothing, need no open router ports, and put no project-run server between
users and their music.

## The design: a relay each user deploys to their own Cloudflare account

```
claude.ai  --HTTPS + OAuth-->  Worker (user's own *.workers.dev)  <--outbound WebSocket--  am-mcp --relay  -->  am / am --headless
```

- **Worker** (`relay/`, TypeScript, Cloudflare free plan): terminates MCP Streamable HTTP at
  `https://amtui-<name>.<account>.workers.dev/mcp` and OAuth 2.1 at the same origin with
  `@cloudflare/workers-oauth-provider` (authorization code flow, PKCE, dynamic client
  registration, as claude.ai's connector expects). One Durable Object per deployment holds the
  WebSocket from the user's PC and forwards each JSON-RPC message to it, matching replies by id.
- **One-click setup**: a "Deploy to Cloudflare" button in the README creates the Worker in the
  user's account. The deploy generates a random relay secret (a Worker secret).
- **`am-mcp --relay <url>`**: connects out to the Worker over a WebSocket authenticated with the
  relay secret, then serves the same tools as stdio. Outbound only, so it works behind any NAT
  or carrier network. `am connect claude` stores the URL and secret and keeps the link up while
  the player runs.
- **Sign-in**: the OAuth consent page shows a one-time code; the TUI shows the same code and asks
  "Allow claude.ai to control amtui?" (Enter to allow). Only the person at the PC can approve.
  Tokens are revocable from the TUI and expire.

## What crosses the relay

Tool calls and results only: now playing, queue, search results (song names, artists, albums),
playlists, playback commands. Never the Apple Music token, never audio, never lyrics. The Worker
stores nothing but OAuth grants (in its KV) and holds no music data.

## Alternatives considered

- Tailscale Funnel: stable URL, but only for people already on Tailscale. Supported as an
  alternative (`am-mcp --http 127.0.0.1:port` behind the funnel, OAuth served by am-mcp).
- Cloudflare quick tunnels / localhost.run: the URL changes on every run, which breaks the
  connector each time.
- A relay run by the project: shared infrastructure, cost and a trust problem for an open source
  project. Rejected.

## Wire contract (v1)

The Worker (`relay/`) and the PC side (`am-relay`, crates/mcp) build against exactly this.

### Secrets

Two Worker secrets, generated on the PC by `am connect claude-web` and set with
`wrangler secret put` (never printed except where noted):

- `RELAY_SECRET`: 32 random bytes, base64url without padding. Authenticates the PC's WebSocket
  and the admin endpoints. Stored on the PC in `%APPDATA%\amtui\relay.json` (owner-only).
- `APPROVAL_CODE`: 16 characters from the Crockford base32 alphabet, shown to the user as four
  groups of four (`ABCD-EFGH-JKMN-PQRS`); case, spaces and dashes are ignored when compared.
  Entered on the consent page when an AI client connects. `am connect claude-web --code` shows it.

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
  `ping`, `tools/list` and `tools/call` exactly as `am-mcp` does over stdio, same tools, same
  results. No lyrics.
- The PC reconnects with backoff (1 s doubling to 60 s, with jitter) whenever the link drops.

### AI client side: `POST /mcp` (MCP Streamable HTTP)

- OAuth 2.1 bearer token (issued by the Worker's OAuth provider) required; otherwise 401 with
  `WWW-Authenticate` pointing at the protected-resource metadata.
- Body: one JSON-RPC message. A notification is forwarded and answered `202 Accepted` with no
  body. A request is forwarded and the PC's response returned as `application/json`.
- No PC linked: JSON-RPC error `-32002`, message "amtui is not running on your PC". The PC does
  not answer within 15 s: `-32001`, "your PC did not answer in time".
- `GET /mcp` is `405` (no server-initiated stream); `DELETE /mcp` is `405`.
- Body limit 256 KB; larger is `413`.

### OAuth

`@cloudflare/workers-oauth-provider`: `/authorize`, `/token`, `/register` (dynamic client
registration) and the `.well-known` metadata. `/authorize` shows which client asks, and a form
for the approval code. A wrong code is refused; more than 5 wrong codes in 10 minutes locks the
form for 10 minutes (state in the Durable Object). Access tokens live 1 hour, refresh tokens 30
days.

### Admin (Bearer `RELAY_SECRET`)

- `GET /relay/status`: `{"linked": bool, "grants": number}`.
- `POST /relay/revoke-all`: revokes every OAuth grant; `{"revoked": number}`.

### Running the PC side

`am-relay.exe` (no console window) keeps the link up. `am connect claude-web` deploys the Worker
to the user's own Cloudflare account with Wrangler (after `wrangler login` in the browser), sets
the two secrets, stores `relay.json`, starts `am-relay.exe` at sign-in through the
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` key, starts it now, and prints the connector
URL (`https://<worker>/mcp`) and the approval code for claude.ai (Settings, Connectors, Add custom
connector). `am connect claude-web --revoke` revokes every grant; `--remove` also stops am-relay
and removes the Run entry (the Worker stays in the user's account; deleting it is
`wrangler delete`).

## Order of work

1. `am-mcp` stdio (in progress).
2. `am-mcp --relay` client side (reuses the tool handlers; JSON-RPC over WebSocket).
3. The Worker with OAuth, `wrangler dev` tests against a local `am-mcp --relay`.
4. Deploy button, `am connect claude`, TUI consent prompt.
