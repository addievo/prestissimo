# Setting up amtui

amtui runs on Windows 10 and 11 and plays music with your own Apple Music subscription. Setup
takes four steps: install, add your token, start it, and (if you like) connect an AI client.

## 1. Install

You need [Rust](https://rustup.rs) (the default MSVC toolchain) to build amtui from source.

```powershell
git clone <this repository> amtui
cd amtui
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

`install.ps1` builds amtui, copies `am.exe`, `am-engine.exe` and `am-mcp.exe` to
`%LOCALAPPDATA%\Programs\amtui`, and adds that folder to your user PATH. It needs no admin rights
and never changes the machine-wide PATH. At the end it checks your Apple Music token and prints
what to do next.

Then open a new terminal window. The window you installed from does not see the new PATH yet,
so `am` is not found there. If you want to stay in it, use the full path instead:

```powershell
& "$env:LOCALAPPDATA\Programs\amtui\am.exe" setup
```

To install what you already built, without building again:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -NoBuild
```

## 2. Add your Apple Music token

amtui signs in to Apple Music with your `media-user-token`: the cookie music.apple.com keeps
after you sign in. In a new terminal window, run:

```powershell
am setup
```

It explains where to find the token, offers to open music.apple.com in your browser, and asks
you to paste it. To copy it:

1. Sign in at https://music.apple.com.
2. Open the browser's developer tools (F12).
3. Go to **Application** (Chrome, Edge) or **Storage** (Firefox, Safari), then **Cookies**,
   then `https://music.apple.com`.
4. Find `media-user-token` and copy its **Value**.

The token stays hidden while you paste it; only the number of characters received is shown.
Paste it only at the "Paste the token" prompt: a paste at a yes/no question is ignored.
`am setup` checks it with Apple Music (Ctrl+C stops a slow check), then saves it to
`%APPDATA%\amtui\user-token.txt`, a file only your Windows account can read. Treat the token
like a password.

When the token stops working (it expires after a while, and signing out of music.apple.com ends
it), run `am setup` again.

Other ways:

```powershell
am setup --check                              # is a token set up, and does Apple accept it?
Get-Content token.txt | am setup --token-stdin   # for scripts: the token on standard input
am setup --no-check                           # save without asking Apple (when offline)
```

The `AM_USER_TOKEN` environment variable, when set, is used instead of the file.

## 3. First run

```powershell
am
```

The first start syncs your library in the background (progress shows in the status line). An
audio output must be active. The very first song after installing takes a few seconds longer
while Windows checks the new playback engine.

Keys: `/` search, `Enter` play, `Space` pause, `n` / `p` next and previous, `q` quit. The
README lists them all.

## 4. Connect an AI client (optional)

`am-mcp` lets Claude Code, Codex and Claude Desktop play, search and queue your music. Connect
each client once:

```powershell
am connect claude-code
am connect codex
am connect claude-desktop
am connect --list        # which clients are found, and connected
```

What each one does:

- **Claude Code**: runs `claude mcp add --scope user amtui -- "<folder>\am-mcp.exe"`, so amtui
  is there in every project. If `claude` is not on your PATH it prints that command for later.
  Start a new Claude Code session afterwards.
- **Codex**: adds a `[mcp_servers.amtui]` table to `~\.codex\config.toml` (or
  `%CODEX_HOME%\config.toml`). Start a new Codex session afterwards.
- **Claude Desktop**: adds `amtui` under `mcpServers` in
  `%APPDATA%\Claude\claude_desktop_config.json` (and in the Microsoft Store version's own copy
  of that file, when there is one). Quit Claude Desktop from the tray icon and open it again.

`am connect` changes only amtui's own entry: your other servers, settings, comments and
formatting stay exactly as they were. Before changing a file it saves a copy next to it
(`config.toml.amtui-backup-<time>`), and it writes the new file in one step, so a crash never
leaves half a file. Running it again changes nothing. A config that is a symbolic link (from a
dotfile manager, say) is changed where the link points, and the link stays. A file it cannot
read safely (broken JSON, for example) is left alone, and it tells you what to add by hand.

If you move amtui to another folder, run `am connect` again for each client.

## Uninstall

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Uninstall
```

This removes the programs and the PATH entry. Your token, settings and library stay in
`%APPDATA%\amtui` and `%LOCALAPPDATA%\amtui`; add `-RemoveData` to delete them too:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Uninstall -RemoveData
```

To disconnect AI clients:

```powershell
claude mcp remove amtui --scope user
```

For Codex, delete the `[mcp_servers.amtui]` table from `config.toml`; for Claude Desktop,
delete the `"amtui"` entry under `mcpServers`.

## Troubleshooting

- **"Apple Music refused this token"**: the token is wrong or has expired. Sign out of
  music.apple.com, sign in again, and copy the new `media-user-token`.
- **"am-mcp.exe is not next to am.exe"**: keep the three programs in one folder; reinstall
  with `install.ps1`.
- **`am` is not found**: open a new terminal window (the one you installed from keeps its old
  PATH), or check that `%LOCALAPPDATA%\Programs\amtui` is on your user PATH.
- **The install says a file is in use**: close amtui and any AI client using it, then run
  `install.ps1` again.
