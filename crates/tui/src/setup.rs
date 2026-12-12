//! `am setup` and `am connect`: first-run setup for anyone.
//!
//! `am setup` asks for the Apple Music user token (the `media-user-token` cookie of
//! music.apple.com) with echo off, checks it with one cheap Apple request and saves it to
//! `%APPDATA%\amtui\user-token.txt`: written atomically, and readable only by the current user
//! from the moment the file exists. The token is never echoed, printed or logged, not even in
//! part; only the number of characters received is shown while it is pasted.
//!
//! `am connect <client>` registers am-mcp with Claude Code, Codex or Claude Desktop. Config files
//! are edited as text, so every byte outside amtui's own entry stays as it was (comments, order,
//! formatting); they are backed up first and replaced atomically. A config that is a symbolic
//! link is edited where the link points, so the link stays a link. Every function that edits a
//! file takes its path, so the tests only ever touch temporary folders.

use am_apple::TokenStatus;
use anyhow::{anyhow, bail, Context, Result};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::{json, Value};
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The name amtui's MCP server is registered under in every AI client.
pub const SERVER_NAME: &str = "amtui";
const APPLE_MUSIC_URL: &str = "https://music.apple.com";
/// Shorter input is certainly not a media-user-token (real ones run to several hundred characters).
const MIN_TOKEN_LEN: usize = 100;
/// Longer input is certainly not one either.
const MAX_TOKEN_LEN: usize = 8 * 1024;
/// The most input kept: room for a pasted cookie name or quotes around the value.
const INPUT_LIMIT: usize = MAX_TOKEN_LEN + 1024;
const COOKIE_PREFIX: &str = "media-user-token=";
/// Claude Desktop's config file name.
const DESKTOP_CONFIG: &str = "claude_desktop_config.json";

const SETUP_USAGE: &str = "\
Usage:
  am setup                 set up your Apple Music token: asks for it, checks it, saves it
  am setup --check         tell whether a token is set up and Apple Music accepts it
  am setup --token-stdin   read the token from standard input, for scripts
  am setup --no-check      save the token without asking Apple Music first (offline)
";

const CONNECT_USAGE: &str = "\
Usage:
  am connect claude-code      register amtui with Claude Code (every project)
  am connect codex            add amtui to Codex's config.toml
  am connect claude-desktop   add amtui to Claude Desktop's config
  am connect --list           show which AI clients are found and connected
";

const INTRO: &str = "\
amtui plays music with your own Apple Music subscription, so it needs your media-user-token:\r\n\
the sign-in cookie music.apple.com keeps after you sign in. To copy it, sign in at\r\n\
https://music.apple.com, open the browser's developer tools (F12), go to Application (Chrome,\r\n\
Edge) or Storage (Firefox, Safari), then Cookies, https://music.apple.com, and copy the Value\r\n\
of media-user-token. Treat it like a password: amtui keeps it where only your Windows account\r\n\
can read it.\r\n";

const NEXT_STEPS: &str = "
Next steps:
  am                        start the player (its first start syncs your library)
  am connect claude-code    let Claude Code control it (also: codex, claude-desktop)
  am connect --list         see which AI clients are connected
";

/// Runs `am setup ...` or `am connect ...`; `args` are the command-line arguments after `am`.
pub fn run(args: &[String]) -> Result<()> {
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    match args.first().map(String::as_str) {
        Some("setup") => setup_command(&rest),
        Some("connect") => connect_command(&rest),
        other => bail!("unknown command `{}`", other.unwrap_or("")),
    }
}

// ---------------------------------------------------------------------------------------------
// am setup
// ---------------------------------------------------------------------------------------------

/// Asks Apple Music about a token (a fake in tests).
type Checker<'a> = dyn Fn(&str) -> Result<TokenStatus> + 'a;

fn setup_command(args: &[&str]) -> Result<()> {
    let (mut check, mut from_stdin, mut ask_apple) = (false, false, true);
    for a in args {
        match *a {
            "--check" => check = true,
            "--token-stdin" => from_stdin = true,
            "--no-check" => ask_apple = false,
            "-h" | "--help" | "help" => {
                print!("{SETUP_USAGE}");
                return Ok(());
            }
            other => bail!("unknown option `{other}` for `am setup`\n\n{SETUP_USAGE}"),
        }
    }
    if check && (from_stdin || !ask_apple) {
        bail!("`--check` goes alone\n\n{SETUP_USAGE}");
    }
    let path = token_path()?;
    let mut out = io::stdout().lock();
    if check {
        return check_token(env_token(), &path, &mut out, &apple_check);
    }
    let checker: Option<&Checker<'_>> = if ask_apple { Some(&apple_check) } else { None };
    let stdin = io::stdin();
    if stdin.is_terminal() {
        // With a terminal on stdin the token is read with echo off; `--token-stdin` only skips
        // the explanation.
        let mut keys = TerminalKeys::raw()?;
        let saved = interactive_setup(&mut keys, &mut out, checker, &mut open_apple_music, &path, !from_stdin);
        drop(keys);
        if !saved? {
            return Ok(());
        }
    } else {
        // A script: `Get-Content token.txt | am setup --token-stdin`.
        setup_from_reader(&mut stdin.lock(), &mut out, checker, &path)?;
    }
    print_next_steps(&mut out, env_token().is_some())
}

/// Where the token is saved: `%APPDATA%\amtui\user-token.txt`, where am-apple reads it.
pub fn token_path() -> Result<PathBuf> {
    if std::env::var_os("APPDATA").is_none_or(|v| v.is_empty()) {
        bail!("APPDATA is not set, so there is nowhere to save the token");
    }
    Ok(am_apple::config_dir().join("user-token.txt"))
}

fn env_token() -> Option<Secret> {
    std::env::var("AM_USER_TOKEN").ok().filter(|t| !t.trim().is_empty()).map(Secret::from)
}

fn apple_check(token: &str) -> Result<TokenStatus> {
    am_apple::Client::with_user_token(token)?.check_user_token()
}

fn print_next_steps(out: &mut dyn Write, env_set: bool) -> Result<()> {
    if env_set {
        writeln!(
            out,
            "\nNote: AM_USER_TOKEN is set in your environment, and amtui uses it instead of the saved \
             file. Remove it to use the token you just saved."
        )?;
    }
    write!(out, "{NEXT_STEPS}")?;
    out.flush()?;
    Ok(())
}

/// A token in memory: Debug never shows it, and its bytes are overwritten when it goes away.
pub(crate) struct Secret(String);

impl Secret {
    fn with_capacity(n: usize) -> Secret {
        Secret(String::with_capacity(n))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Cuts the text to `len` bytes (a char boundary), zeroing what is cut off.
    fn truncate_zeroed(&mut self, len: usize) {
        if len >= self.0.len() || !self.0.is_char_boundary(len) {
            return;
        }
        // SAFETY: NUL bytes are valid UTF-8, and the cut is at a char boundary.
        unsafe {
            let bytes = self.0.as_mut_vec();
            for b in &mut bytes[len..] {
                std::ptr::write_volatile(b, 0);
            }
            bytes.truncate(len);
        }
    }
}

impl From<String> for Secret {
    fn from(s: String) -> Secret {
        Secret(s)
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.truncate_zeroed(0);
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// The token in `input`, or why it cannot be one. Surrounding space, the cookie's name in front
/// and quotes or a semicolon around the value (common copy slips) are dropped. The message never
/// contains any of the input.
pub(crate) fn clean_token(input: &str) -> Result<&str, String> {
    // Windows PowerShell 5.1 with UTF-8 output encoding starts piped input with a byte order
    // mark, which `trim` does not treat as space: `Get-Content token.txt | am setup --token-stdin`.
    let mut t = input.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if let Some(head) = t.get(..COOKIE_PREFIX.len()) {
        if head.eq_ignore_ascii_case(COOKIE_PREFIX) {
            t = t[COOKIE_PREFIX.len()..].trim_start();
        }
    }
    t = t.trim_end_matches(';').trim_end();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t = &t[1..t.len() - 1];
    }
    if t.is_empty() {
        return Err("Nothing was entered.".into());
    }
    if t.chars().any(char::is_whitespace) {
        return Err("The token has spaces or line breaks inside it. Copy only the Value of media-user-token, \
                    nothing around it."
            .into());
    }
    if !t.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("That has characters a media-user-token never has. Copy the Value of media-user-token again.".into());
    }
    if t.len() < MIN_TOKEN_LEN {
        return Err(format!(
            "That is too short for a media-user-token ({} characters; real ones have several hundred). \
             Copy the whole Value: double-click it, then Ctrl+C.",
            t.len()
        ));
    }
    if t.len() > MAX_TOKEN_LEN {
        return Err("That is too long for a media-user-token. Copy only the Value of media-user-token.".into());
    }
    Ok(t)
}

fn refused_message(status: u16) -> String {
    format!(
        "Apple Music refused this token (HTTP {status}): it is wrong or has expired. Copy it again from \
         music.apple.com (sign out and in again there if it keeps failing)."
    )
}

/// An error message with the token cut out, should anything ever have quoted it.
fn scrub(text: &str, token: &str) -> String {
    if token.is_empty() {
        text.to_string()
    } else {
        text.replace(token, "[token]")
    }
}

/// What one terminal event did to the hidden input.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Ignored,
    Changed,
    Done,
    Cancelled,
}

/// A line typed or pasted with echo off. Windows delivers a paste as one key event per character,
/// so a paste is simply fast typing. Backspace deletes, Ctrl+U starts over, Enter finishes, Esc
/// or Ctrl+C cancels.
pub(crate) struct HiddenLine {
    text: Secret,
    chars: usize,
    overflow: bool,
}

impl HiddenLine {
    pub(crate) fn new() -> HiddenLine {
        // Reserved up front, so the text never moves (and leaves no copies behind) while it grows.
        HiddenLine { text: Secret::with_capacity(INPUT_LIMIT), chars: 0, overflow: false }
    }

    pub(crate) fn chars(&self) -> usize {
        self.chars
    }

    pub(crate) fn feed(&mut self, ev: &Event) -> Step {
        match ev {
            Event::Paste(s) => {
                s.chars().for_each(|c| self.push(c));
                Step::Changed
            }
            Event::Key(k) if k.kind != KeyEventKind::Release => self.key(k),
            _ => Step::Ignored,
        }
    }

    fn key(&mut self, k: &KeyEvent) -> Step {
        // AltGr arrives as Ctrl+Alt: that is typing, not a shortcut.
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL) && !k.modifiers.contains(KeyModifiers::ALT);
        match k.code {
            KeyCode::Enter => Step::Done,
            KeyCode::Esc => Step::Cancelled,
            KeyCode::Char('c' | 'C') if ctrl => Step::Cancelled,
            KeyCode::Char('u' | 'U') if ctrl => {
                self.text.truncate_zeroed(0);
                self.chars = 0;
                self.overflow = false;
                Step::Changed
            }
            KeyCode::Char(_) if ctrl => Step::Ignored,
            KeyCode::Char(c) => {
                self.push(c);
                Step::Changed
            }
            KeyCode::Backspace => {
                if let Some(c) = self.text.as_str().chars().next_back() {
                    let len = self.text.as_str().len() - c.len_utf8();
                    self.text.truncate_zeroed(len);
                    self.chars -= 1;
                }
                Step::Changed
            }
            _ => Step::Ignored,
        }
    }

    fn push(&mut self, c: char) {
        if c.is_control() {
            return;
        }
        if self.text.as_str().len() + c.len_utf8() > INPUT_LIMIT {
            self.overflow = true;
            return;
        }
        self.text.0.push(c);
        self.chars += 1;
    }

    /// The text, and whether more arrived than was kept.
    pub(crate) fn finish(self) -> (Secret, bool) {
        (self.text, self.overflow)
    }
}

/// Where terminal events come from: the real terminal, or a script in tests.
pub(crate) trait Keys {
    /// The next event; blocks until there is one.
    fn next(&mut self) -> io::Result<Event>;
    /// Whether another event is already waiting. A paste is many events, and the character count
    /// is drawn once they have all arrived.
    fn more_waiting(&mut self) -> bool;
    /// Whether an event arrives within `wait` (blocking, no polling loop). Only used to take the
    /// rest of a paste that arrives in pieces.
    fn arrives_within(&mut self, wait: Duration) -> bool;
    /// Raw mode on or off. It is off while Apple Music is asked about the token, so Ctrl+C stops
    /// amtui as usual during a slow request (raw mode turns Ctrl+C into a plain key).
    fn set_raw(&mut self, raw: bool) -> io::Result<()>;
}

/// The real terminal, in raw mode (no echo, keys one at a time) from creation until it is dropped,
/// except while `set_raw(false)` holds.
struct TerminalKeys {
    raw: bool,
}

impl TerminalKeys {
    fn raw() -> Result<TerminalKeys> {
        crossterm::terminal::enable_raw_mode().context("switching the terminal to raw mode")?;
        Ok(TerminalKeys { raw: true })
    }
}

impl Keys for TerminalKeys {
    fn next(&mut self) -> io::Result<Event> {
        crossterm::event::read()
    }

    fn more_waiting(&mut self) -> bool {
        crossterm::event::poll(Duration::ZERO).unwrap_or(false)
    }

    fn arrives_within(&mut self, wait: Duration) -> bool {
        crossterm::event::poll(wait).unwrap_or(false)
    }

    fn set_raw(&mut self, raw: bool) -> io::Result<()> {
        if raw != self.raw {
            if raw {
                crossterm::terminal::enable_raw_mode()?;
            } else {
                crossterm::terminal::disable_raw_mode()?;
            }
            self.raw = raw;
        }
        Ok(())
    }
}

impl Drop for TerminalKeys {
    fn drop(&mut self) {
        if self.raw {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
}

/// How long a paste may pause between two of its pieces (the terminal hands a long one over in
/// chunks). Waited only after a paste was seen, never while idle.
const PASTE_SETTLE: Duration = Duration::from_millis(100);

/// Drops the events already waiting when a prompt is shown: keys pressed while amtui was busy,
/// the release of the key that answered the previous prompt, the tail of a paste. They were not
/// meant for the new prompt.
fn discard_waiting(keys: &mut dyn Keys) -> Result<()> {
    while keys.more_waiting() {
        keys.next().context("reading the terminal")?;
    }
    Ok(())
}

/// Takes the events waiting right after a key press. True when they hold more than key releases:
/// the key came in a burst, as in a paste, and then the rest of the burst is taken too, until it
/// stops arriving.
fn rest_of_burst(keys: &mut dyn Keys) -> Result<bool> {
    let mut burst = false;
    loop {
        while keys.more_waiting() {
            match keys.next().context("reading the terminal")? {
                Event::Key(k) if k.kind == KeyEventKind::Release => {}
                Event::Key(_) | Event::Paste(_) => burst = true,
                _ => {}
            }
        }
        if !burst || !keys.arrives_within(PASTE_SETTLE) {
            return Ok(burst);
        }
    }
}

fn draw_count(out: &mut dyn Write, n: usize) -> io::Result<()> {
    write!(out, "\r  {n:>5} characters received")?;
    out.flush()
}

/// Reads a hidden line: the text and whether it overflowed, or None when cancelled. Only the
/// number of characters received is ever drawn: once nothing more is waiting, so once per paste
/// however many key presses and releases it is.
pub(crate) fn read_hidden(keys: &mut dyn Keys, out: &mut dyn Write) -> Result<Option<(Secret, bool)>> {
    let mut line = HiddenLine::new();
    // The count on screen is out of date.
    let mut dirty = false;
    loop {
        let ev = keys.next().context("reading the terminal")?;
        match line.feed(&ev) {
            Step::Ignored => {}
            Step::Changed => dirty = true,
            Step::Done => {
                draw_count(out, line.chars())?;
                write!(out, "\r\n")?;
                out.flush()?;
                return Ok(Some(line.finish()));
            }
            Step::Cancelled => {
                write!(out, "\r\n")?;
                out.flush()?;
                return Ok(None);
            }
        }
        // Checked after ignored events too: a pasted character's release (and the releases of
        // Ctrl and V) still follow its press, so the last press never finds the queue empty.
        if dirty && !keys.more_waiting() {
            draw_count(out, line.chars())?;
            dirty = false;
        }
    }
}

/// A yes/no answer: y for yes; n, Enter or Esc for no; None when Ctrl+C cancels. A key that
/// comes in a burst with others (a paste, often the token itself) is no answer: the whole burst
/// is dropped and the question stands.
pub(crate) fn read_yes_no(keys: &mut dyn Keys, out: &mut dyn Write) -> Result<Option<bool>> {
    loop {
        let k = match keys.next().context("reading the terminal")? {
            Event::Key(k) if k.kind != KeyEventKind::Release => k,
            Event::Paste(_) => {
                rest_of_burst(keys)?;
                write!(out, "\r\nThat was a paste, so it was ignored. Press y or n: ")?;
                out.flush()?;
                continue;
            }
            _ => continue,
        };
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL) && !k.modifiers.contains(KeyModifiers::ALT);
        if ctrl && matches!(k.code, KeyCode::Char('c' | 'C')) {
            write!(out, "\r\n")?;
            return Ok(None);
        }
        if rest_of_burst(keys)? {
            write!(out, "\r\nThat was a paste, so it was ignored. Press y or n: ")?;
            out.flush()?;
            continue;
        }
        let yes = match k.code {
            KeyCode::Char('y' | 'Y') if !ctrl => true,
            KeyCode::Char('n' | 'N') if !ctrl => false,
            KeyCode::Enter | KeyCode::Esc => false,
            _ => continue,
        };
        write!(out, "{}\r\n", if yes { "yes" } else { "no" })?;
        out.flush()?;
        return Ok(Some(yes));
    }
}

fn cancelled(out: &mut dyn Write) -> Result<bool> {
    write!(out, "Cancelled; nothing was saved.\r\n")?;
    out.flush()?;
    Ok(false)
}

/// The interactive `am setup`: explains the token, offers to open music.apple.com, reads the
/// token hidden, checks it (unless `check` is None) and saves it. Asks again after input that
/// cannot be a token or that Apple refuses. True when a token was saved, false when cancelled.
/// Lines end in CR LF because the terminal is in raw mode.
pub(crate) fn interactive_setup(
    keys: &mut dyn Keys,
    out: &mut dyn Write,
    check: Option<&Checker<'_>>,
    open_browser: &mut dyn FnMut() -> Result<()>,
    path: &Path,
    intro: bool,
) -> Result<bool> {
    if intro {
        write!(out, "\r\nApple Music token setup\r\n\r\n{INTRO}\r\n")?;
        if path.exists() {
            write!(out, "A token is already saved; a new one that works replaces it.\r\n\r\n")?;
        }
        write!(out, "Open {APPLE_MUSIC_URL} in your browser now? [y/N] ")?;
        out.flush()?;
        discard_waiting(keys)?;
        match read_yes_no(keys, out)? {
            None => return cancelled(out),
            Some(true) => {
                if let Err(e) = open_browser() {
                    write!(out, "Could not open the browser ({e:#}). Go to {APPLE_MUSIC_URL} yourself.\r\n")?;
                }
            }
            Some(false) => {}
        }
    }
    loop {
        write!(out, "\r\nPaste the token and press Enter. It stays hidden; Esc cancels.\r\n")?;
        out.flush()?;
        // The hidden input starts empty: nothing typed or pasted before this prompt goes in.
        discard_waiting(keys)?;
        let Some((input, overflow)) = read_hidden(keys, out)? else { return cancelled(out) };
        if overflow {
            write!(out, "That is too long for a media-user-token. Copy only the Value of media-user-token.\r\n")?;
            continue;
        }
        let token = match clean_token(input.as_str()) {
            Ok(t) => t,
            Err(why) => {
                write!(out, "{why}\r\n")?;
                continue;
            }
        };
        if let Some(check) = check {
            write!(out, "Checking the token with Apple Music (Ctrl+C stops)...\r\n")?;
            out.flush()?;
            // Out of raw mode while Apple is asked: on a slow network that can take a minute, and
            // Ctrl+C must stop amtui meanwhile. Nothing is saved yet, so stopping is harmless.
            // Best effort: should it fail, the check still runs.
            let _ = keys.set_raw(false);
            let answer = check(token);
            keys.set_raw(true).context("switching the terminal back to raw mode")?;
            match answer {
                Ok(TokenStatus::Valid { storefront }) => {
                    write!(out, "Apple Music accepts it (storefront: {storefront}).\r\n")?;
                }
                Ok(TokenStatus::Refused { status }) => {
                    write!(out, "{}\r\n", refused_message(status))?;
                    continue;
                }
                Err(e) => {
                    let why = scrub(&format!("{e:#}"), token);
                    write!(out, "Could not ask Apple Music about it: {why}\r\nSave it without checking? [y/N] ")?;
                    out.flush()?;
                    discard_waiting(keys)?;
                    if read_yes_no(keys, out)? != Some(true) {
                        write!(out, "Nothing was saved. Run `am setup` again when you are online.\r\n")?;
                        out.flush()?;
                        return Ok(false);
                    }
                }
            }
        }
        save_token(path, token)?;
        write!(out, "Saved to {} (only your Windows account can read it).\r\n", path.display())?;
        out.flush()?;
        return Ok(true);
    }
}

/// `am setup` with the token on standard input (a pipe or a file, not a terminal).
pub(crate) fn setup_from_reader(input: &mut dyn Read, out: &mut dyn Write, check: Option<&Checker<'_>>, path: &Path) -> Result<()> {
    let mut bytes = Vec::with_capacity(INPUT_LIMIT + 1);
    input.take(INPUT_LIMIT as u64 + 1).read_to_end(&mut bytes).context("reading the token from standard input")?;
    let text = Secret::from(String::from_utf8(bytes).map_err(|_| anyhow!("The token on standard input is not text."))?);
    if text.as_str().len() > INPUT_LIMIT {
        bail!("That is too long for a media-user-token. Copy only the Value of media-user-token.");
    }
    let token = clean_token(text.as_str()).map_err(|why| anyhow!(why))?;
    if let Some(check) = check {
        let status = check(token).map_err(|e| anyhow!("Could not ask Apple Music about the token: {}", scrub(&format!("{e:#}"), token)))?;
        match status {
            TokenStatus::Valid { storefront } => writeln!(out, "Apple Music accepts the token (storefront: {storefront}).")?,
            TokenStatus::Refused { status } => bail!("{}", refused_message(status)),
        }
    }
    save_token(path, token)?;
    writeln!(out, "Saved to {} (only your Windows account can read it).", path.display())?;
    Ok(())
}

/// `am setup --check`: where the token comes from and whether Apple Music accepts it. An error
/// when there is none or it does not work. `env` is AM_USER_TOKEN, which wins over the file.
pub(crate) fn check_token(env: Option<Secret>, path: &Path, out: &mut dyn Write, check: &Checker<'_>) -> Result<()> {
    let token = match env {
        Some(t) => {
            writeln!(out, "Token: from the AM_USER_TOKEN environment variable (it wins over {}).", path.display())?;
            t
        }
        None => {
            let text = match fs::read(path) {
                Ok(bytes) => Secret::from(String::from_utf8(bytes).map_err(|_| anyhow!("{} is not text. Run `am setup`.", path.display()))?),
                Err(e) if e.kind() == io::ErrorKind::NotFound => bail!("No Apple Music token is set up. Run `am setup`."),
                Err(e) => return Err(anyhow!(e).context(format!("reading {}", path.display()))),
            };
            writeln!(out, "Token: saved in {}", path.display())?;
            match private::is_owner_only(path) {
                Ok(true) => writeln!(out, "Only your Windows account can read it.")?,
                Ok(false) => writeln!(
                    out,
                    "Other accounts on this PC may be able to read it: run `am setup` to save it again so only you can."
                )?,
                Err(_) => {}
            }
            text
        }
    };
    // amtui uses the token trimmed and nothing else, so that is what is checked.
    let t = token.as_str().trim();
    match clean_token(t) {
        Err(why) => bail!("The token does not look like a media-user-token. {why} Run `am setup`."),
        Ok(clean) if clean != t => {
            bail!("The token has extra text around it (the cookie's name, quotes or a semicolon). Run `am setup` to save it cleanly.")
        }
        Ok(_) => {}
    }
    writeln!(out, "Checking it with Apple Music...")?;
    out.flush()?;
    match check(t) {
        Ok(TokenStatus::Valid { storefront }) => {
            writeln!(out, "Apple Music accepts it (storefront: {storefront}).")?;
            Ok(())
        }
        Ok(TokenStatus::Refused { status }) => {
            bail!("Apple Music refused the token (HTTP {status}): it is wrong or has expired. Run `am setup` to save a new one.")
        }
        Err(e) => bail!("Could not ask Apple Music about the token: {}", scrub(&format!("{e:#}"), t)),
    }
}

/// Saves the token: a new file that only the current user can open (from its creation on), its
/// bytes flushed to disk, then renamed over the old one.
pub(crate) fn save_token(path: &Path, token: &str) -> Result<()> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).ok_or_else(|| anyhow!("{} has no folder", path.display()))?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = temp_sibling(path);
    let written = (|| -> io::Result<()> {
        let mut f = private::create_new(&tmp)?;
        f.write_all(token.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.with_context(|| format!("saving the token to {}", path.display()))
}

fn open_apple_music() -> Result<()> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                window: *mut c_void,
                operation: *const u16,
                file: *const u16,
                parameters: *const u16,
                directory: *const u16,
                show: i32,
            ) -> *mut c_void;
        }
        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        let url: Vec<u16> = format!("{APPLE_MUSIC_URL}\0").encode_utf16().collect();
        // SAFETY: NUL-terminated strings that outlive the call; 1 is SW_SHOWNORMAL.
        let r = unsafe { ShellExecuteW(std::ptr::null_mut(), operation.as_ptr(), url.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
        if (r as isize) <= 32 {
            bail!("Windows answered {}", r as isize);
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open").arg(APPLE_MUSIC_URL).spawn().context("starting xdg-open")?;
        Ok(())
    }
}

/// Files only the current user can open.
#[cfg(windows)]
pub(crate) mod private {
    use std::ffi::{c_void, OsStr};
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;

    type Handle = *mut c_void;

    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const SecurityAttributes,
            disposition: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        fn GetTokenInformation(token: Handle, class: u32, info: *mut c_void, length: u32, returned: *mut u32) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, text: *mut *mut u16) -> i32;
        fn ConvertStringSidToSidW(text: *const u16, sid: *mut *mut c_void) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor: *mut c_void,
            revision: u32,
            info: u32,
            text: *mut *mut u16,
            length: *mut u32,
        ) -> i32;
        fn GetFileSecurityW(name: *const u16, info: u32, descriptor: *mut c_void, length: u32, needed: *mut u32) -> i32;
    }

    const GENERIC_WRITE: u32 = 0x4000_0000;
    const CREATE_NEW: u32 = 1;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER: u32 = 1;
    const SDDL_REVISION_1: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x4;

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    /// Copies a LocalAlloc'd, NUL-terminated UTF-16 string and frees it.
    ///
    /// # Safety
    /// `p` is such a string, owned by the caller.
    unsafe fn take_wide(p: *mut u16) -> String {
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
        LocalFree(p.cast());
        s
    }

    /// The current user's SID as text (S-1-5-21-...).
    pub fn user_sid() -> io::Result<String> {
        // SAFETY: out pointers to locals; the token handle and the SID string are released here.
        unsafe {
            let mut token: Handle = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut needed = 0u32;
            GetTokenInformation(token, TOKEN_USER, std::ptr::null_mut(), 0, &mut needed);
            // u64 cells: TOKEN_USER holds pointers and must be aligned for them.
            let mut buf = vec![0u64; (needed as usize).div_ceil(8).max(4)];
            let ok = GetTokenInformation(token, TOKEN_USER, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut needed);
            let err = io::Error::last_os_error();
            CloseHandle(token);
            if ok == 0 {
                return Err(err);
            }
            // TOKEN_USER starts with SID_AND_ATTRIBUTES, whose first field is the SID pointer.
            let sid = *(buf.as_ptr() as *const *mut c_void);
            let mut text: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(sid, &mut text) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(take_wide(text))
        }
    }

    /// The access list of amtui's token file: the current user, full control, and nobody else;
    /// nothing inherited from the folder (P).
    pub fn owner_only_sddl() -> io::Result<String> {
        Ok(format!("D:P(A;;FA;;;{})", user_sid()?))
    }

    /// Creates a new file (an error if it exists) that only the current user can open, from the
    /// moment it exists.
    pub fn create_new(path: &Path) -> io::Result<File> {
        let sddl = wide(OsStr::new(&owner_only_sddl()?));
        let name = wide(path.as_os_str());
        // SAFETY: NUL-terminated strings and a descriptor that outlive the calls; the descriptor
        // is freed here and the handle is owned by the returned File.
        unsafe {
            let mut sd: *mut c_void = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) == 0 {
                return Err(io::Error::last_os_error());
            }
            let sa = SecurityAttributes { length: std::mem::size_of::<SecurityAttributes>() as u32, descriptor: sd, inherit: 0 };
            let h = CreateFileW(name.as_ptr(), GENERIC_WRITE, 0, &sa, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, std::ptr::null_mut());
            let err = io::Error::last_os_error();
            LocalFree(sd);
            if h as isize == -1 {
                return Err(err);
            }
            Ok(File::from_raw_handle(h))
        }
    }

    /// A file's access list as SDDL, for example `D:P(A;;FA;;;S-1-5-21-...)`.
    pub fn dacl_sddl(path: &Path) -> io::Result<String> {
        let name = wide(path.as_os_str());
        // SAFETY: out pointers to locals and a buffer of the size asked for; the string is freed.
        unsafe {
            let mut needed = 0u32;
            GetFileSecurityW(name.as_ptr(), DACL_SECURITY_INFORMATION, std::ptr::null_mut(), 0, &mut needed);
            if needed == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
            if GetFileSecurityW(name.as_ptr(), DACL_SECURITY_INFORMATION, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut needed) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut text: *mut u16 = std::ptr::null_mut();
            if ConvertSecurityDescriptorToStringSecurityDescriptorW(
                buf.as_mut_ptr().cast(),
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(take_wide(text))
        }
    }

    /// A SID written in SDDL, as S-1-... text or as an alias such as `SY` or `LA` (the built-in
    /// Administrator), in S-1-... form.
    pub fn canonical_sid(text: &str) -> io::Result<String> {
        let name = wide(OsStr::new(text));
        // SAFETY: a NUL-terminated string and out pointers to locals; both allocations are freed.
        unsafe {
            let mut sid: *mut c_void = std::ptr::null_mut();
            if ConvertStringSidToSidW(name.as_ptr(), &mut sid) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut out: *mut u16 = std::ptr::null_mut();
            let ok = ConvertSidToStringSidW(sid, &mut out);
            let err = io::Error::last_os_error();
            LocalFree(sid);
            if ok == 0 {
                return Err(err);
            }
            Ok(take_wide(out))
        }
    }

    /// Whether an SDDL trustee (a SID or an alias) is the account `me` (S-1-... text).
    pub fn is_sid(trustee: &str, me: &str) -> bool {
        trustee == me || canonical_sid(trustee).is_ok_and(|s| s == me)
    }

    /// Whether only the current user can open the file.
    pub fn is_owner_only(path: &Path) -> io::Result<bool> {
        let me = user_sid()?;
        Ok(super::owner_only(&dacl_sddl(path)?, &|trustee| is_sid(trustee, &me)))
    }
}

/// Files only the current user can open.
#[cfg(unix)]
pub(crate) mod private {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    pub fn create_new(path: &Path) -> io::Result<File> {
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
    }

    pub fn is_owner_only(path: &Path) -> io::Result<bool> {
        Ok(std::fs::metadata(path)?.permissions().mode() & 0o077 == 0)
    }
}

/// Whether an SDDL access list (`D:` part) lets exactly one account do everything, with nothing
/// inherited, and `is_me` says that account is the current user. Windows writes some accounts as
/// an alias instead of a SID (`LA` for the built-in Administrator), so `is_me` gets the trustee
/// as written.
pub(crate) fn owner_only(sddl: &str, is_me: &dyn Fn(&str) -> bool) -> bool {
    let Some(rest) = sddl.strip_prefix("D:") else { return false };
    let (flags, aces) = rest.split_at(rest.find('(').unwrap_or(rest.len()));
    let Some(trustee) = aces.strip_prefix("(A;;FA;;;").and_then(|a| a.strip_suffix(')')) else { return false };
    flags.contains('P') && !trustee.is_empty() && !trustee.contains(['(', ')', ';']) && is_me(trustee)
}

// ---------------------------------------------------------------------------------------------
// Files: atomic replacement and backups
// ---------------------------------------------------------------------------------------------

/// A not-yet-existing name next to `path` for a file that is about to replace it.
fn temp_sibling(path: &Path) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.{}-{}.amtui-tmp", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
}

/// The file `path` names: `path` itself or, when it is a symbolic link (a dotfile manager's, a
/// synced folder's), the file the link points to, following a chain of links. That file is the
/// one to back up and replace: renaming a new file over the link itself would turn the link into
/// a plain file and leave the real one stale. A missing file (or a link to one) is returned as
/// the path where it would be.
pub(crate) fn real_file(path: &Path) -> Result<PathBuf> {
    follow_links(path, &|p| match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => fs::read_link(p).map(Some),
        Ok(_) => Ok(None),
        Err(e) => Err(e),
    })
}

/// [`real_file`] with the reading of links given: `link_target` is a link's target as stored
/// (relative targets are relative to the link's folder), None for a path that is not a link.
fn follow_links(path: &Path, link_target: &dyn Fn(&Path) -> io::Result<Option<PathBuf>>) -> Result<PathBuf> {
    let mut p = path.to_path_buf();
    for _ in 0..40 {
        match link_target(&p) {
            Ok(Some(target)) => {
                p = match p.parent() {
                    Some(dir) if target.is_relative() => dir.join(target),
                    _ => target,
                };
            }
            Ok(None) => return Ok(p),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(p),
            Err(e) => return Err(anyhow!(e).context(format!("reading {}", p.display()))),
        }
    }
    bail!("{} is a chain of too many links", path.display())
}

/// Replaces the file `path` names (see [`real_file`]) with `bytes`: a temporary file next to it,
/// flushed to disk, renamed over it. Readers see the old file or the new one, never half of one;
/// a failure leaves no temp file; a link stays a link.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let path = &real_file(path)?;
    let tmp = temp_sibling(path);
    let written = (|| -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.with_context(|| format!("writing {}", path.display()))
}

/// "YYYYMMDD-HHMMSS" in UTC.
pub(crate) fn utc_stamp(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Writes `bytes` (the file's current content) to `<name>.amtui-backup-<UTC time>` next to
/// `path`, never over an existing backup.
pub(crate) fn backup(path: &Path, bytes: &[u8], now: SystemTime) -> Result<PathBuf> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stamp = utc_stamp(now);
    for n in 0..1000 {
        let suffix = if n == 0 { String::new() } else { format!("-{n}") };
        let candidate = path.with_file_name(format!("{name}.amtui-backup-{stamp}{suffix}"));
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(mut f) => {
                f.write_all(bytes).and_then(|_| f.sync_all()).with_context(|| format!("writing {}", candidate.display()))?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(anyhow!(e).context(format!("writing {}", candidate.display()))),
        }
    }
    bail!("too many backups of {} this second", path.display())
}

/// A config file's text and whether it exists (a missing file is empty text).
fn read_config(path: &Path) -> Result<(String, bool)> {
    match fs::read(path) {
        Ok(bytes) => Ok((String::from_utf8(bytes).map_err(|_| anyhow!("{} is not UTF-8 text, so it was left as it is", path.display()))?, true)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((String::new(), false)),
        Err(e) => Err(anyhow!(e).context(format!("reading {}", path.display()))),
    }
}

fn split_bom(text: &str) -> (&str, &str) {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    }
}

fn newline_of(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn splice(text: &str, range: std::ops::Range<usize>, with: &str) -> String {
    let mut s = String::with_capacity(text.len() + with.len());
    s.push_str(&text[..range.start]);
    s.push_str(with);
    s.push_str(&text[range.end..]);
    s
}

/// Whether two Windows paths name the same file (case, slashes and quotes aside).
pub(crate) fn same_path(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> String {
        let s = s.trim().trim_matches('"').replace('/', "\\");
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_lowercase()
    }
    norm(a) == norm(b)
}

fn clip(s: &str, n: usize) -> String {
    let s = s.trim();
    let mut c: String = s.chars().take(n).collect();
    if c.len() < s.len() {
        c.push_str("...");
    }
    c
}

/// Text without ANSI escape sequences (colours in a CLI's output).
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn path_text(p: &Path) -> Result<String> {
    p.to_str().map(str::to_string).ok_or_else(|| anyhow!("{} is not a Unicode path", p.display()))
}

// ---------------------------------------------------------------------------------------------
// am connect
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AiClient {
    ClaudeCode,
    Codex,
    ClaudeDesktop,
}

impl AiClient {
    pub(crate) fn parse(s: &str) -> Option<AiClient> {
        match s.to_ascii_lowercase().as_str() {
            "claude-code" | "claudecode" | "claude" => Some(AiClient::ClaudeCode),
            "codex" => Some(AiClient::Codex),
            "claude-desktop" | "claudedesktop" | "desktop" => Some(AiClient::ClaudeDesktop),
            _ => None,
        }
    }
}

/// Where the AI clients' programs and settings are.
#[derive(Clone, Debug, Default)]
pub(crate) struct Places {
    /// `claude` on PATH.
    pub claude: Option<PathBuf>,
    /// `codex` on PATH.
    pub codex: Option<PathBuf>,
    /// Codex's config.toml (`%CODEX_HOME%` or `~\.codex`).
    pub codex_config: Option<PathBuf>,
    /// `%APPDATA%\Claude`, Claude Desktop's folder.
    pub desktop_dir: Option<PathBuf>,
    /// Existing configs of a Microsoft Store (MSIX) Claude Desktop, which sees its own copy of
    /// `%APPDATA%`.
    pub desktop_packaged: Vec<PathBuf>,
}

impl Places {
    fn from_system() -> Places {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).filter(|h| !h.is_empty()).map(PathBuf::from);
        let local = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(PathBuf::from);
        Places {
            claude: find_program("claude", &path, &pathext),
            codex: find_program("codex", &path, &pathext),
            codex_config: codex_config_path(std::env::var_os("CODEX_HOME"), home),
            desktop_dir: std::env::var_os("APPDATA").filter(|v| !v.is_empty()).map(|a| PathBuf::from(a).join("Claude")),
            desktop_packaged: local.map(|l| packaged_desktop_configs(&l)).unwrap_or_default(),
        }
    }
}

/// A program on PATH, trying each PATHEXT extension (`claude.cmd` from npm, `claude.exe`...).
pub(crate) fn find_program(name: &str, path_var: &OsStr, pathext: &str) -> Option<PathBuf> {
    let exts: Vec<String> = pathext.split(';').map(str::trim).filter(|e| !e.is_empty()).map(str::to_ascii_lowercase).collect();
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for ext in &exts {
            let p = dir.join(format!("{name}{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Codex's config.toml: in `CODEX_HOME` when that is set, else in `~\.codex`.
pub(crate) fn codex_config_path(codex_home: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    let dir = match codex_home.filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => home?.join(".codex"),
    };
    Some(dir.join("config.toml"))
}

/// The config files of Microsoft Store installs of Claude Desktop under `%LOCALAPPDATA%`.
pub(crate) fn packaged_desktop_configs(local_app_data: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(local_app_data.join("Packages")) else { return Vec::new() };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("Claude_"))
        .map(|e| e.path().join("LocalCache").join("Roaming").join("Claude").join(DESKTOP_CONFIG))
        .filter(|p| p.is_file())
        .collect();
    found.sort();
    found
}

/// am-mcp.exe next to the running am.exe.
fn am_mcp_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("finding am.exe")?;
    let dir = exe.parent().ok_or_else(|| anyhow!("am.exe has no folder"))?;
    let mcp = dir.join(format!("am-mcp{}", std::env::consts::EXE_SUFFIX));
    if !mcp.is_file() {
        bail!(
            "am-mcp.exe is not next to am.exe in {}. Build it with `.\\build.ps1 build --release`, or install \
             amtui with install.ps1, which puts them together.",
            dir.display()
        );
    }
    Ok(mcp)
}

fn connect_command(args: &[&str]) -> Result<()> {
    let mut out = io::stdout().lock();
    match args {
        [] | ["-h" | "--help" | "help"] => {
            write!(out, "{CONNECT_USAGE}")?;
            Ok(())
        }
        ["--list" | "list"] => {
            let mcp = am_mcp_path();
            if let Err(e) = &mcp {
                writeln!(out, "{e:#}\n")?;
            }
            list_clients(&mut out, &Places::from_system(), mcp.ok().as_deref(), &SystemRunner)
        }
        [name] => {
            let client = AiClient::parse(name).ok_or_else(|| anyhow!("unknown AI client `{name}`\n\n{CONNECT_USAGE}"))?;
            let mcp = am_mcp_path()?;
            connect(client, &mcp, &Places::from_system(), &SystemRunner, SystemTime::now(), &mut out)
        }
        _ => bail!("`am connect` takes one AI client\n\n{CONNECT_USAGE}"),
    }
}

/// Registers `mcp` (am-mcp.exe) with one AI client.
pub(crate) fn connect(client: AiClient, mcp: &Path, places: &Places, runner: &dyn Runner, now: SystemTime, out: &mut dyn Write) -> Result<()> {
    match client {
        AiClient::ClaudeCode => connect_claude_code(runner, places.claude.as_deref(), mcp, out),
        AiClient::Codex => {
            let config = places.codex_config.as_ref().ok_or_else(|| anyhow!("cannot tell where Codex keeps its settings: set CODEX_HOME"))?;
            if places.codex.is_none() && !config.parent().is_some_and(Path::is_dir) {
                writeln!(out, "Codex does not seem to be installed yet; its config will be ready when it is.")?;
            }
            connect_codex(config, mcp, now, out)
        }
        AiClient::ClaudeDesktop => {
            let dir = places.desktop_dir.as_ref().ok_or_else(|| anyhow!("APPDATA is not set, so Claude Desktop's config cannot be found"))?;
            if !dir.is_dir() && places.desktop_packaged.is_empty() {
                writeln!(out, "Claude Desktop does not seem to be installed yet; its config will be ready when it is.")?;
            }
            connect_desktop(&dir.join(DESKTOP_CONFIG), mcp, now, out)?;
            for packaged in &places.desktop_packaged {
                connect_desktop(packaged, mcp, now, out)?;
            }
            writeln!(out, "Restart Claude Desktop (quit it from the tray icon, then open it again) to load amtui.")?;
            Ok(())
        }
    }
}

/// Runs a program to its end (a fake in tests: the real `claude` is never run by them).
pub(crate) trait Runner {
    /// Whether the program succeeded, and its output (stdout, then stderr).
    fn run(&self, program: &Path, args: &[&str]) -> Result<(bool, String)>;
}

struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, program: &Path, args: &[&str]) -> Result<(bool, String)> {
        let out = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("running {}", program.display()))?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        Ok((out.status.success(), text))
    }
}

/// What Claude Code knows about a server named amtui.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClaudeCodeState {
    Missing,
    Registered { command: Option<String>, user_scope: bool },
}

/// Asks `claude mcp get amtui`.
pub(crate) fn claude_code_state(runner: &dyn Runner, claude: &Path) -> Result<ClaudeCodeState> {
    let (ok, text) = runner.run(claude, &["mcp", "get", SERVER_NAME])?;
    if !ok {
        return Ok(ClaudeCodeState::Missing);
    }
    let text = strip_ansi(&text);
    let field = |name: &str| text.lines().find_map(|l| l.trim().strip_prefix(name).map(|v| v.trim().to_string()));
    let user_scope = field("Scope:").is_some_and(|s| s.to_ascii_lowercase().starts_with("user"));
    Ok(ClaudeCodeState::Registered { command: field("Command:").filter(|c| !c.is_empty()), user_scope })
}

/// `am connect claude-code`: `claude mcp add --scope user amtui -- <am-mcp.exe>` unless it is
/// there already; with `claude` not on PATH, the command to run later. `claude mcp get` shows the
/// entry that wins in the current folder, so an entry of this folder only (local or project
/// scope) hides whether a user-scope one exists: then the user-scope one is added anyway, and
/// Claude Code's "already exists" answer means it is there.
pub(crate) fn connect_claude_code(runner: &dyn Runner, claude: Option<&Path>, mcp: &Path, out: &mut dyn Write) -> Result<()> {
    let exe = path_text(mcp)?;
    let add_line = format!("claude mcp add --scope user {SERVER_NAME} -- \"{exe}\"");
    let Some(claude) = claude else {
        writeln!(out, "Claude Code: `claude` is not on PATH. Once Claude Code is installed, run:\n  {add_line}")?;
        return Ok(());
    };
    let mut folder_only = false;
    match claude_code_state(runner, claude)? {
        ClaudeCodeState::Registered { command: Some(c), user_scope: true } if same_path(&c, &exe) => {
            writeln!(out, "Claude Code: amtui is already registered for every project with this am-mcp.exe. Nothing to do.")?;
            return Ok(());
        }
        ClaudeCodeState::Registered { command: Some(c), user_scope: false } if same_path(&c, &exe) => {
            writeln!(
                out,
                "Claude Code: amtui runs this am-mcp.exe in this folder only (local or project scope); adding it for every project."
            )?;
            folder_only = true;
        }
        ClaudeCodeState::Registered { user_scope: true, command } => {
            writeln!(out, "Claude Code: amtui runs {} now; pointing it at this am-mcp.exe.", command.as_deref().unwrap_or("another program"))?;
            let (ok, text) = runner.run(claude, &["mcp", "remove", "--scope", "user", SERVER_NAME])?;
            if !ok {
                bail!("`claude mcp remove --scope user {SERVER_NAME}` failed: {}", clip(&strip_ansi(&text), 400));
            }
        }
        ClaudeCodeState::Registered { user_scope: false, command } => bail!(
            "Claude Code has an amtui server for this folder (local or project scope) that runs {}. Remove it \
             with `claude mcp remove {SERVER_NAME}` here, then run `am connect claude-code` again.",
            command.as_deref().unwrap_or("another program")
        ),
        ClaudeCodeState::Missing => {}
    }
    let (ok, text) = runner.run(claude, &["mcp", "add", "--scope", "user", SERVER_NAME, "--", &exe])?;
    if !ok {
        let text = strip_ansi(&text);
        if folder_only && text.to_ascii_lowercase().contains("already exists") {
            writeln!(
                out,
                "Claude Code: amtui is registered for every project too (user scope), behind this folder's own entry. \
                 To see or update which am-mcp.exe that one runs, run `am connect claude-code` from another folder."
            )?;
            return Ok(());
        }
        bail!("`claude mcp add` failed: {}\nRun it yourself:\n  {add_line}", clip(&text, 400));
    }
    writeln!(out, "Claude Code: amtui is registered for every project. Start a new Claude Code session to use it.")?;
    Ok(())
}

/// `am connect codex`: adds or updates `[mcp_servers.amtui]` in `config` (created if missing).
pub(crate) fn connect_codex(config: &Path, mcp: &Path, now: SystemTime, out: &mut dyn Write) -> Result<()> {
    let exe = path_text(mcp)?;
    let file = real_file(config)?;
    let (original, existed) = read_config(&file)?;
    let edited = codex_with_amtui(&original, &exe).map_err(|why| {
        anyhow!("{} was left as it is: {why}. Add this to it yourself:\n\n{}", file.display(), codex_snippet(&exe))
    })?;
    let Some(new) = edited else {
        writeln!(out, "Codex: amtui is already in {} with this am-mcp.exe. Nothing to do.", config.display())?;
        return Ok(());
    };
    save_config("Codex", config, &file, &original, existed, &new, now, out)?;
    writeln!(out, "Codex: amtui is registered in {}. Start a new Codex session to use it.", config.display())?;
    Ok(())
}

/// Writes an edited config: backed up first when it existed (next to the real file when `config`
/// is a link to `file`), its folder created when it did not, then replaced atomically.
#[allow(clippy::too_many_arguments)]
fn save_config(
    client: &str,
    config: &Path,
    file: &Path,
    original: &str,
    existed: bool,
    new: &str,
    now: SystemTime,
    out: &mut dyn Write,
) -> Result<()> {
    if file != config {
        writeln!(out, "{client}: {} is a link to {}, so that file is the one changed.", config.display(), file.display())?;
    }
    if existed {
        let saved = backup(file, original.as_bytes(), now)?;
        writeln!(out, "{client}: the old config is saved as {}", saved.display())?;
    } else if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    write_atomic(file, new.as_bytes())
}

/// `am connect claude-desktop` for one config file (created if missing).
pub(crate) fn connect_desktop(config: &Path, mcp: &Path, now: SystemTime, out: &mut dyn Write) -> Result<()> {
    let exe = path_text(mcp)?;
    let file = real_file(config)?;
    let (original, existed) = read_config(&file)?;
    let edited = desktop_with_amtui(&original, &exe).map_err(|why| {
        anyhow!(
            "{} was left as it is: {why}. Fix it, or add amtui under \"mcpServers\" yourself:\n\n  \"{SERVER_NAME}\": {{ \"command\": {} }}",
            file.display(),
            Value::String(exe.clone())
        )
    })?;
    let Some(new) = edited else {
        writeln!(out, "Claude Desktop: amtui is already in {} with this am-mcp.exe. Nothing to do.", config.display())?;
        return Ok(());
    };
    save_config("Claude Desktop", config, &file, &original, existed, &new, now, out)?;
    writeln!(out, "Claude Desktop: amtui is registered in {}.", config.display())?;
    Ok(())
}

/// One line of `am connect --list` for a client whose amtui entry runs `registered` (None: no
/// entry).
fn describe(registered: Option<&str>, mcp: Option<&Path>, command: &str) -> String {
    match registered {
        None => format!("found; not connected: run `{command}`"),
        Some(c) if mcp.and_then(Path::to_str).is_some_and(|m| same_path(c, m)) => "connected".to_string(),
        Some(c) => format!("found; amtui runs {c}: run `{command}` to use this am-mcp.exe"),
    }
}

/// `am connect --list`.
pub(crate) fn list_clients(out: &mut dyn Write, places: &Places, mcp: Option<&Path>, runner: &dyn Runner) -> Result<()> {
    if let Some(m) = mcp {
        writeln!(out, "amtui's MCP server: {}\n", m.display())?;
    }
    let claude = match &places.claude {
        None => "not found (`claude` is not on PATH)".to_string(),
        Some(claude) => match claude_code_state(runner, claude) {
            Ok(ClaudeCodeState::Missing) => describe(None, mcp, "am connect claude-code"),
            Ok(ClaudeCodeState::Registered { command, user_scope }) => {
                let line = describe(Some(command.as_deref().unwrap_or("(no command)")), mcp, "am connect claude-code");
                match (user_scope, line.as_str()) {
                    (true, _) => line,
                    (false, "connected") => {
                        "connected in this folder only (local or project scope): run `am connect claude-code` for every project"
                            .to_string()
                    }
                    (false, _) => format!("{line} (this folder's own entry, local or project scope)"),
                }
            }
            Err(e) => format!("found; could not ask it: {e:#}"),
        },
    };
    writeln!(out, "Claude Code     {claude}")?;

    let codex_dir = places.codex_config.as_ref().and_then(|c| c.parent());
    let codex = if places.codex.is_none() && !codex_dir.is_some_and(Path::is_dir) {
        "not found (no `codex` on PATH, no Codex folder)".to_string()
    } else {
        match places.codex_config.as_ref().map(|c| read_config(c)) {
            None => "found; its config folder is unknown (set CODEX_HOME)".to_string(),
            Some(Err(e)) => format!("found; {e:#}"),
            Some(Ok((text, _))) => match codex_registered(&text) {
                Ok(r) => describe(r.as_deref(), mcp, "am connect codex"),
                Err(why) => format!("found; its config.toml cannot be read here: {why}"),
            },
        }
    };
    writeln!(out, "Codex           {codex}")?;

    let mut desktop_configs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = places.desktop_dir.as_ref().filter(|d| d.is_dir()) {
        desktop_configs.push(dir.join(DESKTOP_CONFIG));
    }
    desktop_configs.extend(places.desktop_packaged.iter().cloned());
    if desktop_configs.is_empty() {
        writeln!(out, "Claude Desktop  not found (no %APPDATA%\\Claude folder)")?;
    }
    for config in &desktop_configs {
        let line = match read_config(config) {
            Err(e) => format!("found; {e:#}"),
            Ok((text, _)) => match desktop_registered(&text) {
                Ok(r) => describe(r.as_deref(), mcp, "am connect claude-desktop"),
                Err(why) => format!("found; {} cannot be read: {why}", config.display()),
            },
        };
        let which = if desktop_configs.len() > 1 { format!(" ({})", config.display()) } else { String::new() };
        writeln!(out, "Claude Desktop  {line}{which}")?;
    }
    out.flush()?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Codex: config.toml edited as text
// ---------------------------------------------------------------------------------------------

/// A TOML basic string: `"C:\\Tools\\am-mcp.exe"`.
pub(crate) fn toml_basic(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if (c as u32) < 0x20 || c == '\u{7f}' => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn codex_snippet(exe: &str) -> String {
    format!("[mcp_servers.{SERVER_NAME}]\ncommand = {}\n", toml_basic(exe))
}

/// Where `[mcp_servers.amtui]` is in a lexed config.toml.
struct AmtuiTable {
    header: usize,
    command: Option<usize>,
    first_pair: Option<usize>,
}

fn is_amtui_path(path: &[String]) -> bool {
    path.len() == 2 && path[0] == "mcp_servers" && path[1] == SERVER_NAME
}

/// Finds `[mcp_servers.amtui]`. An error when amtui (or `mcp_servers`) is written in a form this
/// editor leaves alone: an inline table, dotted keys, or an array of tables.
fn find_amtui(lines: &[toml_text::Line]) -> Result<Option<AmtuiTable>, String> {
    use toml_text::Kind;
    let mut current: &[String] = &[];
    let mut in_array = false;
    let mut found: Option<AmtuiTable> = None;
    for (i, line) in lines.iter().enumerate() {
        match &line.kind {
            Kind::Header { path, array } => {
                let top = path.first().is_some_and(|p| p == "mcp_servers");
                if *array && top && (path.len() == 1 || is_amtui_path(path)) {
                    return Err("mcp_servers is written as an array of tables ([[...]])".into());
                }
                if !*array && is_amtui_path(path) {
                    if found.is_some() {
                        return Err(format!("[mcp_servers.{SERVER_NAME}] appears twice"));
                    }
                    found = Some(AmtuiTable { header: i, command: None, first_pair: None });
                }
                current = path;
                in_array = *array;
            }
            Kind::Pair { key, .. } => {
                if !in_array && is_amtui_path(current) {
                    let t = found.as_mut().expect("the header came first");
                    t.first_pair.get_or_insert(i);
                    if key.len() == 1 && key[0] == "command" && t.command.is_none() {
                        t.command = Some(i);
                    }
                    continue;
                }
                // Keys in amtui's own sub-tables ([mcp_servers.amtui.env]) are fine; keys that
                // reach into amtui from a table above it are not.
                let in_subtable = current.len() > 2 && current[0] == "mcp_servers" && current[1] == SERVER_NAME;
                let full: Vec<&str> = current.iter().chain(key.iter()).map(String::as_str).collect();
                if !in_subtable && (full == ["mcp_servers"] || full.starts_with(&["mcp_servers", SERVER_NAME])) {
                    return Err(format!("{SERVER_NAME} is written as an inline table or with dotted keys"));
                }
            }
            Kind::Other => {}
        }
    }
    Ok(found)
}

/// The value of a one-line TOML string (`"..."` or `'...'`), None for anything else.
fn toml_string_value(raw: &str) -> Option<String> {
    if raw.starts_with("\"\"\"") || raw.starts_with("'''") {
        return None;
    }
    if let Some(inner) = raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        return toml_text::unescape_basic(inner);
    }
    raw.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')).map(str::to_string)
}

/// The command amtui's table runs, None when there is no table; an error for forms this editor
/// leaves alone.
pub(crate) fn codex_registered(text: &str) -> Result<Option<String>, String> {
    let (_, body) = split_bom(text);
    let lines = toml_text::lex(body)?;
    let Some(t) = find_amtui(&lines)? else { return Ok(None) };
    let command = t.command.and_then(|c| match &lines[c].kind {
        toml_text::Kind::Pair { value, .. } => toml_string_value(&body[value.clone()]),
        _ => None,
    });
    Ok(Some(command.unwrap_or_else(|| "(no command)".into())))
}

/// config.toml with `[mcp_servers.amtui]` running `exe`; None when it already does. Only amtui's
/// `command` line changes (or is added); every other byte is kept.
pub(crate) fn codex_with_amtui(text: &str, exe: &str) -> Result<Option<String>, String> {
    let (bom, body) = split_bom(text);
    let lines = toml_text::lex(body)?;
    let nl = newline_of(body);
    let value = toml_basic(exe);
    let new = match find_amtui(&lines)? {
        Some(t) => match t.command {
            Some(c) => {
                let toml_text::Kind::Pair { value: range, .. } = &lines[c].kind else { unreachable!("a command line is a pair") };
                if toml_string_value(&body[range.clone()]).is_some_and(|v| same_path(&v, exe)) {
                    return Ok(None);
                }
                splice(body, range.clone(), &value)
            }
            None => {
                let at = lines[t.header].end;
                let indent = t.first_pair.map(|p| leading_blanks(&body[lines[p].start..])).unwrap_or("");
                let lead = if body[..at].ends_with('\n') { "" } else { nl };
                splice(body, at..at, &format!("{lead}{indent}command = {value}{nl}"))
            }
        },
        None => {
            let mut s = body.to_string();
            if !s.is_empty() {
                if !s.ends_with('\n') {
                    s.push_str(nl);
                }
                // A blank line before the new table, unless there is one.
                if !(s.ends_with("\n\n") || s.ends_with("\r\n\r\n")) {
                    s.push_str(nl);
                }
            }
            s.push_str(&format!("[mcp_servers.{SERVER_NAME}]{nl}command = {value}{nl}"));
            s
        }
    };
    // Read the result back: amtui's command must now be exe.
    let check = toml_text::lex(&new).map_err(|e| format!("the edit would not read back ({e}), a bug in am connect"))?;
    let table = find_amtui(&check)?.ok_or("the edit lost the table, a bug in am connect")?;
    let command = table.command.and_then(|c| match &check[c].kind {
        toml_text::Kind::Pair { value, .. } => toml_string_value(&new[value.clone()]),
        _ => None,
    });
    if command.as_deref() != Some(exe) {
        return Err("the edit did not read back as intended, a bug in am connect".into());
    }
    Ok(Some(format!("{bom}{new}")))
}

fn leading_blanks(s: &str) -> &str {
    let end = s.find(|c: char| c != ' ' && c != '\t').unwrap_or(s.len());
    &s[..end]
}

/// Just enough of TOML to find tables, keys and value spans line by line: strings of all four
/// kinds (multi-line ones too), arrays and inline tables spanning lines, comments. It does not
/// check values; Codex does that when it reads the file.
pub(crate) mod toml_text {
    use std::ops::Range;

    #[derive(Clone, Debug, PartialEq)]
    pub enum Kind {
        /// Blank or comment only.
        Other,
        /// `[a.b]` or `[[a.b]]`.
        Header { path: Vec<String>, array: bool },
        /// `a.b = value`; `value` is the value's byte span.
        Pair { key: Vec<String>, value: Range<usize> },
    }

    /// One logical line: from `start` up to `end` (after its line break), which for a value
    /// spanning lines covers all of them.
    #[derive(Clone, Debug)]
    pub struct Line {
        pub start: usize,
        pub end: usize,
        pub kind: Kind,
    }

    pub fn lex(text: &str) -> Result<Vec<Line>, String> {
        let b = text.as_bytes();
        let mut lines = Vec::new();
        let mut i = 0;
        while i < b.len() {
            let start = i;
            let mut j = spaces(b, i);
            let at = |what: &str| format!("line {} has {what}", text[..start].matches('\n').count() + 1);
            let kind = match b.get(j) {
                None | Some(b'\n' | b'\r' | b'#') => Kind::Other,
                Some(b'[') => {
                    let array = b.get(j + 1) == Some(&b'[');
                    j += if array { 2 } else { 1 };
                    let (path, k) = key(b, j).ok_or_else(|| at("a table header that is not understood"))?;
                    j = spaces(b, k);
                    let close: &[u8] = if array { b"]]" } else { b"]" };
                    if !b[j..].starts_with(close) {
                        return Err(at("a table header that is not understood"));
                    }
                    j += close.len();
                    Kind::Header { path, array }
                }
                Some(_) => {
                    let (path, k) = key(b, j).ok_or_else(|| at("a key that is not understood"))?;
                    j = spaces(b, k);
                    if b.get(j) != Some(&b'=') {
                        return Err(at("a key without `=`"));
                    }
                    j = spaces(b, j + 1);
                    let end = value(b, j).ok_or_else(|| at("a value that is not understood"))?;
                    let kind = Kind::Pair { key: path, value: j..end };
                    j = end;
                    kind
                }
            };
            // The rest of the line: blanks, a comment, the line break.
            j = spaces(b, j);
            if b.get(j) == Some(&b'#') {
                while j < b.len() && b[j] != b'\n' {
                    j += 1;
                }
            }
            if b.get(j) == Some(&b'\r') && b.get(j + 1) == Some(&b'\n') {
                j += 1;
            }
            match b.get(j) {
                None => {}
                Some(b'\n') => j += 1,
                Some(_) => return Err(at("text after its value")),
            }
            lines.push(Line { start, end: j, kind });
            i = j;
        }
        Ok(lines)
    }

    fn spaces(b: &[u8], mut i: usize) -> usize {
        while matches!(b.get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        i
    }

    /// A dotted key: its parts (quoted parts unquoted) and where it ends.
    fn key(b: &[u8], mut i: usize) -> Option<(Vec<String>, usize)> {
        let mut parts = Vec::new();
        loop {
            i = spaces(b, i);
            let end = match *b.get(i)? {
                b'"' => {
                    let end = basic_end(b, i)?;
                    parts.push(unescape_basic(std::str::from_utf8(&b[i + 1..end - 1]).ok()?)?);
                    end
                }
                b'\'' => {
                    let end = literal_end(b, i)?;
                    parts.push(String::from_utf8(b[i + 1..end - 1].to_vec()).ok()?);
                    end
                }
                _ => {
                    let mut end = i;
                    while b.get(end).is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-') {
                        end += 1;
                    }
                    if end == i {
                        return None;
                    }
                    parts.push(String::from_utf8(b[i..end].to_vec()).ok()?);
                    end
                }
            };
            i = spaces(b, end);
            if b.get(i) == Some(&b'.') {
                i += 1;
            } else {
                return Some((parts, i));
            }
        }
    }

    fn basic_end(b: &[u8], i: usize) -> Option<usize> {
        let mut j = i + 1;
        loop {
            match *b.get(j)? {
                b'\\' => j += 2,
                b'"' => return Some(j + 1),
                b'\n' => return None,
                _ => j += 1,
            }
        }
    }

    fn literal_end(b: &[u8], i: usize) -> Option<usize> {
        let mut j = i + 1;
        loop {
            match *b.get(j)? {
                b'\'' => return Some(j + 1),
                b'\n' => return None,
                _ => j += 1,
            }
        }
    }

    /// The end of a multi-line string opened by three `quote`s at `i` (up to two more quotes
    /// right before the closing three belong to the string).
    fn multiline_end(b: &[u8], i: usize, quote: u8, escapes: bool) -> Option<usize> {
        let mut j = i + 3;
        loop {
            match *b.get(j)? {
                b'\\' if escapes => j += 2,
                c if c == quote && b.get(j + 1) == Some(&quote) && b.get(j + 2) == Some(&quote) => {
                    let mut end = j + 3;
                    let mut extra = 0;
                    while extra < 2 && b.get(end) == Some(&quote) {
                        end += 1;
                        extra += 1;
                    }
                    return Some(end);
                }
                _ => j += 1,
            }
        }
    }

    /// Where the value starting at `i` ends.
    fn value(b: &[u8], i: usize) -> Option<usize> {
        let rest = &b[i.min(b.len())..];
        match *b.get(i)? {
            b'"' if rest.starts_with(b"\"\"\"") => multiline_end(b, i, b'"', true),
            b'\'' if rest.starts_with(b"'''") => multiline_end(b, i, b'\'', false),
            b'"' => basic_end(b, i),
            b'\'' => literal_end(b, i),
            b'[' | b'{' => {
                let mut depth = 0usize;
                let mut j = i;
                loop {
                    match *b.get(j)? {
                        b'[' | b'{' => {
                            depth += 1;
                            j += 1;
                        }
                        b']' | b'}' => {
                            depth -= 1;
                            j += 1;
                            if depth == 0 {
                                return Some(j);
                            }
                        }
                        b'"' | b'\'' => j = value(b, j)?,
                        b'#' => {
                            while b.get(j).is_some_and(|c| *c != b'\n') {
                                j += 1;
                            }
                        }
                        _ => j += 1,
                    }
                }
            }
            _ => {
                // Numbers, booleans, dates (a date may hold a space): up to a comment or the line end.
                let mut j = i;
                while b.get(j).is_some_and(|c| !matches!(c, b'\n' | b'\r' | b'#' | b',' | b']' | b'}')) {
                    j += 1;
                }
                while j > i && matches!(b[j - 1], b' ' | b'\t') {
                    j -= 1;
                }
                (j > i).then_some(j)
            }
        }
    }

    /// The text of a basic string's inside, escapes resolved; None for a bad escape.
    pub fn unescape_basic(s: &str) -> Option<String> {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next()? {
                'b' => out.push('\u{8}'),
                't' => out.push('\t'),
                'n' => out.push('\n'),
                'f' => out.push('\u{c}'),
                'r' => out.push('\r'),
                'e' => out.push('\u{1b}'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'u' => out.push(hex_char(&mut chars, 4)?),
                'U' => out.push(hex_char(&mut chars, 8)?),
                'x' => out.push(hex_char(&mut chars, 2)?),
                _ => return None,
            }
        }
        Some(out)
    }

    fn hex_char(chars: &mut std::str::Chars<'_>, n: usize) -> Option<char> {
        let digits: String = chars.by_ref().take(n).collect();
        if digits.len() != n {
            return None;
        }
        char::from_u32(u32::from_str_radix(&digits, 16).ok()?)
    }
}

// ---------------------------------------------------------------------------------------------
// Claude Desktop: claude_desktop_config.json edited as text
// ---------------------------------------------------------------------------------------------

/// The command amtui's entry runs, None when there is none; an error for JSON that cannot be
/// read.
pub(crate) fn desktop_registered(text: &str) -> Result<Option<String>, String> {
    let (_, body) = split_bom(text);
    if body.trim().is_empty() {
        return Ok(None);
    }
    let v: Value = serde_json::from_str(body).map_err(|e| format!("it is not valid JSON ({e})"))?;
    Ok(v.get("mcpServers")
        .and_then(|s| s.get(SERVER_NAME))
        .map(|a| a.get("command").and_then(Value::as_str).unwrap_or("(no command)").to_string()))
}

/// Text for a value about to be inserted: an object of members, or JSON text as is.
enum Gen {
    Raw(String),
    Obj(Vec<(&'static str, Gen)>),
}

fn json_key(k: &str) -> String {
    Value::String(k.to_string()).to_string()
}

fn render(g: &Gen, indent: &str, unit: &str, nl: &str, compact: bool) -> String {
    match g {
        Gen::Raw(s) => s.clone(),
        Gen::Obj(members) if compact => {
            let inner: Vec<String> = members.iter().map(|(k, v)| format!("{}: {}", json_key(k), render(v, indent, unit, nl, true))).collect();
            format!("{{{}}}", inner.join(", "))
        }
        Gen::Obj(members) => {
            let deeper = format!("{indent}{unit}");
            let inner: Vec<String> =
                members.iter().map(|(k, v)| format!("{deeper}{}: {}", json_key(k), render(v, &deeper, unit, nl, false))).collect();
            format!("{{{nl}{}{nl}{indent}}}", inner.join(&format!(",{nl}")))
        }
    }
}

/// The blanks before `pos` when they are all that comes before it on its line.
fn own_line_indent(text: &str, pos: usize) -> Option<&str> {
    let line_start = text[..pos].rfind('\n').map(|n| n + 1)?;
    let before = &text[line_start..pos];
    before.chars().all(|c| c == ' ' || c == '\t').then_some(before)
}

/// The blanks a line starts with, for the line holding `pos`.
fn line_indent(text: &str, pos: usize) -> &str {
    let line_start = text[..pos].rfind('\n').map(|n| n + 1).unwrap_or(0);
    leading_blanks(&text[line_start..])
}

/// Inserts `"key": value` as the last member of `obj`, laid out like its neighbours.
fn insert_member(text: &str, obj: &json_text::Object, key: &str, value: &Gen, unit: &str, nl: &str) -> String {
    let key = json_key(key);
    match obj.members.last() {
        Some(last) => {
            let at = last.value.end;
            let insert = match own_line_indent(text, last.key_start) {
                Some(indent) => format!(",{nl}{indent}{key}: {}", render(value, indent, unit, nl, false)),
                None => format!(", {key}: {}", render(value, "", unit, nl, true)),
            };
            splice(text, at..at, &insert)
        }
        None => {
            let indent = line_indent(text, obj.open);
            let inner = format!("{indent}{unit}");
            let insert = format!("{nl}{inner}{key}: {}{nl}{indent}", render(value, &inner, unit, nl, false));
            splice(text, obj.open + 1..obj.close, &insert)
        }
    }
}

/// claude_desktop_config.json with `mcpServers.amtui.command` set to `exe`; None when it already
/// is. Other keys of amtui's entry stay; every byte outside the change is kept, key order
/// included. Malformed JSON is an error, and nothing is written for it.
pub(crate) fn desktop_with_amtui(text: &str, exe: &str) -> Result<Option<String>, String> {
    let (bom, body) = split_bom(text);
    if body.trim().is_empty() {
        let nl = newline_of(body);
        return desktop_with_amtui(&format!("{bom}{{}}{nl}"), exe);
    }
    let parsed: Value = serde_json::from_str(body).map_err(|e| format!("it is not valid JSON ({e})"))?;
    if !parsed.is_object() {
        return Err("its top level is not a JSON object".into());
    }
    // What the edit must amount to, to check the text edit against.
    let mut expected = parsed.clone();
    {
        let root = expected.as_object_mut().expect("checked above");
        let servers = root.entry("mcpServers").or_insert_with(|| json!({}));
        let Some(servers) = servers.as_object_mut() else { return Err("its \"mcpServers\" is not a JSON object".into()) };
        let entry = servers.entry(SERVER_NAME).or_insert_with(|| json!({}));
        if entry.get("command").and_then(Value::as_str).is_some_and(|c| same_path(c, exe)) {
            return Ok(None);
        }
        if !entry.is_object() {
            *entry = json!({});
        }
        entry.as_object_mut().expect("made an object").insert("command".into(), Value::String(exe.into()));
    }

    const UNREADABLE: &str = "its layout could not be followed, a bug in am connect";
    let nl = newline_of(body);
    let open = body.find('{').ok_or(UNREADABLE)?;
    let root = json_text::object(body, open).ok_or(UNREADABLE)?;
    let unit = root.members.first().and_then(|m| own_line_indent(body, m.key_start)).filter(|u| !u.is_empty()).unwrap_or("  ");
    let command = Value::String(exe.to_string()).to_string();
    let entry = Gen::Obj(vec![("command", Gen::Raw(command.clone()))]);
    let last = |o: &json_text::Object, key: &str| o.members.iter().rev().find(|m| m.key == key).map(|m| (m.key_start, m.value.clone()));
    let new = match last(&root, "mcpServers") {
        None => insert_member(body, &root, "mcpServers", &Gen::Obj(vec![(SERVER_NAME, entry)]), unit, nl),
        Some((_, servers_span)) => {
            let servers = json_text::object(body, servers_span.start).ok_or(UNREADABLE)?;
            match last(&servers, SERVER_NAME) {
                None => insert_member(body, &servers, SERVER_NAME, &entry, unit, nl),
                Some((key_start, span)) => match json_text::object(body, span.start) {
                    Some(amtui) => match last(&amtui, "command") {
                        Some((_, command_span)) => splice(body, command_span, &command),
                        None => insert_member(body, &amtui, "command", &Gen::Raw(command), unit, nl),
                    },
                    // amtui's entry is not an object: it becomes one.
                    None => {
                        let compact = own_line_indent(body, key_start).is_none();
                        splice(body, span, &render(&entry, line_indent(body, key_start), unit, nl, compact))
                    }
                },
            }
        }
    };
    let reread: Value = serde_json::from_str(&new).map_err(|_| "the edit would not be valid JSON, a bug in am connect")?;
    if reread != expected {
        return Err("the edit would change more than amtui's entry, a bug in am connect".into());
    }
    Ok(Some(format!("{bom}{new}")))
}

/// Finds the members of JSON objects by byte position, so a config can be edited in place. Only
/// used on text serde_json has accepted; anything unexpected is None, never a panic.
mod json_text {
    use std::ops::Range;

    pub struct Member {
        pub key: String,
        pub key_start: usize,
        pub value: Range<usize>,
    }

    pub struct Object {
        pub open: usize,
        pub close: usize,
        pub members: Vec<Member>,
    }

    fn blanks(b: &[u8], mut i: usize) -> usize {
        while matches!(b.get(i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            i += 1;
        }
        i
    }

    fn string_end(b: &[u8], i: usize) -> Option<usize> {
        if b.get(i) != Some(&b'"') {
            return None;
        }
        let mut j = i + 1;
        loop {
            match *b.get(j)? {
                b'\\' => j += 2,
                b'"' => return Some(j + 1),
                _ => j += 1,
            }
        }
    }

    fn value_end(b: &[u8], i: usize) -> Option<usize> {
        match *b.get(i)? {
            b'"' => string_end(b, i),
            b'{' | b'[' => {
                let mut depth = 0usize;
                let mut j = i;
                loop {
                    match *b.get(j)? {
                        b'"' => {
                            j = string_end(b, j)?;
                            continue;
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth = depth.checked_sub(1)?;
                            if depth == 0 {
                                return Some(j + 1);
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
            }
            _ => {
                let mut j = i;
                while !matches!(b.get(j), None | Some(b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')) {
                    j += 1;
                }
                (j > i).then_some(j)
            }
        }
    }

    /// The object whose `{` is at `open`.
    pub fn object(text: &str, open: usize) -> Option<Object> {
        let b = text.as_bytes();
        if b.get(open) != Some(&b'{') {
            return None;
        }
        let mut members = Vec::new();
        let mut i = blanks(b, open + 1);
        if b.get(i) == Some(&b'}') {
            return Some(Object { open, close: i, members });
        }
        loop {
            let key_end = string_end(b, i)?;
            let key: String = serde_json::from_str(text.get(i..key_end)?).ok()?;
            let mut j = blanks(b, key_end);
            if b.get(j) != Some(&b':') {
                return None;
            }
            j = blanks(b, j + 1);
            let end = value_end(b, j)?;
            members.push(Member { key, key_start: i, value: j..end });
            i = blanks(b, end);
            match *b.get(i)? {
                b',' => i = blanks(b, i + 1),
                b'}' => return Some(Object { open, close: i, members }),
                _ => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::time::Instant;

    // -- helpers --------------------------------------------------------------------------------

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "amtui-setup-test-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        /// The names in the folder, sorted.
        fn names(&self) -> Vec<String> {
            let mut v: Vec<String> = fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            v.sort();
            v
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A token-like string (base64 alphabet, pseudo-random so its slices are distinctive).
    fn fake_token(len: usize, seed: u64) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
        (0..len)
            .map(|_| {
                x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                ALPHABET[(x >> 58) as usize] as char
            })
            .collect()
    }

    /// No 12-character slice of the token appears in the output.
    fn assert_no_leak(output: &str, token: &str) {
        for w in token.as_bytes().windows(12) {
            // Windows cutting through a multi-byte character are not text: skipped.
            let Ok(w) = std::str::from_utf8(w) else { continue };
            assert!(!output.contains(w), "the output shows part of the token");
        }
    }

    fn press(code: KeyCode, mods: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, mods, KeyEventKind::Press))
    }

    fn release(code: KeyCode, mods: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, mods, KeyEventKind::Release))
    }

    /// Terminal events from a script, as Windows sends them: a press and a release per key. A
    /// pause (None) is a moment with nothing waiting. A person acts after a pause: each typed key
    /// is one (its press and release arrive together, as when amtui reads a little late), and a
    /// paste is all its keys at once.
    struct Script {
        events: VecDeque<Option<Event>>,
        /// Raw mode, as `set_raw` left it.
        raw: Rc<Cell<bool>>,
    }

    impl Default for Script {
        fn default() -> Self {
            Script { events: VecDeque::new(), raw: Rc::new(Cell::new(true)) }
        }
    }

    impl Script {
        fn pause(mut self) -> Self {
            self.events.push_back(None);
            self
        }

        /// An event in the same burst as the one before it.
        fn then(mut self, e: Event) -> Self {
            self.events.push_back(Some(e));
            self
        }

        fn key(self, code: KeyCode, mods: KeyModifiers) -> Self {
            self.pause().then(press(code, mods)).then(release(code, mods))
        }

        fn typed(mut self, s: &str) -> Self {
            for c in s.chars() {
                self = self.key(KeyCode::Char(c), shift_for(c));
            }
            self
        }

        /// A paste: every character's press and release in one burst.
        fn pasted(mut self, s: &str) -> Self {
            self = self.pause();
            for c in s.chars() {
                self = self.then(press(KeyCode::Char(c), shift_for(c))).then(release(KeyCode::Char(c), shift_for(c)));
            }
            self
        }

        fn enter(self) -> Self {
            self.key(KeyCode::Enter, KeyModifiers::NONE)
        }

        fn esc(self) -> Self {
            self.key(KeyCode::Esc, KeyModifiers::NONE)
        }

        fn ctrl(self, c: char) -> Self {
            self.key(KeyCode::Char(c), KeyModifiers::CONTROL)
        }

        fn event(self, e: Event) -> Self {
            self.pause().then(e)
        }

        /// The events in the script (pauses aside).
        fn len(&self) -> usize {
            self.events.iter().flatten().count()
        }
    }

    fn shift_for(c: char) -> KeyModifiers {
        if c.is_ascii_uppercase() {
            KeyModifiers::SHIFT
        } else {
            KeyModifiers::NONE
        }
    }

    impl Keys for Script {
        fn next(&mut self) -> io::Result<Event> {
            loop {
                match self.events.pop_front() {
                    Some(Some(e)) => return Ok(e),
                    Some(None) => continue,
                    None => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the script ended")),
                }
            }
        }

        fn more_waiting(&mut self) -> bool {
            matches!(self.events.front(), Some(Some(_)))
        }

        fn arrives_within(&mut self, _wait: Duration) -> bool {
            self.more_waiting()
        }

        fn set_raw(&mut self, raw: bool) -> io::Result<()> {
            self.raw.set(raw);
            Ok(())
        }
    }

    fn hidden(script: Script) -> (Option<(String, bool)>, String) {
        let mut keys = script;
        let mut out = Vec::new();
        let r = read_hidden(&mut keys, &mut out).unwrap().map(|(s, o)| (s.as_str().to_string(), o));
        (r, String::from_utf8(out).unwrap())
    }

    /// A checker that answers from a list and records how often it was asked.
    struct FakeApple {
        answers: RefCell<VecDeque<Result<TokenStatus>>>,
        asked: RefCell<Vec<String>>,
    }

    impl FakeApple {
        fn new(answers: Vec<Result<TokenStatus>>) -> FakeApple {
            FakeApple { answers: RefCell::new(answers.into()), asked: RefCell::new(Vec::new()) }
        }

        fn check(&self, token: &str) -> Result<TokenStatus> {
            self.asked.borrow_mut().push(token.to_string());
            self.answers.borrow_mut().pop_front().expect("asked more often than expected")
        }
    }

    fn valid() -> Result<TokenStatus> {
        Ok(TokenStatus::Valid { storefront: "au".into() })
    }

    struct FakeRunner {
        answers: RefCell<VecDeque<(bool, String)>>,
        calls: RefCell<Vec<Vec<String>>>,
    }

    impl FakeRunner {
        fn new(answers: Vec<(bool, &str)>) -> FakeRunner {
            FakeRunner {
                answers: RefCell::new(answers.into_iter().map(|(ok, t)| (ok, t.to_string())).collect()),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.borrow().iter().map(|c| c.join(" ")).collect()
        }
    }

    impl Runner for FakeRunner {
        fn run(&self, program: &Path, args: &[&str]) -> Result<(bool, String)> {
            let mut call = vec![program.file_name().unwrap().to_string_lossy().into_owned()];
            call.extend(args.iter().map(|a| a.to_string()));
            self.calls.borrow_mut().push(call);
            Ok(self.answers.borrow_mut().pop_front().expect("ran more often than expected"))
        }
    }

    const EXE: &str = r"C:\Users\Jane Doe\AppData\Local\Programs\amtui\am-mcp.exe";
    const EXE_TOML: &str = r#""C:\\Users\\Jane Doe\\AppData\\Local\\Programs\\amtui\\am-mcp.exe""#;
    const EXE_JSON: &str = r#""C:\\Users\\Jane Doe\\AppData\\Local\\Programs\\amtui\\am-mcp.exe""#;

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_797_033_600 + 3_723) // 2026-12-12 01:02:03 UTC
    }

    // -- token input ---------------------------------------------------------------------------

    #[test]
    fn token_input_is_trimmed_and_obvious_mistakes_are_refused() {
        let t = fake_token(400, 1);
        assert_eq!(clean_token(&format!("  {t}\r\n")), Ok(t.as_str()));
        assert_eq!(clean_token(&format!("media-user-token={t}")), Ok(t.as_str()));
        assert_eq!(clean_token(&format!("Media-User-Token= \"{t}\";")), Ok(t.as_str()));
        assert_eq!(clean_token(&format!("\"{t}\"")), Ok(t.as_str()));

        let refusals = [
            String::new(),
            "   \r\n".to_string(),
            format!("{} {}", &t[..200], &t[200..]),
            format!("{}\n{}", &t[..200], &t[200..]),
            format!("{}\t{}", &t[..200], &t[200..]),
            t[..99].to_string(),
            format!("{}é{}", &t[..200], &t[200..]),
            format!("{}\u{7}", &t[..200]),
            "x".repeat(MAX_TOKEN_LEN + 1),
        ];
        for input in &refusals {
            let why = clean_token(input).unwrap_err();
            assert!(!why.is_empty());
            if input.len() > 12 {
                assert_no_leak(&why, input.trim());
            }
        }
        assert!(clean_token(&t[..99]).unwrap_err().contains("too short"));
        assert!(clean_token(&t[..100]).is_ok());
        assert!(clean_token(&"y".repeat(MAX_TOKEN_LEN)).is_ok());
        assert!(clean_token("").unwrap_err().contains("Nothing"));
        // A byte order mark from a PowerShell pipe is dropped like surrounding space.
        let token = "A".repeat(MIN_TOKEN_LEN) + "+/.=";
        assert_eq!(clean_token(&format!("\u{feff}{token}\r\n")), Ok(token.as_str()));
        assert!(clean_token(&format!("{} {}", &t[..200], &t[200..])).unwrap_err().contains("spaces"));
    }

    #[test]
    fn a_secret_never_shows_in_debug_output() {
        let s = Secret::from(fake_token(300, 2));
        assert_eq!(format!("{s:?}"), "Secret(..)");
    }

    // -- the hidden reader ---------------------------------------------------------------------

    #[test]
    fn typed_keys_are_collected_hidden_and_releases_are_ignored() {
        let (r, out) = hidden(Script::default().typed("abcXYZ").enter());
        assert_eq!(r, Some(("abcXYZ".to_string(), false)));
        assert!(!out.contains("abc") && !out.contains("XYZ"), "{out:?}");
        assert!(out.contains("6 characters received"), "{out:?}");
    }

    #[test]
    fn backspace_and_ctrl_u_edit_and_esc_or_ctrl_c_cancel() {
        let (r, _) = hidden(Script::default().typed("abcd").key(KeyCode::Backspace, KeyModifiers::NONE).typed("e").enter());
        assert_eq!(r.unwrap().0, "abce");
        let (r, _) = hidden(Script::default().typed("wrong").ctrl('u').typed("right").enter());
        assert_eq!(r.unwrap().0, "right");
        let (r, _) = hidden(Script::default().key(KeyCode::Backspace, KeyModifiers::NONE).typed("a").enter());
        assert_eq!(r.unwrap().0, "a");
        assert_eq!(hidden(Script::default().typed("abc").esc()).0, None);
        assert_eq!(hidden(Script::default().typed("abc").ctrl('c')).0, None);
    }

    #[test]
    fn altgr_types_and_other_shortcuts_and_events_are_ignored() {
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let script = Script::default()
            .key(KeyCode::Char('@'), altgr)
            .ctrl('v')
            .key(KeyCode::Left, KeyModifiers::NONE)
            .key(KeyCode::Tab, KeyModifiers::NONE)
            .event(Event::FocusGained)
            .event(Event::Resize(80, 24))
            .event(Event::Paste("pasted\r\n".into()))
            .enter();
        assert_eq!(hidden(script).0.unwrap().0, "@pasted");
        // Only a release of Enter (the one that started `am setup`) does not finish.
        let script = Script::default().event(release(KeyCode::Enter, KeyModifiers::NONE)).typed("z").enter();
        assert_eq!(hidden(script).0.unwrap().0, "z");
    }

    #[test]
    fn input_past_the_limit_is_flagged_not_kept() {
        let mut line = HiddenLine::new();
        for _ in 0..INPUT_LIMIT + 10 {
            line.feed(&press(KeyCode::Char('a'), KeyModifiers::NONE));
        }
        assert_eq!(line.chars(), INPUT_LIMIT);
        let (text, overflow) = line.finish();
        assert!(overflow);
        assert_eq!(text.as_str().len(), INPUT_LIMIT);
    }

    #[test]
    fn budget_a_2000_key_paste_is_read_in_under_50ms_and_drawn_once_then_at_enter() {
        let token = fake_token(2000, 3);
        let script = Script::default().pasted(&token).enter();
        assert_eq!(script.len(), 4002);
        let t = Instant::now();
        let (r, out) = hidden(script);
        let elapsed = t.elapsed();
        assert_eq!(r, Some((token.clone(), false)));
        assert!(elapsed < Duration::from_millis(50), "{elapsed:?}");
        // Once when the paste stopped arriving, once more at Enter; not once per key.
        assert_eq!(out.matches(" 2000 characters received").count(), 2, "{out:?}");
        assert_eq!(out.matches("characters received").count(), 2, "{out:?}");
        assert_no_leak(&out, &token);
    }

    #[test]
    fn the_count_is_drawn_when_a_paste_stops_arriving_before_any_enter() {
        // Windows Terminal: a press and a release per character, then the releases of Ctrl and V.
        let token = fake_token(500, 16);
        let mut keys = Script::default()
            .pasted(&token)
            .then(release(KeyCode::Char('v'), KeyModifiers::CONTROL))
            .then(release(KeyCode::Char('v'), KeyModifiers::NONE));
        let mut out = Vec::new();
        // The script ends without Enter, so reading fails; what matters is what was drawn by then.
        assert!(read_hidden(&mut keys, &mut out).is_err());
        let out = String::from_utf8(out).unwrap();
        assert!(out.ends_with("  500 characters received"), "{out:?}");
        assert_eq!(out.matches("characters received").count(), 1, "{out:?}");
        assert_no_leak(&out, &token);
    }

    // -- the interactive flow ------------------------------------------------------------------

    fn run_flow(script: Script, apple: Option<&FakeApple>, path: &Path, intro: bool) -> (bool, String, usize) {
        let mut keys = script;
        let raw = keys.raw.clone();
        let mut out = Vec::new();
        let mut opened = 0;
        let check = |t: &str| {
            assert!(!raw.get(), "raw mode is off while Apple is asked, so Ctrl+C can stop amtui");
            apple.expect("no checker").check(t)
        };
        let checker: Option<&Checker<'_>> = if apple.is_some() { Some(&check) } else { None };
        let mut open = || -> Result<()> {
            opened += 1;
            Ok(())
        };
        let saved = interactive_setup(&mut keys, &mut out, checker, &mut open, path, intro).unwrap();
        assert!(keys.raw.get(), "raw mode is on again after the check");
        (saved, String::from_utf8(out).unwrap(), opened)
    }

    #[test]
    fn a_paste_at_a_yes_no_prompt_is_no_answer_and_never_reaches_the_token() {
        let dir = TempDir::new("paste-at-prompt");
        let path = dir.join("user-token.txt");
        // It starts with y, as a token may: pasted, that is still no yes.
        let token = format!("y{}", fake_token(599, 17));
        let apple = FakeApple::new(vec![valid()]);
        let script = Script::default().pasted(&token).typed("n").pasted(&token).enter();
        let (saved, out, opened) = run_flow(script, Some(&apple), &path, true);
        assert!(saved);
        assert_eq!(opened, 0, "the paste did not open the browser");
        assert_eq!(*apple.asked.borrow(), vec![token.clone()], "the hidden input started empty");
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
        assert!(out.contains("That was a paste, so it was ignored"), "{out}");
        assert_no_leak(&out, &token);

        // The same at "Save it without checking?": a paste saves nothing.
        let other = dir.join("other.txt");
        let apple = FakeApple::new(vec![Err(anyhow!("network down"))]);
        let script = Script::default().pasted(&token).enter().pasted(&token).typed("n");
        let (saved, out, _) = run_flow(script, Some(&apple), &other, false);
        assert!(!saved && !other.exists());
        assert!(out.contains("That was a paste, so it was ignored"), "{out}");
        assert_no_leak(&out, &token);

        // A key that arrives with its own release only (amtui read it late) is still an answer.
        let script = Script::default().typed("y").typed(&token).enter();
        let (saved, _, opened) = run_flow(script, None, &other, true);
        assert!(saved && opened == 1);
    }

    #[test]
    fn keys_waiting_before_the_hidden_prompt_are_not_part_of_the_token() {
        let dir = TempDir::new("leftovers");
        let path = dir.join("user-token.txt");
        let token = fake_token(400, 18);
        // Enter on a too-short input, with keys typed ahead in the same moment: they are dropped
        // when the prompt is shown again.
        let script = Script::default()
            .typed("short")
            .enter()
            .then(press(KeyCode::Char('x'), KeyModifiers::NONE))
            .then(release(KeyCode::Char('x'), KeyModifiers::NONE))
            .pasted(&token)
            .enter();
        let (saved, out, _) = run_flow(script, None, &path, false);
        assert!(saved, "{out}");
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
    }

    #[test]
    fn interactive_setup_checks_saves_and_never_shows_the_token() {
        let dir = TempDir::new("flow");
        let path = dir.join("amtui").join("user-token.txt");
        let token = fake_token(600, 4);
        let apple = FakeApple::new(vec![valid()]);
        let (saved, out, opened) = run_flow(Script::default().typed("n").typed(&token).enter(), Some(&apple), &path, true);
        assert!(saved);
        assert_eq!(opened, 0);
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
        assert_eq!(*apple.asked.borrow(), vec![token.clone()]);
        assert!(out.contains("media-user-token") && out.contains("storefront: au") && out.contains("Saved to"), "{out}");
        assert_no_leak(&out, &token);
    }

    #[test]
    fn interactive_setup_opens_the_browser_only_on_yes_and_asks_again_after_mistakes() {
        let dir = TempDir::new("retry");
        let path = dir.join("user-token.txt");
        let (refused, good) = (fake_token(500, 5), fake_token(500, 6));
        let apple = FakeApple::new(vec![Ok(TokenStatus::Refused { status: 401 }), valid()]);
        let script = Script::default()
            .typed("y")
            .typed("too short")
            .enter()
            .typed(&refused)
            .enter()
            .typed(&good)
            .enter();
        let (saved, out, opened) = run_flow(script, Some(&apple), &path, true);
        assert!(saved);
        assert_eq!(opened, 1);
        assert_eq!(apple.asked.borrow().len(), 2, "the short input never reached Apple");
        assert!(out.contains("spaces") && out.contains("HTTP 401") && out.contains("wrong or has expired"), "{out}");
        assert_eq!(fs::read_to_string(&path).unwrap(), good);
        assert_no_leak(&out, &refused);
        assert_no_leak(&out, &good);
    }

    #[test]
    fn interactive_setup_cancelled_or_offline_saves_nothing() {
        let dir = TempDir::new("cancel");
        let path = dir.join("user-token.txt");
        let token = fake_token(400, 7);
        let (saved, out, _) = run_flow(Script::default().typed("n").typed(&token).esc(), None, &path, true);
        assert!(!saved && !path.exists());
        assert!(out.contains("Cancelled"));
        let (saved, _, _) = run_flow(Script::default().ctrl('c'), None, &path, true);
        assert!(!saved && !path.exists());

        // Apple cannot be reached: saved only when the user says so.
        let apple = FakeApple::new(vec![Err(anyhow!("network down for {token}"))]);
        let (saved, out, _) = run_flow(Script::default().typed(&token).enter().typed("n"), Some(&apple), &path, false);
        assert!(!saved && !path.exists());
        assert!(out.contains("network down for [token]"), "{out}");
        assert_no_leak(&out, &token);
        let apple = FakeApple::new(vec![Err(anyhow!("network down"))]);
        let (saved, _, _) = run_flow(Script::default().typed(&token).enter().typed("y"), Some(&apple), &path, false);
        assert!(saved);
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
        assert!(dir.names() == ["user-token.txt"], "{:?}", dir.names());
    }

    #[test]
    fn without_the_intro_there_is_no_browser_question() {
        let dir = TempDir::new("nointro");
        let path = dir.join("user-token.txt");
        let token = fake_token(300, 8);
        let (saved, out, opened) = run_flow(Script::default().typed(&token).enter(), None, &path, false);
        assert!(saved && opened == 0);
        assert!(!out.contains("browser"), "{out}");
    }

    // -- setup from stdin and --check ----------------------------------------------------------

    #[test]
    fn a_token_on_stdin_is_checked_and_saved() {
        let dir = TempDir::new("stdin");
        let path = dir.join("user-token.txt");
        let token = fake_token(700, 9);
        let apple = FakeApple::new(vec![valid()]);
        let check = |t: &str| apple.check(t);
        let mut out = Vec::new();
        setup_from_reader(&mut format!("{token}\r\n").as_bytes(), &mut out, Some(&check), &path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
        let out = String::from_utf8(out).unwrap();
        assert_no_leak(&out, &token);

        // Refused, empty, too long, not text: nothing is saved and Apple is asked only once.
        let other = dir.join("other.txt");
        let apple = FakeApple::new(vec![Ok(TokenStatus::Refused { status: 403 })]);
        let check = |t: &str| apple.check(t);
        let e = setup_from_reader(&mut token.as_bytes(), &mut Vec::new(), Some(&check), &other).unwrap_err();
        assert!(e.to_string().contains("HTTP 403"), "{e}");
        assert_no_leak(&format!("{e:#}"), &token);
        for bad in [b"".to_vec(), vec![b'a'; INPUT_LIMIT + 5], vec![0xff, 0xfe, 0x41]] {
            assert!(setup_from_reader(&mut bad.as_slice(), &mut Vec::new(), Some(&check), &other).is_err());
        }
        assert_eq!(apple.asked.borrow().len(), 1);
        assert!(!other.exists());
        // --no-check: saved without asking.
        setup_from_reader(&mut token.as_bytes(), &mut Vec::new(), None, &other).unwrap();
        assert!(other.exists());
    }

    #[test]
    fn check_reports_the_source_and_apples_verdict_without_the_token() {
        let dir = TempDir::new("check");
        let path = dir.join("user-token.txt");
        let token = fake_token(450, 10);
        let never = |_: &str| -> Result<TokenStatus> { panic!("Apple must not be asked") };

        let e = check_token(None, &path, &mut Vec::new(), &never).unwrap_err();
        assert!(e.to_string().contains("Run `am setup`"), "{e}");

        save_token(&path, &token).unwrap();
        let mut out = Vec::new();
        let apple = FakeApple::new(vec![valid()]);
        check_token(None, &path, &mut out, &|t| apple.check(t)).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("saved in") && out.contains("storefront: au"), "{out}");
        #[cfg(windows)]
        assert!(out.contains("Only your Windows account"), "{out}");
        assert_no_leak(&out, &token);

        let apple = FakeApple::new(vec![Ok(TokenStatus::Refused { status: 401 })]);
        let mut out = Vec::new();
        let e = check_token(None, &path, &mut out, &|t| apple.check(t)).unwrap_err();
        assert!(e.to_string().contains("expired"), "{e}");
        assert_no_leak(&String::from_utf8(out).unwrap(), &token);

        // AM_USER_TOKEN wins over the file; extra text around a token is reported, not used.
        let env = fake_token(380, 11);
        let apple = FakeApple::new(vec![valid()]);
        let mut out = Vec::new();
        check_token(Some(Secret::from(format!(" {env}\n"))), &path, &mut out, &|t| apple.check(t)).unwrap();
        assert_eq!(*apple.asked.borrow(), vec![env.clone()]);
        assert!(String::from_utf8(out).unwrap().contains("AM_USER_TOKEN"));
        let e = check_token(Some(Secret::from(format!("media-user-token={env}"))), &path, &mut Vec::new(), &never).unwrap_err();
        assert!(e.to_string().contains("extra text"), "{e}");
        let e = check_token(Some(Secret::from("short".to_string())), &path, &mut Vec::new(), &never).unwrap_err();
        assert!(e.to_string().contains("too short"), "{e}");
    }

    // -- saving the token ----------------------------------------------------------------------

    #[test]
    fn the_token_is_saved_atomically_and_replaced_without_leftovers() {
        let dir = TempDir::new("save");
        let path = dir.join("user-token.txt");
        let (a, b) = (fake_token(400, 12), fake_token(420, 13));
        save_token(&path, &a).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), a);
        save_token(&path, &b).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), b);
        assert_eq!(dir.names(), ["user-token.txt"]);
        // A failed save (the target is a folder) leaves no temp file behind.
        let blocked = dir.join("blocked");
        fs::create_dir_all(blocked.join("inside")).unwrap();
        assert!(save_token(&blocked, &a).is_err());
        assert_eq!(dir.names(), ["blocked", "user-token.txt"]);
    }

    #[cfg(windows)]
    #[test]
    fn the_token_file_is_readable_only_by_the_current_user() {
        let dir = TempDir::new("dacl");
        let path = dir.join("user-token.txt");
        save_token(&path, &fake_token(400, 14)).unwrap();
        let sid = private::user_sid().unwrap();
        assert!(sid.starts_with("S-1-"), "{sid}");
        let sddl = private::dacl_sddl(&path).unwrap();
        assert!(sddl.starts_with("D:P"), "{sddl}");
        assert_eq!(sddl.matches('(').count(), 1, "one entry only: {sddl}");
        // The entry names this account: as its SID, or as an alias such as LA when this is the
        // built-in Administrator.
        let trustee = sddl.strip_suffix(')').and_then(|s| s.rsplit_once(";;;")).map(|(head, t)| (head, t.to_string()));
        let (head, trustee) = trustee.unwrap_or_else(|| panic!("{sddl}"));
        assert!(head.ends_with("(A;;FA"), "{sddl}");
        assert!(private::is_sid(&trustee, &sid), "{sddl}");
        assert!(private::is_owner_only(&path).unwrap());
        // Replacing the token keeps it private.
        save_token(&path, &fake_token(400, 15)).unwrap();
        assert!(private::is_owner_only(&path).unwrap(), "{}", private::dacl_sddl(&path).unwrap());
        // A file made the ordinary way inherits the folder's list: not private.
        let plain = dir.join("plain.txt");
        fs::write(&plain, "x").unwrap();
        assert!(!private::is_owner_only(&plain).unwrap(), "{}", private::dacl_sddl(&plain).unwrap());
    }

    #[test]
    fn owner_only_reads_sddl() {
        let sid = "S-1-5-21-1-2-3-1001";
        let me = |t: &str| t == sid;
        assert!(owner_only(&format!("D:P(A;;FA;;;{sid})"), &me));
        assert!(owner_only(&format!("D:PAI(A;;FA;;;{sid})"), &me));
        assert!(!owner_only(&format!("D:(A;;FA;;;{sid})"), &me));
        assert!(!owner_only(&format!("D:P(A;;FA;;;{sid})(A;;FA;;;SY)"), &me));
        assert!(!owner_only(&format!("D:P(A;;FA;;;SY)(A;;FA;;;{sid})"), &me));
        assert!(!owner_only(&format!("D:AI(A;ID;FA;;;SY)(A;ID;FA;;;{sid})"), &me));
        assert!(!owner_only(&format!("D:P(A;;FR;;;{sid})"), &me));
        assert!(!owner_only("D:P(A;;FA;;;S-1-5-18)", &me));
        assert!(!owner_only("D:P", &me));
        assert!(!owner_only("", &me));
        // The trustee reaches `is_me` as written, so an alias can be recognized.
        assert!(owner_only("D:P(A;;FA;;;LA)", &|t| t == "LA"));
    }

    #[cfg(windows)]
    #[test]
    fn sddl_aliases_are_read_as_the_accounts_they_name() {
        assert_eq!(private::canonical_sid("SY").unwrap(), "S-1-5-18");
        let admin = private::canonical_sid("LA").unwrap();
        assert!(admin.starts_with("S-1-5-21-") && admin.ends_with("-500"), "{admin}");
        let me = private::user_sid().unwrap();
        assert_eq!(private::canonical_sid(&me).unwrap(), me);
        // The built-in Administrator's token file reads back as `D:P(A;;FA;;;LA)`: owner-only
        // for that account, and for no other.
        assert!(owner_only("D:P(A;;FA;;;LA)", &|t| private::is_sid(t, &admin)));
        assert!(!owner_only("D:P(A;;FA;;;LA)", &|t| private::is_sid(t, "S-1-5-18")));
        assert!(owner_only("D:P(A;;FA;;;SY)", &|t| private::is_sid(t, "S-1-5-18")));
        assert!(!private::is_sid("not a SID", &me));
    }

    #[test]
    fn backups_are_stamped_and_never_overwritten_and_atomic_writes_leave_nothing() {
        let dir = TempDir::new("files");
        let path = dir.join("config.toml");
        fs::write(&path, "old").unwrap();
        let b1 = backup(&path, b"old", now()).unwrap();
        let b2 = backup(&path, b"older", now()).unwrap();
        assert_eq!(b1.file_name().unwrap(), "config.toml.amtui-backup-20261212-010203");
        assert_eq!(b2.file_name().unwrap(), "config.toml.amtui-backup-20261212-010203-1");
        assert_eq!(fs::read(&b1).unwrap(), b"old");
        assert_eq!(fs::read(&b2).unwrap(), b"older");
        write_atomic(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(dir.names().len(), 3, "{:?}", dir.names());
        assert!(write_atomic(&dir.join("missing").join("x.toml"), b"x").is_err());
        assert_eq!(dir.names().len(), 3, "{:?}", dir.names());
    }

    fn file_link(target: &Path, link: &Path) -> io::Result<()> {
        #[cfg(windows)]
        return std::os::windows::fs::symlink_file(target, link);
        #[cfg(unix)]
        return std::os::unix::fs::symlink(target, link);
    }

    #[test]
    fn real_file_is_the_path_itself_unless_it_is_a_link() {
        let dir = TempDir::new("real");
        let plain = dir.join("config.toml");
        assert_eq!(real_file(&plain).unwrap(), plain, "a missing file");
        fs::write(&plain, "a = 1\n").unwrap();
        assert_eq!(real_file(&plain).unwrap(), plain, "a plain file");
    }

    /// Links as a table (link, target as stored), for machines where symbolic links cannot be
    /// made (Windows without Developer Mode).
    fn fake_links(links: &[(&str, &str)]) -> impl Fn(&Path) -> io::Result<Option<PathBuf>> {
        let links: Vec<(PathBuf, PathBuf)> = links.iter().map(|(l, t)| (PathBuf::from(l), PathBuf::from(t))).collect();
        move |p: &Path| Ok(links.iter().find(|(l, _)| l == p).map(|(_, t)| t.clone()))
    }

    #[cfg(windows)]
    #[test]
    fn links_are_followed_to_the_file_they_name() {
        let links = fake_links(&[
            (r"C:\Users\x\.codex\config.toml", r"D:\dotfiles\codex.toml"),
            (r"D:\dotfiles\codex.toml", r"sync\config.toml"),
            (r"C:\Users\x\AppData\Roaming\Claude\claude_desktop_config.json", r"desktop.json"),
            (r"C:\loop\a", r"b"),
            (r"C:\loop\b", r"a"),
        ]);
        // A chain: an absolute target, then one relative to the link's folder.
        assert_eq!(follow_links(Path::new(r"C:\Users\x\.codex\config.toml"), &links).unwrap(), PathBuf::from(r"D:\dotfiles\sync\config.toml"));
        assert_eq!(
            follow_links(Path::new(r"C:\Users\x\AppData\Roaming\Claude\claude_desktop_config.json"), &links).unwrap(),
            PathBuf::from(r"C:\Users\x\AppData\Roaming\Claude\desktop.json")
        );
        assert_eq!(follow_links(Path::new(r"C:\plain.toml"), &links).unwrap(), PathBuf::from(r"C:\plain.toml"));
        let e = follow_links(Path::new(r"C:\loop\a"), &links).unwrap_err();
        assert!(e.to_string().contains("too many links"), "{e}");
        // Not there: the path itself (the file is created there). Unreadable: an error.
        let missing = |_: &Path| -> io::Result<Option<PathBuf>> { Err(io::ErrorKind::NotFound.into()) };
        assert_eq!(follow_links(Path::new(r"C:\new.toml"), &missing).unwrap(), PathBuf::from(r"C:\new.toml"));
        let denied = |_: &Path| -> io::Result<Option<PathBuf>> { Err(io::ErrorKind::PermissionDenied.into()) };
        assert!(follow_links(Path::new(r"C:\x.toml"), &denied).is_err());
    }

    #[test]
    fn a_config_that_is_a_link_is_edited_where_it_points_and_stays_a_link() {
        let dir = TempDir::new("link");
        let dotfiles = dir.join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let real = dotfiles.join("config.toml");
        let original = "model = \"gpt-5\"\n";
        fs::write(&real, original).unwrap();
        let link = dir.join("config.toml");
        // A relative link, as dotfile managers make them.
        if let Err(e) = file_link(&Path::new("dotfiles").join("config.toml"), &link) {
            // Windows allows symbolic links only with Developer Mode or as an administrator.
            eprintln!("skipped: this account cannot make symbolic links here ({e})");
            return;
        }
        assert_eq!(real_file(&link).unwrap(), real);

        let mut out = Vec::new();
        connect_codex(&link, Path::new(EXE), now(), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link is still a link");
        assert_eq!(fs::read_to_string(&real).unwrap(), format!("{original}\n[mcp_servers.amtui]\ncommand = {EXE_TOML}\n"));
        assert_eq!(fs::read_to_string(&link).unwrap(), fs::read_to_string(&real).unwrap());
        assert!(out.contains("is a link to"), "{out}");
        assert_eq!(dir.names(), ["config.toml", "dotfiles"], "no backup or temp file next to the link");
        let mut beside: Vec<String> = fs::read_dir(&dotfiles).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        beside.sort();
        assert_eq!(beside, ["config.toml", "config.toml.amtui-backup-20261212-010203"], "the backup is next to the real file");
        // Again: nothing to do, and still a link.
        connect_codex(&link, Path::new(EXE), now(), &mut Vec::new()).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());

        // A link whose file does not exist yet: the file is created where it points.
        let desktop_link = dir.join(DESKTOP_CONFIG);
        file_link(&Path::new("dotfiles").join("claude.json"), &desktop_link).unwrap();
        connect_desktop(&desktop_link, Path::new(EXE), now(), &mut Vec::new()).unwrap();
        assert!(fs::symlink_metadata(&desktop_link).unwrap().file_type().is_symlink());
        assert_eq!(desktop_registered(&fs::read_to_string(dotfiles.join("claude.json")).unwrap()).unwrap().as_deref(), Some(EXE));
        // write_atomic follows a link by itself too.
        write_atomic(&link, b"x = 1\n").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "x = 1\n");
    }

    #[test]
    fn utc_stamps() {
        assert_eq!(utc_stamp(UNIX_EPOCH), "19700101-000000");
        assert_eq!(utc_stamp(UNIX_EPOCH + Duration::from_secs(951_914_096)), "20000301-123456");
        assert_eq!(utc_stamp(now()), "20261212-010203");
        assert_eq!(utc_stamp(UNIX_EPOCH + Duration::from_secs(1_709_164_800)), "20240229-000000");
    }

    // -- Codex ---------------------------------------------------------------------------------

    fn codex(text: &str) -> Option<String> {
        codex_with_amtui(text, EXE).unwrap()
    }

    #[test]
    fn codex_an_empty_or_missing_config_gets_just_the_table() {
        let expected = format!("[mcp_servers.amtui]\ncommand = {EXE_TOML}\n");
        assert_eq!(codex("").unwrap(), expected);
        let dir = TempDir::new("codex-new");
        let config = dir.join(".codex").join("config.toml");
        let mut out = Vec::new();
        connect_codex(&config, Path::new(EXE), now(), &mut out).unwrap();
        assert_eq!(fs::read_to_string(&config).unwrap(), expected);
        assert_eq!(dir.names(), [".codex"]);
        assert_eq!(fs::read_dir(dir.join(".codex")).unwrap().count(), 1, "no backup of a file that was not there");
    }

    #[test]
    fn codex_a_config_without_the_table_keeps_every_byte_and_gains_it_at_the_end() {
        let original = "# Codex settings\nmodel = \"gpt-5\"  # the default\napproval_policy = 'on-request'\n\n\
                        [profiles.fast]\nmodel = 'o4-mini'\n\n[mcp_servers.other]\ncommand = \"npx\"\nargs = [\"-y\", \"x\"]\n";
        let expected = format!("{original}\n[mcp_servers.amtui]\ncommand = {EXE_TOML}\n");
        assert_eq!(codex(original).unwrap(), expected);
        // No final line break, a blank last line, CRLF line breaks.
        assert_eq!(codex("a = 1").unwrap(), format!("a = 1\n\n[mcp_servers.amtui]\ncommand = {EXE_TOML}\n"));
        assert_eq!(codex("a = 1\n\n").unwrap(), format!("a = 1\n\n[mcp_servers.amtui]\ncommand = {EXE_TOML}\n"));
        assert_eq!(codex("a = 1\r\n").unwrap(), format!("a = 1\r\n\r\n[mcp_servers.amtui]\r\ncommand = {EXE_TOML}\r\n"));
    }

    #[test]
    fn codex_the_same_path_is_left_alone() {
        let same = format!("[mcp_servers.amtui]\ncommand = {EXE_TOML}\nargs = []\n");
        assert_eq!(codex(&same), None);
        let literal = format!("[mcp_servers.amtui]\ncommand = '{EXE}'\n");
        assert_eq!(codex(&literal), None);
        let other_case = format!("[mcp_servers.amtui]\ncommand = '{}'\n", EXE.to_uppercase());
        assert_eq!(codex(&other_case), None);
        assert_eq!(codex_registered(&literal).unwrap().as_deref(), Some(EXE));
    }

    #[test]
    fn codex_another_path_changes_only_that_value() {
        let original = "# mine\n[mcp_servers.amtui]   # amtui\ncommand = \"C:\\\\old build\\\\am-mcp.exe\"   # old\n\
                        args = []\nenv = { AM_PLAYER = 'C:\\x\\am.exe' }\n\n[mcp_servers.amtui.env2]\nX = \"1\"\n\n[other]\nk = 1\n";
        let expected = original.replace("\"C:\\\\old build\\\\am-mcp.exe\"", EXE_TOML);
        assert_ne!(expected, original);
        assert_eq!(codex(original).unwrap(), expected);
        // Quoted and spaced header parts are the same table.
        let spaced = "[ mcp_servers . \"amtui\" ]\ncommand = 'C:\\old.exe'\n";
        assert_eq!(codex(spaced).unwrap(), format!("[ mcp_servers . \"amtui\" ]\ncommand = {EXE_TOML}\n"));
    }

    #[test]
    fn codex_a_table_without_a_command_gets_one_after_its_header() {
        assert_eq!(
            codex("[mcp_servers.amtui]\nargs = []\n").unwrap(),
            format!("[mcp_servers.amtui]\ncommand = {EXE_TOML}\nargs = []\n")
        );
        assert_eq!(
            codex("[mcp_servers.amtui]\n    args = []\n").unwrap(),
            format!("[mcp_servers.amtui]\n    command = {EXE_TOML}\n    args = []\n")
        );
        assert_eq!(codex("[mcp_servers.amtui]").unwrap(), format!("[mcp_servers.amtui]\ncommand = {EXE_TOML}\n"));
        // Only a sub-table of amtui so far: the table itself is added (valid TOML after it).
        let sub = "[mcp_servers.amtui.env]\nAM_PLAYER = 'C:\\am.exe'\n";
        assert_eq!(codex(sub).unwrap(), format!("{sub}\n[mcp_servers.amtui]\ncommand = {EXE_TOML}\n"));
    }

    #[test]
    fn codex_strings_arrays_and_comments_that_look_like_tables_are_not_tables() {
        let original = "notes = \"\"\"\n[mcp_servers.amtui]\ncommand = \"evil\"\n\"\"\"\n\
                        raw = '''\n[mcp_servers.amtui]\n'''\nmatrix = [\n  [1, 2],\n  [3]  # [mcp_servers.amtui]\n]\n\
                        inline = { a = \"[x]\", b = [1, { c = 2 }] }\n# [mcp_servers.amtui]\nwhen = 1979-05-27 07:32:00Z\n";
        let expected = format!("{original}\n[mcp_servers.amtui]\ncommand = {EXE_TOML}\n");
        assert_eq!(codex(original).unwrap(), expected);
    }

    #[test]
    fn codex_forms_it_does_not_edit_are_refused_and_the_file_is_untouched() {
        let refused = [
            "[mcp_servers]\namtui = { command = \"x\" }\n",
            "[mcp_servers]\namtui.command = \"x\"\n",
            "mcp_servers.amtui.command = \"x\"\n",
            "mcp_servers = { }\n",
            "[[mcp_servers]]\nname = \"x\"\n",
            "[mcp_servers.amtui]\ncommand = \"a\"\n[mcp_servers.amtui]\n",
            "a = \"unterminated\n",
            "a = \"\"\"never closed\n",
            "[broken\n",
            "key without value\n",
        ];
        let dir = TempDir::new("codex-refused");
        let config = dir.join("config.toml");
        for text in refused {
            assert!(codex_with_amtui(text, EXE).is_err(), "{text:?}");
            fs::write(&config, text).unwrap();
            let e = connect_codex(&config, Path::new(EXE), now(), &mut Vec::new()).unwrap_err();
            assert!(format!("{e:#}").contains("left as it is"), "{e:#}");
            assert_eq!(fs::read_to_string(&config).unwrap(), text);
            assert_eq!(dir.names(), ["config.toml"], "no backup or temp file for {text:?}");
        }
        // Other servers written inline are fine.
        assert!(codex("[mcp_servers]\nother = { command = \"x\" }\n").is_some());
    }

    #[test]
    fn codex_keeps_a_byte_order_mark() {
        assert_eq!(codex("\u{feff}a = 1\n").unwrap(), format!("\u{feff}a = 1\n\n[mcp_servers.amtui]\ncommand = {EXE_TOML}\n"));
    }

    #[test]
    fn codex_connect_backs_up_first_and_is_idempotent() {
        let dir = TempDir::new("codex-files");
        let config = dir.join("config.toml");
        let original = "model = \"gpt-5\"\n";
        fs::write(&config, original).unwrap();
        let mut out = Vec::new();
        connect_codex(&config, Path::new(EXE), now(), &mut out).unwrap();
        assert_eq!(fs::read_to_string(&config).unwrap(), format!("{original}\n[mcp_servers.amtui]\ncommand = {EXE_TOML}\n"));
        let names = dir.names();
        assert_eq!(names, ["config.toml", "config.toml.amtui-backup-20261212-010203"]);
        assert_eq!(fs::read_to_string(dir.join(&names[1])).unwrap(), original);
        // Again: nothing to do, no new backup.
        let mut out = Vec::new();
        connect_codex(&config, Path::new(EXE), now(), &mut out).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("Nothing to do"));
        assert_eq!(dir.names().len(), 2);
        // A new location: one more backup, the value replaced.
        connect_codex(&config, Path::new(r"D:\amtui\am-mcp.exe"), now(), &mut Vec::new()).unwrap();
        assert!(fs::read_to_string(&config).unwrap().ends_with("command = \"D:\\\\amtui\\\\am-mcp.exe\"\n"));
        assert_eq!(dir.names().len(), 3);
    }

    #[test]
    fn budget_codex_edit_of_a_1mb_config_under_100ms() {
        let mut text = String::from("# a very large config\nmodel = \"gpt-5\"\n\n");
        for i in 0..12_000 {
            text.push_str(&format!(
                "[mcp_servers.s{i}]\ncommand = \"C:\\\\tools\\\\server{i}.exe\"  # n{i}\nargs = [\"--a\", \"[b]\", '{i}']\nenv = {{ K = \"v{i}\" }}\n\n"
            ));
            if i == 6_000 {
                text.push_str("[mcp_servers.amtui]\ncommand = 'C:\\old\\am-mcp.exe'\n\n");
            }
        }
        assert!(text.len() > 1_000_000, "{}", text.len());
        let t = Instant::now();
        let new = codex(&text).unwrap();
        let elapsed = t.elapsed();
        assert_eq!(new, text.replace("'C:\\old\\am-mcp.exe'", EXE_TOML));
        assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");
    }

    // -- Claude Desktop ------------------------------------------------------------------------

    fn desktop(text: &str) -> Option<String> {
        desktop_with_amtui(text, EXE).unwrap()
    }

    fn fresh_desktop() -> String {
        format!("{{\n  \"mcpServers\": {{\n    \"amtui\": {{\n      \"command\": {EXE_JSON}\n    }}\n  }}\n}}")
    }

    #[test]
    fn desktop_a_missing_or_empty_config_is_created() {
        assert_eq!(desktop("").unwrap(), format!("{}\n", fresh_desktop()));
        assert_eq!(desktop("{}").unwrap(), fresh_desktop());
        assert_eq!(desktop("{ }\n").unwrap(), format!("{}\n", fresh_desktop()));
        let dir = TempDir::new("desktop-new");
        let config = dir.join("Claude").join(DESKTOP_CONFIG);
        connect_desktop(&config, Path::new(EXE), now(), &mut Vec::new()).unwrap();
        let written = fs::read_to_string(&config).unwrap();
        assert_eq!(written, format!("{}\n", fresh_desktop()));
        let v: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(v["mcpServers"]["amtui"]["command"], EXE);
        assert_eq!(fs::read_dir(dir.join("Claude")).unwrap().count(), 1);
    }

    #[test]
    fn desktop_other_servers_and_keys_are_kept_in_their_order() {
        let original = "{\n  \"globalShortcut\": \"Ctrl+Space\",\n  \"mcpServers\": {\n    \"zeta\": {\n      \"command\": \"z.exe\",\n      \
                        \"args\": [\"--flag\", \"{\"]\n    },\n    \"alpha\": {\n      \"command\": \"a.exe\"\n    }\n  },\n  \"preferences\": {\"theme\": \"dark\"}\n}\n";
        let expected = original.replace(
            "\"a.exe\"\n    }\n  },",
            &format!("\"a.exe\"\n    }},\n    \"amtui\": {{\n      \"command\": {EXE_JSON}\n    }}\n  }},"),
        );
        assert_ne!(expected, original);
        assert_eq!(desktop(original).unwrap(), expected);
        // No mcpServers yet: added as the last key, in the file's own indentation.
        let original = "{\n    \"theme\": \"dark\",\n    \"zoom\": 1.5\n}";
        let expected = format!(
            "{{\n    \"theme\": \"dark\",\n    \"zoom\": 1.5,\n    \"mcpServers\": {{\n        \"amtui\": {{\n            \"command\": {EXE_JSON}\n        }}\n    }}\n}}"
        );
        assert_eq!(desktop(original).unwrap(), expected);
    }

    #[test]
    fn desktop_an_existing_entry_gets_only_its_command_changed() {
        let original = "{\"mcpServers\": {\"amtui\": {\"args\": [\"-v\"], \"command\": \"C:\\\\old\\\\am-mcp.exe\", \"env\": {\"A\": \"1\"}}}}";
        let expected = original.replace("\"C:\\\\old\\\\am-mcp.exe\"", EXE_JSON);
        assert_eq!(desktop(original).unwrap(), expected);
        let same = format!("{{\"mcpServers\": {{\"amtui\": {{\"command\": {EXE_JSON}}}}}}}");
        assert_eq!(desktop(&same), None);
        assert_eq!(desktop_registered(&same).unwrap().as_deref(), Some(EXE));
        // An entry without a command gains one; an entry that is not an object becomes one.
        let v: Value = serde_json::from_str(&desktop("{\"mcpServers\": {\"amtui\": {\"args\": []}}}").unwrap()).unwrap();
        assert_eq!(v, json!({"mcpServers": {"amtui": {"args": [], "command": EXE}}}));
        let v: Value = serde_json::from_str(&desktop("{\"mcpServers\": {\"amtui\": null}}").unwrap()).unwrap();
        assert_eq!(v, json!({"mcpServers": {"amtui": {"command": EXE}}}));
    }

    #[test]
    fn desktop_compact_crlf_and_bom_files_keep_their_style() {
        assert_eq!(
            desktop("{\"mcpServers\":{\"a\":{\"command\":\"a.exe\"}}}").unwrap(),
            format!("{{\"mcpServers\":{{\"a\":{{\"command\":\"a.exe\"}}, \"amtui\": {{\"command\": {EXE_JSON}}}}}}}")
        );
        let crlf = "\u{feff}{\r\n  \"a\": 1\r\n}\r\n";
        assert_eq!(
            desktop(crlf).unwrap(),
            format!("\u{feff}{{\r\n  \"a\": 1,\r\n  \"mcpServers\": {{\r\n    \"amtui\": {{\r\n      \"command\": {EXE_JSON}\r\n    }}\r\n  }}\r\n}}\r\n")
        );
    }

    #[test]
    fn desktop_malformed_json_is_refused_without_writing() {
        let dir = TempDir::new("desktop-bad");
        let config = dir.join(DESKTOP_CONFIG);
        for bad in ["{\"mcpServers\": {", "[1, 2]", "{\"mcpServers\": []}", "{\"a\": 1,}", "// comment\n{}", "\"text\""] {
            assert!(desktop_with_amtui(bad, EXE).is_err(), "{bad}");
            fs::write(&config, bad).unwrap();
            let e = connect_desktop(&config, Path::new(EXE), now(), &mut Vec::new()).unwrap_err();
            assert!(format!("{e:#}").contains("left as it is"), "{e:#}");
            assert_eq!(fs::read_to_string(&config).unwrap(), bad);
            assert_eq!(dir.names(), [DESKTOP_CONFIG], "no backup or temp file for {bad}");
        }
    }

    #[test]
    fn desktop_connect_backs_up_first_and_is_idempotent() {
        let dir = TempDir::new("desktop-files");
        let config = dir.join(DESKTOP_CONFIG);
        let original = "{\n  \"mcpServers\": {\n    \"other\": {\"command\": \"o.exe\"}\n  }\n}\n";
        fs::write(&config, original).unwrap();
        connect_desktop(&config, Path::new(EXE), now(), &mut Vec::new()).unwrap();
        let names = dir.names();
        assert_eq!(names, [DESKTOP_CONFIG.to_string(), format!("{DESKTOP_CONFIG}.amtui-backup-20261212-010203")]);
        assert_eq!(fs::read_to_string(dir.join(&names[1])).unwrap(), original);
        let v: Value = serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(v, json!({"mcpServers": {"other": {"command": "o.exe"}, "amtui": {"command": EXE}}}));
        let mut out = Vec::new();
        connect_desktop(&config, Path::new(EXE), now(), &mut out).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("Nothing to do"));
        assert_eq!(dir.names().len(), 2);
    }

    #[test]
    fn budget_desktop_merge_into_2000_servers_under_100ms() {
        let mut text = String::from("{\n  \"globalShortcut\": \"\",\n  \"mcpServers\": {\n");
        for i in 0..2_000 {
            text.push_str(&format!(
                "    \"server{i}\": {{\n      \"command\": \"C:\\\\tools\\\\s{i}.exe\",\n      \"args\": [\"--port\", \"{i}\", \"}}{{\"],\n      \"env\": {{\"K\": \"v{i}\"}}\n    }},\n"
            ));
        }
        text.push_str("    \"last\": {\"command\": \"l.exe\"}\n  }\n}\n");
        let t = Instant::now();
        let new = desktop(&text).unwrap();
        let elapsed = t.elapsed();
        assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");
        assert!(new.starts_with(&text[..text.len() - "\n  }\n}\n".len()]), "everything before the insertion is kept");
        let v: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(v["mcpServers"].as_object().unwrap().len(), 2_002);
        assert_eq!(v["mcpServers"]["amtui"]["command"], EXE);
    }

    // -- Claude Code ---------------------------------------------------------------------------

    const GET_SAME: &str = "amtui:\n  Scope: User config (available in all your projects)\n  Status: \u{1b}[32mConnected\u{1b}[0m\n  Type: stdio\n  \
                            Command: C:\\Users\\Jane Doe\\AppData\\Local\\Programs\\amtui\\am-mcp.exe\n  Args: \n";

    #[test]
    fn claude_code_not_on_path_prints_the_command() {
        let runner = FakeRunner::new(vec![]);
        let mut out = Vec::new();
        connect_claude_code(&runner, None, Path::new(EXE), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains(&format!("claude mcp add --scope user amtui -- \"{EXE}\"")), "{out}");
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn claude_code_adds_when_missing_and_does_nothing_when_present() {
        let claude = Path::new(r"C:\npm\claude.cmd");
        let runner = FakeRunner::new(vec![(false, "No MCP server found with name: amtui"), (true, "Added stdio MCP server amtui")]);
        connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut Vec::new()).unwrap();
        assert_eq!(runner.calls(), [format!("claude.cmd mcp get amtui"), format!("claude.cmd mcp add --scope user amtui -- {EXE}")]);

        let runner = FakeRunner::new(vec![(true, GET_SAME)]);
        let mut out = Vec::new();
        connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut out).unwrap();
        assert_eq!(runner.calls().len(), 1);
        assert!(String::from_utf8(out).unwrap().contains("Nothing to do"));
    }

    #[test]
    fn claude_code_another_path_is_replaced_in_user_scope_only() {
        let claude = Path::new(r"C:\bin\claude.exe");
        let other = GET_SAME.replace("Jane Doe", "old");
        let runner = FakeRunner::new(vec![(true, &other), (true, "Removed"), (true, "Added")]);
        connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut Vec::new()).unwrap();
        assert_eq!(
            runner.calls(),
            ["claude.exe mcp get amtui".to_string(), "claude.exe mcp remove --scope user amtui".into(), format!("claude.exe mcp add --scope user amtui -- {EXE}")]
        );

        let local = other.replace("User config (available in all your projects)", "Local config (private to you in this project)");
        let runner = FakeRunner::new(vec![(true, &local)]);
        let e = connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut Vec::new()).unwrap_err();
        assert!(e.to_string().contains("claude mcp remove amtui"), "{e}");
        assert_eq!(runner.calls().len(), 1, "nothing removed or added");

        let runner = FakeRunner::new(vec![(false, ""), (false, "boom")]);
        let e = connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut Vec::new()).unwrap_err();
        assert!(e.to_string().contains("boom") && e.to_string().contains("claude mcp add --scope user"), "{e}");
    }

    #[test]
    fn claude_code_this_path_for_this_folder_only_still_gets_a_user_scope_entry() {
        let claude = Path::new(r"C:\bin\claude.exe");
        let local_same = GET_SAME.replace("User config (available in all your projects)", "Local config (private to you in this project)");
        let add = format!("claude.exe mcp add --scope user amtui -- {EXE}");

        let runner = FakeRunner::new(vec![(true, &local_same), (true, "Added stdio MCP server amtui to user config")]);
        let mut out = Vec::new();
        connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut out).unwrap();
        assert_eq!(runner.calls(), ["claude.exe mcp get amtui".to_string(), add.clone()]);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("this folder only") && out.contains("registered for every project"), "{out}");
        assert!(!out.contains("Nothing to do"), "{out}");

        // A project-scope entry, and a user-scope one already behind it.
        let project_same = GET_SAME.replace("User config (available in all your projects)", "Project config (shared via .mcp.json)");
        let runner = FakeRunner::new(vec![(true, &project_same), (false, "MCP server amtui already exists in user config")]);
        let mut out = Vec::new();
        connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut out).unwrap();
        assert_eq!(runner.calls(), ["claude.exe mcp get amtui".to_string(), add]);
        assert!(String::from_utf8(out).unwrap().contains("from another folder"));

        // "already exists" with a user-scope entry seen as missing is still a failure.
        let runner = FakeRunner::new(vec![(false, ""), (false, "MCP server amtui already exists in user config")]);
        assert!(connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut Vec::new()).is_err());

        // --list says it too.
        let places = Places { claude: Some(claude.to_path_buf()), ..Places::default() };
        let mut out = Vec::new();
        list_clients(&mut out, &places, Some(Path::new(EXE)), &FakeRunner::new(vec![(true, &local_same)])).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Claude Code     connected in this folder only"), "{out}");
        let mut out = Vec::new();
        list_clients(&mut out, &places, Some(Path::new(EXE)), &FakeRunner::new(vec![(true, GET_SAME)])).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("Claude Code     connected\n"));
    }

    // -- finding clients and --list -------------------------------------------------------------

    #[test]
    fn programs_are_found_on_path_with_pathext() {
        let dir = TempDir::new("path");
        let (a, b) = (dir.join("a"), dir.join("b c"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(b.join("claude.cmd"), "").unwrap();
        fs::write(a.join("codex"), "").unwrap(); // no extension: not runnable on Windows
        let path = std::env::join_paths([a.clone(), b.clone()]).unwrap();
        assert_eq!(find_program("claude", &path, ".COM;.EXE;.BAT;.CMD"), Some(b.join("claude.cmd")));
        assert_eq!(find_program("codex", &path, ".COM;.EXE;.BAT;.CMD"), None);
        assert_eq!(find_program("claude", OsStr::new(""), ".EXE"), None);
    }

    #[test]
    fn codex_home_wins_over_the_home_folder() {
        let home = Some(PathBuf::from(r"C:\Users\x"));
        assert_eq!(codex_config_path(None, home.clone()), Some(PathBuf::from(r"C:\Users\x\.codex\config.toml")));
        assert_eq!(codex_config_path(Some(OsString::from(r"D:\codex")), home.clone()), Some(PathBuf::from(r"D:\codex\config.toml")));
        assert_eq!(codex_config_path(Some(OsString::new()), home), Some(PathBuf::from(r"C:\Users\x\.codex\config.toml")));
        assert_eq!(codex_config_path(None, None), None);
    }

    #[test]
    fn packaged_claude_desktop_configs_are_found() {
        let dir = TempDir::new("packages");
        let roaming = dir.join("Packages").join("Claude_pzs8sxrjxfjjc").join("LocalCache").join("Roaming").join("Claude");
        fs::create_dir_all(&roaming).unwrap();
        fs::create_dir_all(dir.join("Packages").join("Other_1").join("LocalCache")).unwrap();
        assert!(packaged_desktop_configs(&dir.0).is_empty(), "no config file yet");
        fs::write(roaming.join(DESKTOP_CONFIG), "{}").unwrap();
        assert_eq!(packaged_desktop_configs(&dir.0), [roaming.join(DESKTOP_CONFIG)]);
        assert!(packaged_desktop_configs(&dir.join("nowhere")).is_empty());
    }

    #[test]
    fn list_shows_each_client_and_whether_amtui_is_connected() {
        let dir = TempDir::new("list");
        let codex_config = dir.join("codex").join("config.toml");
        fs::create_dir_all(codex_config.parent().unwrap()).unwrap();
        fs::write(&codex_config, format!("[mcp_servers.amtui]\ncommand = {EXE_TOML}\n")).unwrap();
        let desktop_dir = dir.join("Claude");
        fs::create_dir_all(&desktop_dir).unwrap();
        fs::write(desktop_dir.join(DESKTOP_CONFIG), "{\"mcpServers\": {\"amtui\": {\"command\": \"C:\\\\old.exe\"}}}").unwrap();
        let places = Places {
            claude: Some(PathBuf::from("claude.exe")),
            codex: None,
            codex_config: Some(codex_config),
            desktop_dir: Some(desktop_dir),
            desktop_packaged: Vec::new(),
        };
        let runner = FakeRunner::new(vec![(false, "No MCP server found")]);
        let mut out = Vec::new();
        list_clients(&mut out, &places, Some(Path::new(EXE)), &runner).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Claude Code     found; not connected: run `am connect claude-code`"), "{out}");
        assert!(out.contains("Codex           connected"), "{out}");
        assert!(out.contains("Claude Desktop  found; amtui runs C:\\old.exe"), "{out}");

        let nothing = Places { codex_config: Some(dir.join("none").join("config.toml")), desktop_dir: Some(dir.join("none")), ..Places::default() };
        let mut out = Vec::new();
        list_clients(&mut out, &nothing, None, &FakeRunner::new(vec![])).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.matches("not found").count(), 3, "{out}");
    }

    #[test]
    fn connect_reaches_each_client_through_its_place() {
        let dir = TempDir::new("connect");
        let places = Places {
            claude: None,
            codex: None,
            codex_config: Some(dir.join("codex").join("config.toml")),
            desktop_dir: Some(dir.join("Claude")),
            desktop_packaged: Vec::new(),
        };
        let runner = FakeRunner::new(vec![]);
        for client in ["claude-code", "codex", "claude-desktop"] {
            let client = AiClient::parse(client).unwrap();
            let mut out = Vec::new();
            connect(client, Path::new(EXE), &places, &runner, now(), &mut out).unwrap();
            let out = String::from_utf8(out).unwrap();
            if client != AiClient::ClaudeCode {
                assert!(out.contains("does not seem to be installed yet"), "{out}");
            }
        }
        // Installed now (its folder exists): no such note.
        let mut out = Vec::new();
        connect(AiClient::ClaudeDesktop, Path::new(r"D:\am-mcp.exe"), &places, &runner, now(), &mut out).unwrap();
        assert!(!String::from_utf8(out).unwrap().contains("not seem"));
        connect(AiClient::ClaudeDesktop, Path::new(EXE), &places, &runner, now(), &mut Vec::new()).unwrap();
        assert_eq!(codex_registered(&fs::read_to_string(dir.join("codex").join("config.toml")).unwrap()).unwrap().as_deref(), Some(EXE));
        let desktop = fs::read_to_string(dir.join("Claude").join(DESKTOP_CONFIG)).unwrap();
        assert_eq!(desktop_registered(&desktop).unwrap().as_deref(), Some(EXE));
        assert!(AiClient::parse("chatgpt").is_none());
    }

    #[test]
    fn helpers() {
        assert!(same_path(r"C:\A\b.exe", "c:/a/B.EXE"));
        assert!(same_path(r"\\?\C:\A\b.exe", r#""C:\A\b.exe""#));
        assert!(!same_path(r"C:\A\b.exe", r"C:\A\c.exe"));
        assert_eq!(strip_ansi("\u{1b}[1mCommand:\u{1b}[0m x"), "Command: x");
        assert_eq!(toml_basic("C:\\a \"b\"\t"), "\"C:\\\\a \\\"b\\\"\\u0009\"");
        assert_eq!(toml_text::unescape_basic(r"C:\\a\u00e9\t"), Some("C:\\a\u{e9}\t".to_string()));
        assert_eq!(toml_text::unescape_basic(r"\q"), None);
        assert_eq!(scrub("the token abc leaked", "abc"), "the token [token] leaked");
    }
}
