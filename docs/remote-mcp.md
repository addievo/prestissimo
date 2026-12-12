# Remote MCP: amtui from claude.ai (web and mobile)

Status: design. Local clients (Claude Code, Codex, Claude Desktop) use `am-mcp` over stdio and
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

## Order of work

1. `am-mcp` stdio (in progress).
2. `am-mcp --relay` client side (reuses the tool handlers; JSON-RPC over WebSocket).
3. The Worker with OAuth, `wrangler dev` tests against a local `am-mcp --relay`.
4. Deploy button, `am connect claude`, TUI consent prompt.
