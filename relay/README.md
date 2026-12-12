# prestissimo relay

A small Cloudflare Worker that lets claude.ai (web and mobile) use prestissimo on your own PC. You
deploy it to your own Cloudflare account (the free plan is enough); there is no server run by the
project between you and your music.

```
claude.ai  --HTTPS + OAuth-->  this Worker (your *.workers.dev)  <--outbound WebSocket--  prestissimo-relay on your PC
```

- claude.ai calls the Worker at `https://<your worker>/mcp` (MCP Streamable HTTP) with an OAuth
  2.1 access token the Worker issued.
- Your PC keeps one outbound WebSocket open to the Worker (`prestissimo-relay`, started by
  `prestissimo connect claude-web`). It works behind any router or carrier network; no ports are opened.
- The Worker hands each MCP message to your PC over that link and returns your PC's answer.

The exact protocol is the "Wire contract (v1)" in [docs/remote-mcp.md](../docs/remote-mcp.md).
Local AI clients (Claude Code, Codex, Claude Desktop) do not need any of this; they use `prestissimo-mcp`
over stdio.

## What crosses the relay

Tool calls and their results only: what is playing, the queue, search results (song, artist and
album names), playlists and playback commands such as play, pause and skip.

Never your Apple Music token, never audio, never lyrics: the PC side has no lyrics tool and never
sends the token anywhere. The Worker keeps no music data and no logs of messages; it stores only
the OAuth clients and grants (tokens as hashes) in its KV namespace, and the approval-code lockout
state and the sign-in rate limit counts in its Durable Object.

## Setting it up

The easy way is on your PC:

```powershell
prestissimo connect claude-web
```

It deploys this Worker to your Cloudflare account with Wrangler (you sign in to Cloudflare in the
browser), sets the two secrets below, keeps the link up and prints the connector URL and the
approval code. In claude.ai: Settings, Connectors, Add custom connector, paste the URL, connect,
and type the approval code on the page that opens.

### Deploy button

To create the Worker from the Cloudflare dashboard instead:

```markdown
[![Deploy to Cloudflare](https://deploy.workers.cloudflare.com/button)](https://deploy.workers.cloudflare.com/?url=https://github.com/addievo/prestissimo/tree/main/relay)
```

Cloudflare forks the repository, creates the KV namespace and the Durable Object, and asks for
the two secrets listed in `.dev.vars.example`. Your PC must be given the same two values.

### Manual deploy

From this folder, with Node.js 22.19 or newer (24 LTS recommended):

```powershell
npm ci
npx wrangler login
npx wrangler deploy
npx wrangler secret put RELAY_SECRET
npx wrangler secret put APPROVAL_CODE
```

`wrangler deploy` creates the Worker, the KV namespace (`OAUTH_KV`) and the Durable Object
(`RelayHub`) in your account and prints the Worker's URL. The secrets come after it, in this order:
`secret put` needs the Worker to exist. Until both are set, the relay refuses the PC link and the
admin routes (`503`) and the consent page says it is not set up. Each `secret put` asks for the
value without echoing it, and later deploys keep the secrets. To set everything in one step
instead, put both values in a file (`NAME=value` lines, or JSON) outside the repository and run
`npx wrangler deploy --secrets-file <file>`, then delete the file. To make values yourself:

```powershell
# RELAY_SECRET: 32 random bytes, base64url without padding
node -e "console.log(require('node:crypto').randomBytes(32).toString('base64url'))"
# APPROVAL_CODE: 16 Crockford base32 characters
node -e "const a='0123456789ABCDEFGHJKMNPQRSTVWXYZ';console.log(Array.from(require('node:crypto').randomBytes(16),b=>a[b&31]).join('').match(/.{4}/g).join('-'))"
```

To remove it: `npx wrangler delete` (it is your Worker; nothing else holds a copy).

## The secrets

| Name | What it is | Used for |
| --- | --- | --- |
| `RELAY_SECRET` | 32 random bytes, base64url without padding (43 characters) | `Authorization: Bearer` on the PC link and the admin endpoints. Shorter than 32 characters is refused. |
| `APPROVAL_CODE` | 16 Crockford base32 characters, shown as `ABCD-EFGH-JKMN-PQRS` | Typed on the consent page when an AI client connects. Case, spaces and dashes are ignored; `O` reads as `0`, `I` and `L` as `1`. |

Both are compared in constant time. Neither is ever logged or shown by the Worker.

## Endpoints

| Route | Who | What |
| --- | --- | --- |
| `POST /mcp` | AI client, OAuth token | One JSON-RPC message per request. A request is answered with your PC's response (`application/json`); a notification with `202`. No PC linked: error `-32002` "prestissimo is not running on your PC". No answer within 15 s: `-32001` "your PC did not answer in time". A failure inside Cloudflare (the Durable Object restarting after a deploy, say): `-32603` "the relay hit a temporary error, try again", never retried. Bodies over 256 KB: `413`. Without a token: `401` with `WWW-Authenticate` pointing at the resource metadata. |
| `GET`, `DELETE /mcp` | | `405` (no server-initiated stream, no sessions). |
| `/.well-known/oauth-authorization-server`, `/.well-known/oauth-protected-resource/mcp` | anyone | OAuth discovery metadata. |
| `POST /register` | anyone | Dynamic client registration. Clients with a Client ID Metadata Document need none and are shown with their verified domain. At most 10 per 10 minutes and 50 per UTC day, then `429` with `Retry-After`. |
| `GET`, `POST /authorize` | you, in the browser | The consent page: names the client and where access goes, asks for the approval code. PKCE (S256) is required of every client, confidential ones included. Redirect URIs must be `https`, or `http` on a loopback address, as MCP requires. At most 30 requests per 10 minutes and 200 per UTC day, then `429` with `Retry-After`. |
| `POST /token` | AI client | Authorization code with PKCE (S256), refresh. Access tokens live 1 hour, refresh tokens 30 days. Not rate limited, so connected apps keep refreshing. |
| `GET /relay/connect` | your PC, `RELAY_SECRET` | The WebSocket link. A new link replaces the old one, which is closed with code `4000`. `{"type":"ping"}` is answered `{"type":"pong"}` by the runtime without waking the Worker. |
| `GET /relay/status` | your PC, `RELAY_SECRET` | `{"linked": bool, "grants": number}` |
| `POST /relay/revoke-all` | your PC, `RELAY_SECRET` | Revokes every OAuth grant and its tokens: `{"revoked": number}`. |

## Security notes

- The consent form carries only a one-time handle from the OAuth library. The authorization
  request stays server-side; the handle works once, for ten minutes, and only in the browser that
  holds its `SameSite` binding cookie, so another site cannot forge or replay a submission. A
  submission without a valid handle never reaches the code check.
- Five wrong approval codes within ten minutes lock the form for ten minutes (state in the
  Durable Object, so concurrent attempts are counted one at a time). With 80 random bits in the
  code, guessing is hopeless; the lock is there so nobody can try.
- The page is plain HTML with no scripts and no external assets. Every value it shows is escaped,
  and client-chosen names have control and bidirectional characters removed and are shortened.
  It cannot be framed (`frame-ancestors 'none'`).
- Plain `http` is redirected to `https` (and refused for `/relay/*`), except on `localhost` for
  `wrangler dev`.
- Revocation deletes grants and tokens from KV at once; Cloudflare KV can take up to a minute to
  forget a cached token at other locations.
- `/register` and `/authorize` are open to anyone, as OAuth requires. Strangers cannot get access
  without the approval code, but each of their requests can store something in KV, and the free
  plan allows 1,000 KV writes a day. Those writes are also what keeps an existing connection
  alive: every token refresh (about once an hour per connected app) writes twice. So the relay
  admits at most 30 `/authorize` requests and 10 registrations per 10 minutes, and 200 and 50 per
  UTC day (the period of Cloudflare's quotas), leaving anonymous traffic at most 250 writes a day.
  The counts live in the Durable Object's storage, so they survive it hibernating, and a refused
  request writes nothing. Past a limit both answer `429` with `Retry-After`: a flood can delay
  connecting a new app until the window passes, or at worst until the next UTC day, but apps
  that are already connected keep working. For the same reason the relay keeps no KV copy of
  the client metadata documents it fetches (`/token` looks a client up before checking anything).
- Like any Worker on the free plan, a flood can still use up the daily request quota (100,000
  requests); no Worker can prevent that.

## Development

```powershell
npm ci
npm test            # vitest in the Workers runtime (Miniflare), with test-only secrets
npx tsc --noEmit    # type check
npx wrangler dev    # local Worker on http://localhost:8787 (needs a .dev.vars, see .dev.vars.example)
```

The tests run inside workerd with `@cloudflare/vitest-plugin` (the successor of
`@cloudflare/vitest-pool-workers`). They use a fake PC on the WebSocket and cover: the link's
authentication, keepalive, replacement and hibernation; forwarding with envelope ids,
notifications, the no-PC, timeout and Durable Object failure errors, 405 and 413; the full OAuth
flow with PKCE through `/register`, `/authorize` (wrong code, lockout, concurrent wrong codes,
right code), `/token` and `/mcp`; PKCE for confidential clients; HTML escaping of a malicious
client name; the sign-in rate limits; and `revoke-all`. Budget tests send 1,000 sequential
requests through the fake PC, and a flood of 1,000 `/authorize` plus 1,000 `/register` requests,
and fail above 10 s each. The timeout test shortens the 15 s wait with the test-only binding
`RPC_TIMEOUT_MS`; values above 15 s are ignored, which a unit test checks.

After changing `wrangler.jsonc`, run `npm run types` to regenerate `worker-configuration.d.ts`.
