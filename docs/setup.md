# Setting up Prestissimo

Prestissimo runs on Windows 10 and 11 and plays music with your own Apple Music subscription. Setup
is install, sign in, start it, and (if you like) connect an AI client or claude.ai.

## 1. Install

You need [Rust](https://rustup.rs) (the default MSVC toolchain) to build prestissimo from source.

```powershell
git clone <this repository> prestissimo
cd prestissimo
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

`install.ps1` builds prestissimo, copies `prestissimo.exe`, `prestissimo-engine.exe`, `prestissimo-mcp.exe` and `prestissimo-relay.exe`
to `%LOCALAPPDATA%\Programs\prestissimo` (with the claude.ai relay's source in a `relay` folder next to
them), and adds that folder to your user PATH. It needs no admin rights
and never changes the machine-wide PATH. At the end it checks your Apple Music token and prints
what to do next.

Then open a new terminal window. The window you installed from does not see the new PATH yet,
so `prestissimo` is not found there. If you want to stay in it, use the full path instead:

```powershell
& "$env:LOCALAPPDATA\Programs\prestissimo\prestissimo.exe" setup
```

To install what you already built, without building again:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -NoBuild
```

## 2. Sign in to Apple Music

In a new terminal window, run:

```powershell
prestissimo setup
```

`prestissimo setup` opens Apple's sign-in window: a small window titled "Sign in to Apple Music" with
music.apple.com's own sign-in. Sign in there with your Apple Account, as on the website (two-factor
codes work as usual). If the page shows Apple Music rather than the sign-in, click **Sign In**.
Once you are signed in, prestissimo picks up your `media-user-token` (the cookie music.apple.com keeps
after you sign in) by itself, checks it with Apple Music, saves it to
`%APPDATA%\prestissimo\user-token.txt`, a file only your Windows account can read, and closes the
window. Esc, closing the window, or Ctrl+C in the terminal cancels without saving anything.

About the window:

- It is Microsoft Edge WebView2, which is part of Windows 11 (on Windows 10, install the
  WebView2 Runtime from Microsoft, or use the paste method below).
- It goes only to Apple's own sites; other links do nothing there. It has no developer tools
  and no right-click menu.
- It uses a browser profile of its own in `%LOCALAPPDATA%\prestissimo\login-webview`, never your Edge
  profile, and deletes it once the window closes: the saved token is the only thing prestissimo keeps.
- The player itself never uses a webview; the window exists only while `prestissimo setup` runs.

Treat the token like a password. When it stops working (it expires after a while, and signing
out of music.apple.com ends it), run `prestissimo setup` again.

### If the window cannot open: paste the token

Without the WebView2 Runtime, or when the window cannot be created, `prestissimo setup` says why in one
sentence and asks you to paste the token instead. `prestissimo setup --paste` does the same on purpose.
To copy the token:

1. Sign in at https://music.apple.com.
2. Open the browser's developer tools (F12).
3. Go to **Application** (Chrome, Edge) or **Storage** (Firefox, Safari), then **Cookies**,
   then `https://music.apple.com`.
4. Find `media-user-token` and copy its **Value**.

The token stays hidden while you paste it; only the number of characters received is shown.
Paste it only at the "Paste the token" prompt: a paste at a yes/no question is ignored.
`prestissimo setup` checks it with Apple Music (Ctrl+C stops a slow check), then saves it as above.

### Other ways

```powershell
prestissimo setup --paste                              # paste the token yourself (it stays hidden)
prestissimo setup --check                              # is a token set up, and does Apple accept it?
Get-Content token.txt | prestissimo setup --token-stdin   # for scripts: the token on standard input
prestissimo setup --no-check                           # save without asking Apple (when offline)
```

If Apple Music cannot be reached to check the token, `prestissimo setup` asks whether to save it anyway.
The `PRESTISSIMO_USER_TOKEN` environment variable, when set, is used instead of the file.

### Sign out

```powershell
prestissimo setup --sign-out
```

This deletes the saved token (`%APPDATA%\prestissimo\user-token.txt`) and the sign-in window's
browser data (`%LOCALAPPDATA%\prestissimo\login-webview`, normally already gone once the window
closes), and says so in one line. Nothing else changes: your settings and the local copy of your
library stay. A player that is open keeps the token it read until you close it. If
`PRESTISSIMO_USER_TOKEN` is set, prestissimo still uses it, and the command says so: remove the
variable to sign out fully. The next `prestissimo setup` (or the next start of the player) signs you
in again.

## 3. First run

```powershell
prs            # or: prestissimo
```

The first start syncs your library in the background (progress shows in the status line). An
audio output must be active. The very first song after installing takes a few seconds longer
while Windows checks the new playback engine.

Keys: `/` search, `Enter` play, `Space` pause, `n` / `p` next and previous, `q` quit. The
README lists them all.

## 4. Connect an AI client (optional)

`prestissimo-mcp` lets Claude Code, Codex and Claude Desktop play, search and queue your music. Connect
each client once:

```powershell
prestissimo connect claude-code
prestissimo connect codex
prestissimo connect claude-desktop
prestissimo connect --list        # which clients are found, and connected
```

What each one does:

- **Claude Code**: runs `claude mcp add --scope user prestissimo -- "<folder>\prestissimo-mcp.exe"`, so prestissimo
  is there in every project. If `claude` is not on your PATH it prints that command for later.
  Start a new Claude Code session afterwards.
- **Codex**: adds a `[mcp_servers.prestissimo]` table to `~\.codex\config.toml` (or
  `%CODEX_HOME%\config.toml`). Start a new Codex session afterwards.
- **Claude Desktop**: adds `prestissimo` under `mcpServers` in
  `%APPDATA%\Claude\claude_desktop_config.json` (and in the Microsoft Store version's own copy
  of that file, when there is one). Quit Claude Desktop from the tray icon and open it again.

`prestissimo connect` changes only prestissimo's own entry: your other servers, settings, comments and
formatting stay exactly as they were. Before changing a file it saves a copy next to it
(`config.toml.prestissimo-backup-<time>`), and it writes the new file in one step, so a crash never
leaves half a file. Running it again changes nothing. A config that is a symbolic link (from a
dotfile manager, say) is changed where the link points, and the link stays. A file it cannot
read safely (broken JSON, for example) is left alone, and it tells you what to add by hand.

If you move prestissimo to another folder, run `prestissimo connect` again for each client.

## 5. Use it from claude.ai, web and mobile (optional, experimental)

This part is new: it is tested locally but has not yet run on a real Cloudflare account. Expect
rough edges, and please report them.

claude.ai calls connectors from Anthropic's servers, so it cannot start a program on your PC. prestissimo
solves that with a small relay you deploy to your own Cloudflare account (the free plan is
enough): claude.ai talks to the relay, and `prestissimo-relay` on your PC keeps a link to it open. The link
goes out from your PC, so no router ports are opened, and there is no server run by the prestissimo
project in between. Only tool calls and their results cross it (now playing, the queue, search
results, playlists, playback commands): never your Apple Music token, never audio, never lyrics.

You need [Node.js](https://nodejs.org) (the LTS version) and a Cloudflare account (free; you can
create it during setup). Then run:

```powershell
prestissimo connect claude-web
```

It does everything in one go:

1. Installs the relay's packages, Cloudflare's Wrangler among them (`npm ci` in the `relay`
   folder next to `prestissimo.exe`; only the first time and after updates).
2. Signs you in to Cloudflare in your browser (`npx wrangler login`), unless you are already.
3. Makes two secrets on your PC with Windows' cryptographic generator: the relay secret, which
   links your PC to the relay, and the approval code, which you type once for each AI client you
   connect. Both go to Cloudflare as Worker secrets through Wrangler's standard input, never on a
   command line, and are kept in `%APPDATA%\prestissimo\relay.json`, a file only your Windows account
   can read.
4. Deploys the relay as `prestissimo-relay-` plus six random letters (`npx wrangler deploy`).
5. Starts `prestissimo-relay` (it has no window) and has Windows start it when you sign in (the
   `prestissimo-relay` value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`).
6. Prints the connector URL and the approval code.

Then, in claude.ai: **Settings**, **Connectors**, **Add custom connector**. Name it `prestissimo` and
paste the connector URL (`https://prestissimo-relay-<letters>.<your subdomain>.workers.dev/mcp`). claude.ai
sends you to the relay's sign-in page, which shows which client is asking; enter the approval code
there. The connector then works in claude.ai on the web and in the Claude mobile apps, whenever
your PC is on. If prestissimo is not open, a playback request starts the player in the background, as it
does for the other AI clients.

```powershell
prestissimo connect claude-web --code       # show the approval code (and the connector URL) again
prestissimo connect claude-web --revoke     # sign out every AI client; each must enter the code again
prestissimo connect claude-web --new-code   # make a new approval code (the old one stops working) and sign everyone out
prestissimo connect claude-web --remove     # sign everyone out, stop prestissimo-relay, remove it from sign-in and forget relay.json
prestissimo connect --list                  # includes a claude.ai line: linked or not, and how many sign-ins
```

Running `prestissimo connect claude-web` again (after a prestissimo update, say) updates the relay in place: the
same name, secret and approval code, so connected clients keep working. If a first setup stops
part way (no workers.dev subdomain yet, say), it says which Worker it was setting up, and running
it again finishes that same Worker instead of making another.

The approval code is like a password: anyone with it and your connector URL can connect an AI
client to your music. A wrong code is refused, and after five wrong codes in ten minutes the
sign-in page locks for ten minutes. Sign-ins last up to 30 days; `--revoke` ends them all at
once, but the code stays the same, so whoever knows it can sign in again. If someone else may have
seen the code (on a shared screen, say), run `--new-code`: the relay gets a new code at once (it
needs Node.js and the Cloudflare sign-in, as the setup does), every AI client is signed out, and
only the new code signs one in again.

`--remove` leaves the relay in your Cloudflare account (it costs nothing). To delete it, run
`npx wrangler delete --name prestissimo-relay-<letters>` in the `relay` folder, or delete it under
Workers & Pages in the Cloudflare dashboard. Remove the connector in claude.ai too. After a setup
that did not finish, `--remove` names the Worker it may have left.

`prestissimo-relay` writes a short log to `%LOCALAPPDATA%\prestissimo\relay.log` (when it linked, why a link
dropped, when it tries again; never a message, a song or a secret). It reconnects by itself after
a dropped link, waiting 1 second, then 2, 4 and so on up to a minute.

## Uninstall

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Uninstall
```

This stops `prestissimo-relay`, removes its sign-in entry, the programs, the `relay` folder and the PATH
entry. Your token, settings and library stay in
`%APPDATA%\prestissimo` and `%LOCALAPPDATA%\prestissimo`; add `-RemoveData` to delete them too:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Uninstall -RemoveData
```

To disconnect AI clients:

```powershell
claude mcp remove prestissimo --scope user
```

For Codex, delete the `[mcp_servers.prestissimo]` table from `config.toml`; for Claude Desktop,
delete the `"prestissimo"` entry under `mcpServers`. For claude.ai, run `prestissimo connect claude-web --remove`
before uninstalling, and remove the connector in claude.ai.

## Troubleshooting

- **"Apple Music refused this token"**: the token is wrong or has expired. Run `prestissimo setup` and
  sign in again (with `--paste`: sign out of music.apple.com, sign in again, and copy the new
  `media-user-token`).
- **The sign-in window does not open**: `prestissimo setup` says why and asks for the token instead (see
  "If the window cannot open"). Installing the Microsoft Edge WebView2 Runtime brings the window
  back.
- **"prestissimo-mcp.exe is not next to prestissimo.exe"** (or prestissimo-relay.exe): keep the four programs (`prestissimo`,
  `prestissimo-engine`, `prestissimo-mcp`, `prestissimo-relay`) in one folder; reinstall with `install.ps1`.
- **`prestissimo` is not found**: open a new terminal window (the one you installed from keeps its old
  PATH), or check that `%LOCALAPPDATA%\Programs\prestissimo` is on your user PATH.
- **The install says a file is in use**: close prestissimo and any AI client using it, then run
  `install.ps1` again.
- **`prestissimo connect claude-web` says Node.js is needed**: install the LTS version from
  https://nodejs.org, open a new terminal, and run it again.
- **"More than one account available"** (when setting a secret or deploying): your Cloudflare
  login reaches several accounts. Set `$env:CLOUDFLARE_ACCOUNT_ID` to the one to use
  (`npx wrangler whoami` in the `relay` folder lists them) and run `prestissimo connect claude-web` again.
- **"no workers.dev subdomain"**: a new Cloudflare account has none until you choose one. Open
  Workers & Pages in the Cloudflare dashboard once, then run `prestissimo connect claude-web` again; it
  finishes the Worker it started.
- **An update with `install.ps1` failed**: a running `prestissimo-relay` is started again even then; fix
  what the install said and run it again.
- **claude.ai says prestissimo is not running on your PC**: the PC is off or `prestissimo-relay` is not linked.
  `prestissimo connect --list` shows the claude.ai link; `%LOCALAPPDATA%\prestissimo\relay.log` says why it is
  down. `prestissimo connect claude-web` repairs a broken setup.
- **prestissimo-relay's log says relay.json "can be read by other accounts"**: prestissimo-relay refuses such a file.
  Run `prestissimo connect claude-web` to write it again, readable only by you.
