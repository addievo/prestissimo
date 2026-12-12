//! Settings' AI assistants (SETTINGS track, see crate::app::settings): whether each AI client
//! `prestissimo connect` knows is connected, and connecting or disconnecting it from inside the
//! player. Connecting is `prestissimo connect`'s own [`super::connect`]; disconnecting undoes
//! exactly what it adds, with the same care: configs are edited as text so every other byte stays
//! as it was, backed up first and replaced atomically, and a form the editor does not follow is
//! left alone with a word on what to remove by hand.
//!
//! A child module of crate::setup (declared there), so it reaches setup's editors and finders.
//! Every function that touches a file or runs a program takes its paths and its runner, so the
//! tests only ever touch temporary folders and fakes; [`system_statuses`], [`system_connect`] and
//! [`system_disconnect`] are the real PC's, for the settings worker.

use super::{
    claude_code_state, clip, codex_registered, connect, desktop_registered, find_prestissimo, json_text, mcp_exe_path, read_config,
    real_file, remove_web, same_path, save_config, splice, split_bom, strip_ansi, toml_text, web_status_line, AiClient, ClaudeCodeState, Places,
    Runner, SystemPrograms, SystemRunKey, SystemRunner, WebPlaces, DESKTOP_CONFIG, SERVER_NAME,
};
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// An AI client Prestissimo can be connected to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Assistant {
    ClaudeCode,
    Codex,
    ClaudeDesktop,
    /// claude.ai (web and mobile), through the user's own relay (`prestissimo connect claude-web`).
    ClaudeWeb,
}

impl Assistant {
    /// In the order Settings lists them.
    pub const ALL: [Assistant; 4] = [Assistant::ClaudeCode, Assistant::Codex, Assistant::ClaudeDesktop, Assistant::ClaudeWeb];

    pub fn name(self) -> &'static str {
        match self {
            Assistant::ClaudeCode => "Claude Code",
            Assistant::Codex => "Codex",
            Assistant::ClaudeDesktop => "Claude Desktop",
            Assistant::ClaudeWeb => "claude.ai",
        }
    }

    fn client(self) -> Option<AiClient> {
        match self {
            Assistant::ClaudeCode => Some(AiClient::ClaudeCode),
            Assistant::Codex => Some(AiClient::Codex),
            Assistant::ClaudeDesktop => Some(AiClient::ClaudeDesktop),
            Assistant::ClaudeWeb => None,
        }
    }
}

/// The command that sets claude.ai up (in a terminal: it signs in to Cloudflare and deploys the
/// user's relay there, which cannot happen inside the player).
pub const WEB_COMMAND: &str = "prestissimo connect claude-web";

/// Where an assistant stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Registered, running this prestissimo-mcp.exe.
    Connected,
    /// Registered, but running another program (an older install, say): its path.
    OtherCopy(String),
    NotConnected,
    /// The client is not installed here, as far as can be told: what was looked for.
    NotFound(String),
    /// It could not be told: why.
    Unknown(String),
}

impl Status {
    /// Whether Enter disconnects it (else Enter connects it).
    pub fn connected(&self) -> bool {
        matches!(self, Status::Connected | Status::OtherCopy(_))
    }
}

/// What a client's prestissimo entry runs (`command`, None for no entry) means for this
/// prestissimo-mcp.exe (`mcp`, None when it cannot be found).
fn registered(command: Option<&str>, mcp: Option<&Path>) -> Status {
    match command {
        None => Status::NotConnected,
        Some(c) if mcp.and_then(Path::to_str).is_some_and(|m| same_path(c, m)) => Status::Connected,
        Some(c) => Status::OtherCopy(c.to_string()),
    }
}

/// Claude Desktop's config files: its `%APPDATA%\Claude` one when that folder exists, then those
/// of Microsoft Store installs.
fn desktop_configs(places: &Places) -> Vec<PathBuf> {
    let mut configs = Vec::new();
    if let Some(dir) = places.desktop_dir.as_ref().filter(|d| d.is_dir()) {
        configs.push(dir.join(DESKTOP_CONFIG));
    }
    configs.extend(places.desktop_packaged.iter().cloned());
    configs
}

/// Where Claude Code, Codex or Claude Desktop stands (claude.ai: [`web_status`]). Claude Code is
/// asked with `claude mcp get` through `runner`; the others' configs are read.
pub(crate) fn status(a: Assistant, places: &Places, mcp: Option<&Path>, runner: &dyn Runner) -> Status {
    match a {
        Assistant::ClaudeCode => match &places.claude {
            None => Status::NotFound("`claude` is not on PATH".into()),
            Some(claude) => match claude_code_state(runner, claude) {
                Ok(ClaudeCodeState::Missing) => Status::NotConnected,
                Ok(ClaudeCodeState::Registered { command, .. }) => registered(Some(command.as_deref().unwrap_or("(no command)")), mcp),
                Err(e) => Status::Unknown(format!("{e:#}")),
            },
        },
        Assistant::Codex => {
            let dir = places.codex_config.as_ref().and_then(|c| c.parent());
            if places.codex.is_none() && !dir.is_some_and(Path::is_dir) {
                return Status::NotFound("no `codex` on PATH and no Codex folder".into());
            }
            match places.codex_config.as_ref().map(|c| read_config(c)) {
                None => Status::Unknown("its config folder is unknown (set CODEX_HOME)".into()),
                Some(Err(e)) => Status::Unknown(format!("{e:#}")),
                Some(Ok((text, _))) => match codex_registered(&text) {
                    Ok(r) => registered(r.as_deref(), mcp),
                    Err(why) => Status::Unknown(format!("its config.toml cannot be read here: {why}")),
                },
            }
        }
        Assistant::ClaudeDesktop => {
            let configs = desktop_configs(places);
            if configs.is_empty() {
                return Status::NotFound("no %APPDATA%\\Claude folder".into());
            }
            // Connected only when every config Claude Desktop may read runs this prestissimo.
            let mut all = Status::Connected;
            for config in &configs {
                let one = match read_config(config) {
                    Err(e) => Status::Unknown(format!("{e:#}")),
                    Ok((text, _)) => match desktop_registered(&text) {
                        Ok(r) => registered(r.as_deref(), mcp),
                        Err(why) => Status::Unknown(format!("{} cannot be read: {why}", config.display())),
                    },
                };
                all = match (all, one) {
                    (Status::Unknown(w), _) | (_, Status::Unknown(w)) => Status::Unknown(w),
                    (Status::NotConnected, _) | (_, Status::NotConnected) => Status::NotConnected,
                    (Status::OtherCopy(c), _) | (_, Status::OtherCopy(c)) => Status::OtherCopy(c),
                    (a, _) => a,
                };
            }
            all
        }
        Assistant::ClaudeWeb => Status::Unknown("asked through prestissimo-relay".into()),
    }
}

/// What `prestissimo connect --list`'s claude.ai line means.
pub(crate) fn web_status(line: &str) -> Status {
    if line.starts_with("linked") {
        Status::Connected
    } else if line.starts_with("not set up") {
        Status::NotConnected
    } else {
        Status::Unknown(line.to_string())
    }
}

/// One line for the status line from what `prestissimo connect` printed: its last line (with the
/// line before when the last is an indented command that continues it).
pub(crate) fn summary(out: &[u8]) -> String {
    let text = String::from_utf8_lossy(out);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    match lines.as_slice() {
        [] => String::new(),
        [.., before, last] if last.starts_with([' ', '\t']) => format!("{} {}", before.trim(), last.trim()),
        [.., last] => last.trim().to_string(),
    }
}

/// Connects Claude Code, Codex or Claude Desktop to `mcp` (prestissimo-mcp.exe), as
/// `prestissimo connect <client>` does; the answer is a line for the status line.
pub(crate) fn connect_one(a: Assistant, places: &Places, mcp: &Path, runner: &dyn Runner, now: SystemTime) -> Result<String, String> {
    let Some(client) = a.client() else {
        return Err(format!("claude.ai is set up in a terminal: run `{WEB_COMMAND}`"));
    };
    let mut out = Vec::new();
    connect(client, mcp, places, runner, now, &mut out).map_err(|e| one_line(&format!("{e:#}")))?;
    Ok(summary(&out))
}

/// Disconnects Claude Code, Codex or Claude Desktop (claude.ai: [`system_disconnect`]); the answer
/// is a line for the status line.
pub(crate) fn disconnect_one(a: Assistant, places: &Places, runner: &dyn Runner, now: SystemTime) -> Result<String, String> {
    let mut out = Vec::new();
    let done = match a {
        Assistant::ClaudeCode => disconnect_claude_code(runner, places.claude.as_deref(), &mut out),
        Assistant::Codex => match places.codex_config.as_ref() {
            Some(config) => disconnect_codex(config, now, &mut out),
            None => Err(anyhow!("cannot tell where Codex keeps its settings: set CODEX_HOME")),
        },
        Assistant::ClaudeDesktop => {
            let configs = desktop_configs(places);
            if configs.is_empty() {
                let _ = writeln!(out, "Claude Desktop: no config found. Nothing to do.");
            }
            configs.iter().try_for_each(|c| disconnect_desktop(c, now, &mut out)).and_then(|()| {
                if !configs.is_empty() {
                    writeln!(out, "Restart Claude Desktop (quit it from the tray icon, then open it again) for it to take effect.")?;
                }
                Ok(())
            })
        }
        Assistant::ClaudeWeb => Err(anyhow!("claude.ai is unlinked through prestissimo-relay")),
    };
    done.map_err(|e| one_line(&format!("{e:#}")))?;
    Ok(summary(&out))
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `claude mcp remove --scope user prestissimo`, unless Claude Code has no prestissimo server.
pub(crate) fn disconnect_claude_code(runner: &dyn Runner, claude: Option<&Path>, out: &mut dyn Write) -> Result<()> {
    let Some(claude) = claude else {
        bail!("`claude` is not on PATH, so Claude Code cannot be asked; run `claude mcp remove --scope user {SERVER_NAME}` where it is");
    };
    if claude_code_state(runner, claude)? == ClaudeCodeState::Missing {
        writeln!(out, "Claude Code: prestissimo is not registered. Nothing to do.")?;
        return Ok(());
    }
    let (ok, text) = runner.run(claude, &["mcp", "remove", "--scope", "user", SERVER_NAME])?;
    if !ok {
        bail!("`claude mcp remove --scope user {SERVER_NAME}` failed: {}", clip(&strip_ansi(&text), 400));
    }
    writeln!(out, "Claude Code: prestissimo is removed. Start a new Claude Code session for it to take effect.")?;
    Ok(())
}

/// Removes `[mcp_servers.prestissimo]` (and its own sub-tables) from Codex's `config`, backed up first.
pub(crate) fn disconnect_codex(config: &Path, now: SystemTime, out: &mut dyn Write) -> Result<()> {
    let file = real_file(config)?;
    let (original, existed) = read_config(&file)?;
    let edited = codex_without_prestissimo(&original)
        .map_err(|why| anyhow!("{} was left as it is: {why}. Remove [mcp_servers.{SERVER_NAME}] from it yourself", file.display()))?;
    let Some(new) = edited.filter(|_| existed) else {
        writeln!(out, "Codex: prestissimo is not in {}. Nothing to do.", config.display())?;
        return Ok(());
    };
    save_config("Codex", config, &file, &original, existed, &new, now, out)?;
    writeln!(out, "Codex: prestissimo is removed from {}. Start a new Codex session for it to take effect.", config.display())?;
    Ok(())
}

/// Removes `mcpServers.prestissimo` from one of Claude Desktop's configs, backed up first.
pub(crate) fn disconnect_desktop(config: &Path, now: SystemTime, out: &mut dyn Write) -> Result<()> {
    let file = real_file(config)?;
    let (original, existed) = read_config(&file)?;
    let edited = desktop_without_prestissimo(&original)
        .map_err(|why| anyhow!("{} was left as it is: {why}. Remove \"{SERVER_NAME}\" from its \"mcpServers\" yourself", file.display()))?;
    let Some(new) = edited.filter(|_| existed) else {
        writeln!(out, "Claude Desktop: prestissimo is not in {}. Nothing to do.", config.display())?;
        return Ok(());
    };
    save_config("Claude Desktop", config, &file, &original, existed, &new, now, out)?;
    writeln!(out, "Claude Desktop: prestissimo is removed from {}.", config.display())?;
    Ok(())
}

/// Whether a lexed TOML header belongs to prestissimo's table: one of its own sub-tables.
fn own_subtable(path: &[String]) -> bool {
    path.len() > 2 && path[0] == "mcp_servers" && path[1] == SERVER_NAME
}

/// Whether `s` ends with an empty line (two line breaks in a row).
fn ends_blank(s: &str) -> bool {
    s.ends_with("\n\n") || s.ends_with("\n\r\n")
}

/// config.toml without `[mcp_servers.prestissimo]` and its own sub-tables; None when it has none.
/// The blank line `prestissimo connect` put before the table goes too, so connecting and then
/// disconnecting gives the file back as it was; every other byte is kept. A form the editor
/// leaves alone (an inline table, dotted keys, an array of tables) is an error.
pub(crate) fn codex_without_prestissimo(text: &str) -> Result<Option<String>, String> {
    let (bom, body) = split_bom(text);
    let lines = toml_text::lex(body)?;
    let Some(t) = find_prestissimo(&lines)? else { return Ok(None) };
    // From its header to its last key (comments and blank lines after that belong to whatever
    // follows), sub-tables included.
    let mut last = t.header;
    for (i, line) in lines.iter().enumerate().skip(t.header + 1) {
        match &line.kind {
            toml_text::Kind::Header { path, .. } if !own_subtable(path) => break,
            toml_text::Kind::Other => {}
            _ => last = i,
        }
    }
    let (start, end) = (lines[t.header].start, lines[last].end);
    let (before, mut after) = (&body[..start], &body[end..]);
    let mut before = before.to_string();
    if after.trim().is_empty() {
        // It was the last table: the file ends where the text before it ends, with one line break.
        after = "";
        while ends_blank(&before) {
            let cut = if before.ends_with("\r\n") { 2 } else { 1 };
            before.truncate(before.len() - cut);
        }
    } else if ends_blank(&before) || before.is_empty() {
        // An empty line on both sides would double up.
        while let Some(rest) = after.strip_prefix("\r\n").or_else(|| after.strip_prefix('\n')) {
            after = rest;
        }
    }
    let new = format!("{before}{after}");
    let check = toml_text::lex(&new).map_err(|e| format!("the edit would not read back ({e}), a bug in prestissimo"))?;
    if find_prestissimo(&check)?.is_some() {
        return Err("the edit did not remove the table, a bug in prestissimo".into());
    }
    Ok(Some(format!("{bom}{new}")))
}

/// claude_desktop_config.json without `mcpServers.prestissimo`; None when it has none. The
/// separator between it and its neighbour goes with it; every other byte is kept, and the result
/// must read as the same JSON less that one entry. Malformed JSON is an error.
pub(crate) fn desktop_without_prestissimo(text: &str) -> Result<Option<String>, String> {
    let (bom, body) = split_bom(text);
    if body.trim().is_empty() {
        return Ok(None);
    }
    let parsed: Value = serde_json::from_str(body).map_err(|e| format!("it is not valid JSON ({e})"))?;
    if parsed.get("mcpServers").and_then(|s| s.get(SERVER_NAME)).is_none() {
        return Ok(None);
    }
    let mut expected = parsed.clone();
    if let Some(servers) = expected.get_mut("mcpServers").and_then(Value::as_object_mut) {
        servers.remove(SERVER_NAME);
    }
    const UNREADABLE: &str = "its layout could not be followed";
    let open = body.find('{').ok_or(UNREADABLE)?;
    let root = json_text::object(body, open).ok_or(UNREADABLE)?;
    let servers_at = root.members.iter().rev().find(|m| m.key == "mcpServers").ok_or(UNREADABLE)?.value.start;
    let servers = json_text::object(body, servers_at).ok_or(UNREADABLE)?;
    let k = servers.members.iter().rposition(|m| m.key == SERVER_NAME).ok_or(UNREADABLE)?;
    let range = if servers.members.len() == 1 {
        // The only server: `"mcpServers": {}` stays.
        servers.open + 1..servers.close
    } else if k > 0 {
        // After a neighbour: from the end of the neighbour's value (the comma and the layout go).
        servers.members[k - 1].value.end..servers.members[k].value.end
    } else {
        // The first of several: up to the next one's key.
        servers.members[0].key_start..servers.members[1].key_start
    };
    let new = splice(body, range, "");
    let reread: Value = serde_json::from_str(&new).map_err(|_| "the edit would not be valid JSON, a bug in prestissimo")?;
    if reread != expected {
        return Err("the edit would change more than prestissimo's entry".into());
    }
    Ok(Some(format!("{bom}{new}")))
}

// ---- the real PC ----

/// Every assistant's status on this PC: `claude mcp get`, the Codex and Claude Desktop configs,
/// and prestissimo-relay for claude.ai. Slow (it runs programs): the settings worker calls it.
pub(crate) fn system_statuses() -> Vec<(Assistant, Status)> {
    let places = Places::from_system();
    let mcp = mcp_exe_path().ok();
    let mut all: Vec<(Assistant, Status)> = [Assistant::ClaudeCode, Assistant::Codex, Assistant::ClaudeDesktop]
        .into_iter()
        .map(|a| (a, status(a, &places, mcp.as_deref(), &SystemRunner)))
        .collect();
    let web = match WebPlaces::from_system() {
        Ok(p) => web_status(&web_status_line(&p, &SystemPrograms, &SystemRunKey)),
        Err(e) => Status::Unknown(format!("{e:#}")),
    };
    all.push((Assistant::ClaudeWeb, web));
    all
}

/// Connects one assistant on this PC (claude.ai cannot be: see [`WEB_COMMAND`]).
pub(crate) fn system_connect(a: Assistant) -> Result<String, String> {
    let mcp = mcp_exe_path().map_err(|e| one_line(&format!("{e:#}")))?;
    connect_one(a, &Places::from_system(), &mcp, &SystemRunner, SystemTime::now())
}

/// Disconnects one assistant on this PC; for claude.ai that is `prestissimo connect claude-web
/// --remove` (every AI client connected through the relay is signed out).
pub(crate) fn system_disconnect(a: Assistant) -> Result<String, String> {
    if a == Assistant::ClaudeWeb {
        let places = WebPlaces::from_system().map_err(|e| one_line(&format!("{e:#}")))?;
        let mut out = Vec::new();
        remove_web(&places, &SystemPrograms, &SystemRunKey, &mut out).map_err(|e| one_line(&format!("{e:#}")))?;
        let text = String::from_utf8_lossy(&out).into_owned();
        // Its first line says what happened to the sign-ins; the Worker note follows.
        return Ok(text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("claude.ai is unlinked from this PC.").to_string());
    }
    disconnect_one(a, &Places::from_system(), &SystemRunner, SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::super::{codex_with_prestissimo, desktop_with_prestissimo};
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::time::{Duration, UNIX_EPOCH};

    const EXE: &str = r"C:\Users\Jane Doe\AppData\Local\Programs\prestissimo\prestissimo-mcp.exe";
    const GET_SAME: &str = "prestissimo:\n  Scope: User config (available in all your projects)\n  Status: Connected\n  Type: stdio\n  \
                            Command: C:\\Users\\Jane Doe\\AppData\\Local\\Programs\\prestissimo\\prestissimo-mcp.exe\n  Args: \n";

    /// `claude`, scripted: each run takes the next answer.
    struct Claude {
        answers: RefCell<VecDeque<(bool, String)>>,
        calls: RefCell<Vec<String>>,
    }

    impl Claude {
        fn new(answers: &[(bool, &str)]) -> Claude {
            Claude { answers: RefCell::new(answers.iter().map(|(ok, t)| (*ok, t.to_string())).collect()), calls: RefCell::new(Vec::new()) }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl Runner for Claude {
        fn run(&self, _program: &Path, args: &[&str]) -> Result<(bool, String)> {
            self.calls.borrow_mut().push(args.join(" "));
            Ok(self.answers.borrow_mut().pop_front().expect("ran more often than expected"))
        }
    }

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_797_033_600)
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("prestissimo-ai-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Places that all point into `dir`: nothing outside it is ever read or written.
    fn places_in(dir: &Path, installed: bool) -> Places {
        let codex_dir = dir.join(".codex");
        let desktop_dir = dir.join("Roaming").join("Claude");
        if installed {
            std::fs::create_dir_all(&codex_dir).unwrap();
            std::fs::create_dir_all(&desktop_dir).unwrap();
        }
        Places {
            claude: installed.then(|| dir.join("claude.cmd")),
            codex: None,
            codex_config: Some(codex_dir.join("config.toml")),
            desktop_dir: Some(desktop_dir),
            desktop_packaged: Vec::new(),
        }
    }

    #[test]
    fn disconnecting_gives_codexs_config_back_as_it_was() {
        let originals = [
            "",
            "model = \"o3\"\n",
            "# my settings\r\nmodel = \"o3\"\r\n\r\n[mcp_servers.other]\r\ncommand = \"other.exe\"\r\n",
            "\u{feff}[profiles.fast]\nmodel = \"o4-mini\"\n",
        ];
        for original in originals {
            let with = codex_with_prestissimo(original, EXE).unwrap().unwrap();
            assert!(codex_registered(&with).unwrap().is_some());
            let without = codex_without_prestissimo(&with).unwrap().expect("there is a table to remove");
            assert_eq!(without, original, "connect then disconnect is a no-op for {original:?}");
            assert_eq!(codex_without_prestissimo(&without).unwrap(), None, "nothing more to remove");
        }
        // A table in the middle, with a sub-table of its own and a comment about the next one.
        let text = "a = 1\n\n[mcp_servers.prestissimo]\ncommand = 'x.exe'\nargs = []\n\n[mcp_servers.prestissimo.env]\nK = \"v\"\n\n# the next one\n[b]\nc = 2\n";
        assert_eq!(codex_without_prestissimo(text).unwrap().unwrap(), "a = 1\n\n# the next one\n[b]\nc = 2\n");
        // Forms the editor leaves alone are errors, not guesses.
        assert!(codex_without_prestissimo("mcp_servers.prestissimo.command = \"x\"\n").is_err());
        assert!(codex_without_prestissimo("[mcp_servers]\nprestissimo = { command = \"x\" }\n").is_err());
    }

    #[test]
    fn disconnecting_gives_claude_desktops_config_back_as_it_was() {
        let originals = [
            "{\n  \"mcpServers\": {\n    \"other\": {\n      \"command\": \"other.exe\"\n    }\n  },\n  \"theme\": \"dark\"\n}\n",
            "{\"mcpServers\": {\"other\": {\"command\": \"o.exe\"}}, \"x\": 1}",
            "\u{feff}{\r\n\t\"mcpServers\": {\r\n\t\t\"a\": {\"command\": \"a.exe\"}\r\n\t}\r\n}\r\n",
        ];
        for original in originals {
            let with = desktop_with_prestissimo(original, EXE).unwrap().unwrap();
            assert!(desktop_registered(&with).unwrap().is_some());
            let without = desktop_without_prestissimo(&with).unwrap().expect("there is an entry to remove");
            assert_eq!(without, original, "connect then disconnect is a no-op for {original:?}");
        }
        // The first of several, and the only one.
        let first = "{\"mcpServers\": {\"prestissimo\": {\"command\": \"x\"}, \"b\": {}}}";
        assert_eq!(desktop_without_prestissimo(first).unwrap().unwrap(), "{\"mcpServers\": {\"b\": {}}}");
        let only = desktop_with_prestissimo("{}", EXE).unwrap().unwrap();
        let without: Value = serde_json::from_str(&desktop_without_prestissimo(&only).unwrap().unwrap()).unwrap();
        assert_eq!(without, serde_json::json!({ "mcpServers": {} }));
        assert_eq!(desktop_without_prestissimo("{\"mcpServers\": {}}").unwrap(), None);
        assert_eq!(desktop_without_prestissimo("").unwrap(), None);
        assert!(desktop_without_prestissimo("{ not json").is_err());
    }

    #[test]
    fn status_connect_and_disconnect_against_temporary_configs() {
        let dir = temp("cycle");
        let places = places_in(&dir, true);
        let mcp = Path::new(EXE);
        // Before: nothing is connected (Claude Code answers `mcp get` with a failure).
        let claude = Claude::new(&[(false, "No MCP server found")]);
        for a in [Assistant::ClaudeCode, Assistant::Codex, Assistant::ClaudeDesktop] {
            assert_eq!(status(a, &places, Some(mcp), &claude), Status::NotConnected, "{a:?}");
        }
        // A Codex config the user already has keeps every byte.
        let codex_config = places.codex_config.clone().unwrap();
        std::fs::write(&codex_config, "model = \"o3\"\n").unwrap();

        // Connect each.
        let claude = Claude::new(&[(false, "No MCP server found"), (true, "Added stdio MCP server prestissimo")]);
        let said = connect_one(Assistant::ClaudeCode, &places, mcp, &claude, now()).unwrap();
        assert!(said.starts_with("Claude Code: prestissimo is registered"), "{said}");
        assert_eq!(claude.calls(), ["mcp get prestissimo", format!("mcp add --scope user prestissimo -- {EXE}").as_str()]);
        let said = connect_one(Assistant::Codex, &places, mcp, &claude, now()).unwrap();
        assert!(said.starts_with("Codex: prestissimo is registered"), "{said}");
        let said = connect_one(Assistant::ClaudeDesktop, &places, mcp, &claude, now()).unwrap();
        assert!(said.starts_with("Restart Claude Desktop"), "{said}");
        let claude = Claude::new(&[(true, GET_SAME)]);
        for a in [Assistant::ClaudeCode, Assistant::Codex, Assistant::ClaudeDesktop] {
            assert_eq!(status(a, &places, Some(mcp), &claude), Status::Connected, "{a:?}");
        }
        // Another copy of prestissimo-mcp.exe counts as connected elsewhere.
        assert!(matches!(status(Assistant::Codex, &places, Some(Path::new(r"D:\other\prestissimo-mcp.exe")), &claude), Status::OtherCopy(_)));

        // Disconnect each.
        let claude = Claude::new(&[(true, GET_SAME), (true, "Removed MCP server prestissimo")]);
        let said = disconnect_one(Assistant::ClaudeCode, &places, &claude, now()).unwrap();
        assert!(said.starts_with("Claude Code: prestissimo is removed"), "{said}");
        assert_eq!(claude.calls(), ["mcp get prestissimo", "mcp remove --scope user prestissimo"]);
        let said = disconnect_one(Assistant::Codex, &places, &claude, now()).unwrap();
        assert!(said.starts_with("Codex: prestissimo is removed"), "{said}");
        assert_eq!(std::fs::read_to_string(&codex_config).unwrap(), "model = \"o3\"\n", "the user's config is back as it was");
        disconnect_one(Assistant::ClaudeDesktop, &places, &claude, now()).unwrap();
        let claude = Claude::new(&[(false, "No MCP server found")]);
        for a in [Assistant::ClaudeCode, Assistant::Codex, Assistant::ClaudeDesktop] {
            assert_eq!(status(a, &places, Some(mcp), &claude), Status::NotConnected, "{a:?}");
        }
        // Disconnecting again has nothing to do and says so.
        let claude = Claude::new(&[(false, "No MCP server found")]);
        assert!(disconnect_one(Assistant::ClaudeCode, &places, &claude, now()).unwrap().contains("Nothing to do"));
        assert!(disconnect_one(Assistant::Codex, &places, &claude, now()).unwrap().contains("Nothing to do"));
        // Every file written is inside the temporary folder, backups included.
        let backups = std::fs::read_dir(codex_config.parent().unwrap()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("prestissimo-backup")).count();
        assert_eq!(backups, 2, "one backup per edit of an existing config");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clients_that_are_not_installed_are_not_found_and_odd_configs_are_unknown() {
        let dir = temp("absent");
        let places = places_in(&dir, false);
        let claude = Claude::new(&[]);
        for a in [Assistant::ClaudeCode, Assistant::Codex, Assistant::ClaudeDesktop] {
            assert!(matches!(status(a, &places, Some(Path::new(EXE)), &claude), Status::NotFound(_)), "{a:?}");
        }
        assert!(disconnect_one(Assistant::ClaudeCode, &places, &claude, now()).is_err(), "no `claude` to ask");
        let places = places_in(&dir, true);
        std::fs::write(places.codex_config.as_ref().unwrap(), "mcp_servers.prestissimo.command = \"x\"\n").unwrap();
        assert!(matches!(status(Assistant::Codex, &places, Some(Path::new(EXE)), &claude), Status::Unknown(_)));
        let err = disconnect_one(Assistant::Codex, &places, &claude, now()).unwrap_err();
        assert!(err.contains("was left as it is"), "{err}");
        assert_eq!(std::fs::read_to_string(places.codex_config.as_ref().unwrap()).unwrap(), "mcp_servers.prestissimo.command = \"x\"\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_ai_status_comes_from_the_list_line_and_output_becomes_one_line() {
        assert_eq!(web_status("linked: https://prestissimo-relay-abc.workers.dev/mcp (1 sign-in)"), Status::Connected);
        assert_eq!(web_status("not set up: run `prestissimo connect claude-web`"), Status::NotConnected);
        assert!(matches!(web_status("set up, but this PC is not linked: is prestissimo-relay running?"), Status::Unknown(_)));
        assert!(Status::OtherCopy("x".into()).connected() && Status::Connected.connected() && !Status::NotConnected.connected());
        assert_eq!(summary(b"A: first\nB: second\n"), "B: second");
        assert_eq!(summary(b"Claude Code: run this:\n  claude mcp add x\n"), "Claude Code: run this: claude mcp add x");
        assert_eq!(summary(b""), "");
        assert_eq!(Assistant::ALL.map(Assistant::name), ["Claude Code", "Codex", "Claude Desktop", "claude.ai"]);
    }
}
