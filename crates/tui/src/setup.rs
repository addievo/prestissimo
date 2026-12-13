//! `prestissimo setup` and `prestissimo connect`: first-run setup for anyone.
//!
//! `prestissimo setup` gets the Apple Music user token (the `media-user-token` cookie of music.apple.com)
//! from Apple's own sign-in: a small window with music.apple.com's sign-in, where the user signs
//! in and the token is picked up by itself (see [`crate::login`]). `prestissimo setup --paste`, and the
//! fallback when that window cannot open, asks for the token instead, with echo off. Either way
//! it is checked with one cheap Apple request and saved to `%APPDATA%\prestissimo\user-token.txt`:
//! written atomically, and readable only by the current user from the moment the file exists.
//! The token is never echoed, printed or logged, not even in part; only the number of characters
//! received is shown while it is pasted.
//!
//! `prestissimo connect <client>` registers prestissimo-mcp with Claude Code, Codex or Claude Desktop. Config files
//! are edited as text, so every byte outside prestissimo's own entry stays as it was (comments, order,
//! formatting); they are backed up first and replaced atomically. A config that is a symbolic
//! link is edited where the link points, so the link stays a link. Every function that edits a
//! file takes its path, so the tests only ever touch temporary folders.

use crate::login;
use prestissimo_apple::TokenStatus;
use anyhow::{anyhow, bail, Context, Result};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::{json, Value};
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The name prestissimo's MCP server is registered under in every AI client.
pub const SERVER_NAME: &str = "prestissimo";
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
  prestissimo setup                 sign in to Apple Music in Apple's own sign-in window; prestissimo picks up
                           your token, checks it and saves it
  prestissimo setup --paste         paste the token yourself instead (it stays hidden)
  prestissimo setup --check         tell whether a token is set up and Apple Music accepts it
  prestissimo setup --token-stdin   read the token from standard input, for scripts
  prestissimo setup --no-check      save the token without asking Apple Music first (offline)
  prestissimo setup --sign-out      sign out: delete the saved token and the sign-in window's data
";

const CONNECT_USAGE: &str = "\
Usage:
  prestissimo connect claude-code      register prestissimo with Claude Code (every project)
  prestissimo connect codex            add prestissimo to Codex's config.toml
  prestissimo connect claude-desktop   add prestissimo to Claude Desktop's config
  prestissimo connect claude-web       use prestissimo from claude.ai (web and mobile): deploys your own relay
                              to your Cloudflare account (free) and links this PC to it
  prestissimo connect claude-web --code       show the approval code (and connector URL) again
  prestissimo connect claude-web --revoke     sign out every AI client connected through the relay
  prestissimo connect claude-web --new-code   make a new approval code (the old one stops working) and
                                     sign out every AI client
  prestissimo connect claude-web --remove     unlink this PC: sign everyone out, stop prestissimo-relay, forget it
  prestissimo connect --list           show which AI clients are found and connected
";

const INTRO: &str = "\
prestissimo plays music with your own Apple Music subscription, so it needs your media-user-token:\r\n\
the sign-in cookie music.apple.com keeps after you sign in. To copy it, sign in at\r\n\
https://music.apple.com, open the browser's developer tools (F12), go to Application (Chrome,\r\n\
Edge) or Storage (Firefox, Safari), then Cookies, https://music.apple.com, and copy the Value\r\n\
of media-user-token. Treat it like a password: prestissimo keeps it where only your Windows account\r\n\
can read it.\r\n";

const WINDOW_INTRO: &str = "\
prestissimo plays music with your own Apple Music subscription, so it needs you to sign in. A window
opens with Apple's own sign-in for music.apple.com: sign in there (click Sign In if the page does
not ask by itself). prestissimo then picks up the sign-in token by itself, checks it with Apple Music
and keeps it where only your Windows account can read it. Esc or closing the window cancels.
";

const NEXT_STEPS: &str = "
Next steps:
  prestissimo               start the player (its first start syncs your library)
  prestissimo connect claude-code    let Claude Code control it (also: codex, claude-desktop)
  prestissimo connect --list         see which AI clients are connected
";

/// Runs `prestissimo setup ...` or `prestissimo connect ...`; `args` are the command-line arguments after `prestissimo`.
pub fn run(args: &[String]) -> Result<()> {
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    match args.first().map(String::as_str) {
        Some("setup") => setup_command(&rest),
        Some("connect") => connect_command(&rest),
        other => bail!("unknown command `{}`", other.unwrap_or("")),
    }
}

// ---------------------------------------------------------------------------------------------
// prestissimo setup
// ---------------------------------------------------------------------------------------------

/// Asks Apple Music about a token (a fake in tests).
type Checker<'a> = dyn Fn(&str) -> Result<TokenStatus> + 'a;

fn setup_command(args: &[&str]) -> Result<()> {
    if args.contains(&"--sign-out") {
        if args.len() > 1 {
            bail!("`--sign-out` goes alone\n\n{SETUP_USAGE}");
        }
        let profile = login::Config::apple().user_data;
        return sign_out(&token_path()?, &profile, env_token().is_some(), &mut io::stdout().lock());
    }
    let (mut check, mut from_stdin, mut ask_apple, mut paste) = (false, false, true, false);
    for a in args {
        match *a {
            "--check" => check = true,
            "--token-stdin" => from_stdin = true,
            "--no-check" => ask_apple = false,
            "--paste" => paste = true,
            "-h" | "--help" | "help" => {
                print!("{SETUP_USAGE}");
                return Ok(());
            }
            other => bail!("unknown option `{other}` for `prestissimo setup`\n\n{SETUP_USAGE}"),
        }
    }
    if check && (from_stdin || !ask_apple || paste) {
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
        let saved = if paste || from_stdin {
            // The token is read with echo off; `--token-stdin` only skips the explanation.
            let mut keys = TerminalKeys::raw()?;
            let saved = interactive_setup(&mut keys, &mut out, checker, &mut open_apple_music, &path, !from_stdin);
            drop(keys);
            saved?
        } else {
            // Apple's sign-in window; the terminal is not in raw mode meanwhile, so Ctrl+C there
            // works as usual (it closes the window).
            let validator: Option<login::Validator> = if ask_apple { Some(Arc::new(apple_check)) } else { None };
            let outcome = window_sign_in(&mut out, validator, &path)?;
            let mut terminal = || -> Result<Box<dyn Keys>> { Ok(Box::new(TerminalKeys::raw()?)) };
            finish_window_setup(outcome, &mut terminal, &mut out, checker, &mut open_apple_music, &path)?
        };
        if !saved {
            return Ok(());
        }
    } else {
        // A script: `Get-Content token.txt | prestissimo setup --token-stdin`.
        setup_from_reader(&mut stdin.lock(), &mut out, checker, &path)?;
    }
    print_next_steps(&mut out, env_token().is_some())
}

/// Where the token is saved: `%APPDATA%\prestissimo\user-token.txt`, where prestissimo-apple reads it.
pub fn token_path() -> Result<PathBuf> {
    if std::env::var_os("APPDATA").is_none_or(|v| v.is_empty()) {
        bail!("APPDATA is not set, so there is nowhere to save the token");
    }
    Ok(prestissimo_apple::config_dir().join("user-token.txt"))
}

fn env_token() -> Option<Secret> {
    std::env::var("PRESTISSIMO_USER_TOKEN").ok().filter(|t| !t.trim().is_empty()).map(Secret::from)
}

/// `prestissimo setup --sign-out`: deletes the saved token (`token`) and the sign-in window's browser
/// profile (`profile`, should one be left over), then says so on one line. Nothing there is not an
/// error. A token in `PRESTISSIMO_USER_TOKEN` cannot be deleted from here: a second line says the
/// player still uses it.
pub(crate) fn sign_out(token: &Path, profile: &Path, env_set: bool, out: &mut dyn Write) -> Result<()> {
    let had_token = match fs::remove_file(token) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => bail!("Could not delete the saved token {}: {e}", token.display()),
    };
    match fs::remove_dir_all(profile) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => bail!("Deleted the token, but not the sign-in window's data in {}: {e}", profile.display()),
    }
    if had_token {
        writeln!(out, "Signed out of Apple Music: the saved token and the sign-in window's data are deleted.")?;
    } else {
        writeln!(out, "Already signed out: no token is saved (the sign-in window's data is deleted too).")?;
    }
    if env_set {
        writeln!(out, "PRESTISSIMO_USER_TOKEN is still set in your environment, and prestissimo uses it: remove it to sign out fully.")?;
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod sign_out_tests {
    use super::sign_out;

    #[test]
    fn sign_out_deletes_the_token_and_the_sign_in_profile_and_says_so_on_one_line() {
        let dir = std::env::temp_dir().join(format!("prestissimo-sign-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (token, profile) = (dir.join("user-token.txt"), dir.join("login-webview"));
        std::fs::create_dir_all(profile.join("Default")).unwrap();
        std::fs::write(profile.join("Default").join("Cookies"), "made-up cookie jar").unwrap();
        std::fs::write(&token, "made-up-token").unwrap();
        let mut out = Vec::new();
        sign_out(&token, &profile, false, &mut out).unwrap();
        assert!(!token.exists() && !profile.exists(), "both are gone");
        let said = String::from_utf8(out).unwrap();
        assert_eq!(said.lines().count(), 1, "{said}");
        assert!(said.starts_with("Signed out of Apple Music"), "{said}");
        assert!(!said.contains("made-up"), "never shows the token");

        // Again: nothing left to delete is not an error.
        let mut out = Vec::new();
        sign_out(&token, &profile, true, &mut out).unwrap();
        let said = String::from_utf8(out).unwrap();
        assert!(said.starts_with("Already signed out"), "{said}");
        assert!(said.contains("PRESTISSIMO_USER_TOKEN"), "a token in the environment is still used: {said}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

pub(crate) fn apple_check(token: &str) -> Result<TokenStatus> {
    prestissimo_apple::Client::with_user_token(token)?.check_user_token()
}

/// `prestissimo setup` on a terminal: explains Apple's sign-in window and opens it until the sign-in ends.
fn window_sign_in(out: &mut dyn Write, check: Option<login::Validator>, path: &Path) -> Result<login::Outcome> {
    write!(out, "\nApple Music sign-in\n\n{WINDOW_INTRO}\n")?;
    if path.exists() {
        write!(out, "A token is already saved; a new one that works replaces it.\n\n")?;
    }
    writeln!(out, "Opening Apple's sign-in window...")?;
    out.flush()?;
    let mut save = |token: &str| save_token(path, token);
    login::sign_in(&login::Config::apple(), check, &mut save, out)
}

/// What `prestissimo setup` does once the sign-in window has closed. Saved: says so. Apple Music could
/// not be asked about the token: asks whether to save it anyway, as the paste flow does. The
/// window could not be used: one plain sentence why, then the paste flow. `keys` puts the
/// terminal in raw mode for a question (only then). True when a token was saved.
pub(crate) fn finish_window_setup(
    outcome: login::Outcome,
    keys: &mut dyn FnMut() -> Result<Box<dyn Keys>>,
    out: &mut dyn Write,
    check: Option<&Checker<'_>>,
    open_browser: &mut dyn FnMut() -> Result<()>,
    path: &Path,
) -> Result<bool> {
    match outcome {
        login::Outcome::Saved { storefront } => {
            match storefront {
                // The sign-in window already said "Signed in" when it found the token.
                Some(storefront) => writeln!(out, "Apple Music accepts the token (storefront: {storefront}).")?,
                None => writeln!(out, "Signed in.")?,
            }
            writeln!(out, "Saved to {} (only your Windows account can read it).", path.display())?;
            out.flush()?;
            Ok(true)
        }
        login::Outcome::Cancelled => {
            writeln!(out, "Cancelled; nothing was saved.")?;
            out.flush()?;
            Ok(false)
        }
        login::Outcome::Unchecked { token, why } => {
            let mut keys = keys()?;
            if !ask_save_unchecked(&mut *keys, out, &why)? {
                return Ok(false);
            }
            save_token(path, token.as_str())?;
            write!(out, "Saved to {} (only your Windows account can read it).\r\n", path.display())?;
            out.flush()?;
            Ok(true)
        }
        login::Outcome::Unavailable(why) => {
            writeln!(out, "{why}")?;
            let mut keys = keys()?;
            interactive_setup(&mut *keys, out, check, open_browser, path, true)
        }
    }
}

fn print_next_steps(out: &mut dyn Write, env_set: bool) -> Result<()> {
    if env_set {
        writeln!(
            out,
            "\nNote: PRESTISSIMO_USER_TOKEN is set in your environment, and prestissimo uses it instead of the saved \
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
    // mark, which `trim` does not treat as space: `Get-Content token.txt | prestissimo setup --token-stdin`.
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
pub(crate) fn scrub(text: &str, token: &str) -> String {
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
    /// prestissimo as usual during a slow request (raw mode turns Ctrl+C into a plain key).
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

/// Drops the events already waiting when a prompt is shown: keys pressed while prestissimo was busy,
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

/// Apple Music could not be asked about a token: whether to save it anyway (no unless y). Says
/// so when nothing is saved.
fn ask_save_unchecked(keys: &mut dyn Keys, out: &mut dyn Write, why: &str) -> Result<bool> {
    write!(out, "Could not ask Apple Music about it: {why}\r\nSave it without checking? [y/N] ")?;
    out.flush()?;
    discard_waiting(keys)?;
    if read_yes_no(keys, out)? != Some(true) {
        write!(out, "Nothing was saved. Run `prestissimo setup` again when you are online.\r\n")?;
        out.flush()?;
        return Ok(false);
    }
    Ok(true)
}

fn cancelled(out: &mut dyn Write) -> Result<bool> {
    write!(out, "Cancelled; nothing was saved.\r\n")?;
    out.flush()?;
    Ok(false)
}

/// The interactive `prestissimo setup`: explains the token, offers to open music.apple.com, reads the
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
            // Ctrl+C must stop prestissimo meanwhile. Nothing is saved yet, so stopping is harmless.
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
                    if !ask_save_unchecked(keys, out, &why)? {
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

/// `prestissimo setup` with the token on standard input (a pipe or a file, not a terminal).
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

/// `prestissimo setup --check`: where the token comes from and whether Apple Music accepts it. An error
/// when there is none or it does not work. `env` is PRESTISSIMO_USER_TOKEN, which wins over the file.
pub(crate) fn check_token(env: Option<Secret>, path: &Path, out: &mut dyn Write, check: &Checker<'_>) -> Result<()> {
    let token = match env {
        Some(t) => {
            writeln!(out, "Token: from the PRESTISSIMO_USER_TOKEN environment variable (it wins over {}).", path.display())?;
            t
        }
        None => {
            let text = match fs::read(path) {
                Ok(bytes) => Secret::from(String::from_utf8(bytes).map_err(|_| anyhow!("{} is not text. Run `prestissimo setup`.", path.display()))?),
                Err(e) if e.kind() == io::ErrorKind::NotFound => bail!("No Apple Music token is set up. Run `prestissimo setup`."),
                Err(e) => return Err(anyhow!(e).context(format!("reading {}", path.display()))),
            };
            writeln!(out, "Token: saved in {}", path.display())?;
            match private::is_owner_only(path) {
                Ok(true) => writeln!(out, "Only your Windows account can read it.")?,
                Ok(false) => writeln!(
                    out,
                    "Other accounts on this PC may be able to read it: run `prestissimo setup` to save it again so only you can."
                )?,
                Err(_) => {}
            }
            text
        }
    };
    // prestissimo uses the token trimmed and nothing else, so that is what is checked.
    let t = token.as_str().trim();
    match clean_token(t) {
        Err(why) => bail!("The token does not look like a media-user-token. {why} Run `prestissimo setup`."),
        Ok(clean) if clean != t => {
            bail!("The token has extra text around it (the cookie's name, quotes or a semicolon). Run `prestissimo setup` to save it cleanly.")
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
            bail!("Apple Music refused the token (HTTP {status}): it is wrong or has expired. Run `prestissimo setup` to save a new one.")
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
    open_url(APPLE_MUSIC_URL)
}

/// Opens `url` in the default browser through Windows itself (`ShellExecuteW`): no shell sits in
/// between, so a link full of `%` and `&` arrives as it is.
pub(crate) fn open_url(url: &str) -> Result<()> {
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
        let url: Vec<u16> = format!("{url}\0").encode_utf16().collect();
        // SAFETY: NUL-terminated strings that outlive the call; 1 is SW_SHOWNORMAL.
        let r = unsafe { ShellExecuteW(std::ptr::null_mut(), operation.as_ptr(), url.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
        if (r as isize) <= 32 {
            bail!("Windows answered {}", r as isize);
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open").arg(url).spawn().context("starting xdg-open")?;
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

    /// The access list of prestissimo's token file: the current user, full control, and nobody else;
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
    path.with_file_name(format!(".{name}.{}-{}.prestissimo-tmp", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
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

/// Writes `bytes` (the file's current content) to `<name>.prestissimo-backup-<UTC time>` next to
/// `path`, never over an existing backup.
pub(crate) fn backup(path: &Path, bytes: &[u8], now: SystemTime) -> Result<PathBuf> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stamp = utc_stamp(now);
    for n in 0..1000 {
        let suffix = if n == 0 { String::new() } else { format!("-{n}") };
        let candidate = path.with_file_name(format!("{name}.prestissimo-backup-{stamp}{suffix}"));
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
// prestissimo connect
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

/// prestissimo-mcp.exe next to the running prestissimo.exe.
fn mcp_exe_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("finding prestissimo.exe")?;
    let dir = exe.parent().ok_or_else(|| anyhow!("prestissimo.exe has no folder"))?;
    let mcp = dir.join(format!("prestissimo-mcp{}", std::env::consts::EXE_SUFFIX));
    if !mcp.is_file() {
        bail!(
            "prestissimo-mcp.exe is not next to prestissimo.exe in {}. Build it with `.\\build.ps1 build --release`, or install \
             prestissimo with install.ps1, which puts them together.",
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
            let mcp = mcp_exe_path();
            if let Err(e) = &mcp {
                writeln!(out, "{e:#}\n")?;
            }
            list_clients(&mut out, &Places::from_system(), mcp.ok().as_deref(), &SystemRunner)?;
            let web = match WebPlaces::from_system() {
                Ok(places) => web_status_line(&places, &SystemPrograms, &SystemRunKey),
                Err(e) => format!("{e:#}"),
            };
            writeln!(out, "claude.ai       {web}")?;
            Ok(())
        }
        [web, rest @ ..] if is_claude_web(web) => web_command(rest, &mut out),
        [name] => {
            let client = AiClient::parse(name).ok_or_else(|| anyhow!("unknown AI client `{name}`\n\n{CONNECT_USAGE}"))?;
            let mcp = mcp_exe_path()?;
            connect(client, &mcp, &Places::from_system(), &SystemRunner, SystemTime::now(), &mut out)
        }
        _ => bail!("`prestissimo connect` takes one AI client\n\n{CONNECT_USAGE}"),
    }
}

/// Registers `mcp` (prestissimo-mcp.exe) with one AI client.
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
            writeln!(out, "Restart Claude Desktop (quit it from the tray icon, then open it again) to load prestissimo.")?;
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

/// What Claude Code knows about a server named prestissimo.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClaudeCodeState {
    Missing,
    Registered { command: Option<String>, user_scope: bool },
}

/// Asks `claude mcp get prestissimo`.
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

/// `prestissimo connect claude-code`: `claude mcp add --scope user prestissimo -- <prestissimo-mcp.exe>` unless it is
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
            writeln!(out, "Claude Code: prestissimo is already registered for every project with this prestissimo-mcp.exe. Nothing to do.")?;
            return Ok(());
        }
        ClaudeCodeState::Registered { command: Some(c), user_scope: false } if same_path(&c, &exe) => {
            writeln!(
                out,
                "Claude Code: prestissimo runs this prestissimo-mcp.exe in this folder only (local or project scope); adding it for every project."
            )?;
            folder_only = true;
        }
        ClaudeCodeState::Registered { user_scope: true, command } => {
            writeln!(out, "Claude Code: prestissimo runs {} now; pointing it at this prestissimo-mcp.exe.", command.as_deref().unwrap_or("another program"))?;
            let (ok, text) = runner.run(claude, &["mcp", "remove", "--scope", "user", SERVER_NAME])?;
            if !ok {
                bail!("`claude mcp remove --scope user {SERVER_NAME}` failed: {}", clip(&strip_ansi(&text), 400));
            }
        }
        ClaudeCodeState::Registered { user_scope: false, command } => bail!(
            "Claude Code has a prestissimo server for this folder (local or project scope) that runs {}. Remove it \
             with `claude mcp remove {SERVER_NAME}` here, then run `prestissimo connect claude-code` again.",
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
                "Claude Code: prestissimo is registered for every project too (user scope), behind this folder's own entry. \
                 To see or update which prestissimo-mcp.exe that one runs, run `prestissimo connect claude-code` from another folder."
            )?;
            return Ok(());
        }
        bail!("`claude mcp add` failed: {}\nRun it yourself:\n  {add_line}", clip(&text, 400));
    }
    writeln!(out, "Claude Code: prestissimo is registered for every project. Start a new Claude Code session to use it.")?;
    Ok(())
}

/// `prestissimo connect codex`: adds or updates `[mcp_servers.prestissimo]` in `config` (created if missing).
pub(crate) fn connect_codex(config: &Path, mcp: &Path, now: SystemTime, out: &mut dyn Write) -> Result<()> {
    let exe = path_text(mcp)?;
    let file = real_file(config)?;
    let (original, existed) = read_config(&file)?;
    let edited = codex_with_prestissimo(&original, &exe).map_err(|why| {
        anyhow!("{} was left as it is: {why}. Add this to it yourself:\n\n{}", file.display(), codex_snippet(&exe))
    })?;
    let Some(new) = edited else {
        writeln!(out, "Codex: prestissimo is already in {} with this prestissimo-mcp.exe. Nothing to do.", config.display())?;
        return Ok(());
    };
    save_config("Codex", config, &file, &original, existed, &new, now, out)?;
    writeln!(out, "Codex: prestissimo is registered in {}. Start a new Codex session to use it.", config.display())?;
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

/// `prestissimo connect claude-desktop` for one config file (created if missing).
pub(crate) fn connect_desktop(config: &Path, mcp: &Path, now: SystemTime, out: &mut dyn Write) -> Result<()> {
    let exe = path_text(mcp)?;
    let file = real_file(config)?;
    let (original, existed) = read_config(&file)?;
    let edited = desktop_with_prestissimo(&original, &exe).map_err(|why| {
        anyhow!(
            "{} was left as it is: {why}. Fix it, or add prestissimo under \"mcpServers\" yourself:\n\n  \"{SERVER_NAME}\": {{ \"command\": {} }}",
            file.display(),
            Value::String(exe.clone())
        )
    })?;
    let Some(new) = edited else {
        writeln!(out, "Claude Desktop: prestissimo is already in {} with this prestissimo-mcp.exe. Nothing to do.", config.display())?;
        return Ok(());
    };
    save_config("Claude Desktop", config, &file, &original, existed, &new, now, out)?;
    writeln!(out, "Claude Desktop: prestissimo is registered in {}.", config.display())?;
    Ok(())
}

/// One line of `prestissimo connect --list` for a client whose prestissimo entry runs `registered` (None: no
/// entry).
fn describe(registered: Option<&str>, mcp: Option<&Path>, command: &str) -> String {
    match registered {
        None => format!("found; not connected: run `{command}`"),
        Some(c) if mcp.and_then(Path::to_str).is_some_and(|m| same_path(c, m)) => "connected".to_string(),
        Some(c) => format!("found; prestissimo runs {c}: run `{command}` to use this prestissimo-mcp.exe"),
    }
}

/// `prestissimo connect --list`.
pub(crate) fn list_clients(out: &mut dyn Write, places: &Places, mcp: Option<&Path>, runner: &dyn Runner) -> Result<()> {
    if let Some(m) = mcp {
        writeln!(out, "prestissimo's MCP server: {}\n", m.display())?;
    }
    let claude = match &places.claude {
        None => "not found (`claude` is not on PATH)".to_string(),
        Some(claude) => match claude_code_state(runner, claude) {
            Ok(ClaudeCodeState::Missing) => describe(None, mcp, "prestissimo connect claude-code"),
            Ok(ClaudeCodeState::Registered { command, user_scope }) => {
                let line = describe(Some(command.as_deref().unwrap_or("(no command)")), mcp, "prestissimo connect claude-code");
                match (user_scope, line.as_str()) {
                    (true, _) => line,
                    (false, "connected") => {
                        "connected in this folder only (local or project scope): run `prestissimo connect claude-code` for every project"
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
                Ok(r) => describe(r.as_deref(), mcp, "prestissimo connect codex"),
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
                Ok(r) => describe(r.as_deref(), mcp, "prestissimo connect claude-desktop"),
                Err(why) => format!("found; {} cannot be read: {why}", config.display()),
            },
        };
        let which = if desktop_configs.len() > 1 { format!(" ({})", config.display()) } else { String::new() };
        writeln!(out, "Claude Desktop  {line}{which}")?;
    }
    out.flush()?;
    Ok(())
}

/// Settings' AI assistants (SETTINGS track): each client's status, and connecting or disconnecting
/// it from inside the player with the functions above. A child module, so it edits configs with
/// this module's editors.
#[path = "ai_clients.rs"]
pub mod ai_clients;

// ---------------------------------------------------------------------------------------------
// prestissimo connect claude-web: claude.ai through the user's own relay Worker (docs/remote-mcp.md)
// ---------------------------------------------------------------------------------------------
//
// claude.ai reaches MCP servers from Anthropic's side, so prestissimo needs a public HTTPS address. Each
// user deploys the relay Worker (`relay/`) to their own Cloudflare account with Wrangler, and
// prestissimo-relay.exe on the PC keeps an outbound WebSocket to it. Shared with prestissimo-relay (crates/mcp):
// relay.json's place and fields, the Run value's name, prestissimo-relay's single-instance mutex
// (`Local\prestissimo-relay-<SID>`, owned by prestissimo-relay's main thread) and its `status` / `revoke-all`
// commands (one line of JSON on standard output).
//
// The secrets never appear on a command line or in any output: they reach Wrangler on its
// standard input, and relay.json is readable only by the user from the moment it exists.

/// The `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value that starts prestissimo-relay at sign-in.
pub(crate) const RUN_VALUE: &str = "prestissimo-relay";
const RELAY_JSON: &str = "relay.json";
/// Next to relay.json: the Worker name and secrets of a first setup that has not finished, saved
/// before Cloudflare first hears of that Worker, so a retry finishes the same Worker instead of
/// leaving one nobody recorded. prestissimo-relay never reads it.
const RELAY_SETUP_JSON: &str = "relay-setup.json";
const WORKER_PREFIX: &str = "prestissimo-relay-";
/// Crockford's base32 alphabet: no I, L, O or U, so a code read or typed is not misread.
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// How long `--remove` waits for prestissimo-relay to stop.
const RELAY_STOP_WAIT: Duration = Duration::from_secs(5);
/// How many times setup asks whether the new link is up, a second apart.
const LINK_CHECKS: usize = 10;

const NODE_NEEDED: &str = "Node.js is needed to deploy the relay (its `npx` and `npm` run Cloudflare's Wrangler). \
     Install the LTS version from https://nodejs.org, open a new terminal, and run `prestissimo connect claude-web` again.";

pub(crate) fn is_claude_web(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "claude-web" | "claude.ai" | "claude-ai" | "claudeai" | "web")
}

/// Where `prestissimo connect claude-web` finds what it needs.
#[derive(Clone, Debug, Default)]
pub(crate) struct WebPlaces {
    /// `%APPDATA%\prestissimo\relay.json`.
    pub relay_json: PathBuf,
    /// prestissimo-relay.exe next to prestissimo.exe.
    pub relay_exe: PathBuf,
    /// The Worker's source: `relay` next to prestissimo.exe (installed), or the checkout's `relay`.
    pub worker_dir: Option<PathBuf>,
    pub npx: Option<PathBuf>,
    pub npm: Option<PathBuf>,
}

impl WebPlaces {
    fn from_system() -> Result<WebPlaces> {
        let exe = std::env::current_exe().context("finding prestissimo.exe")?;
        let dir = exe.parent().ok_or_else(|| anyhow!("prestissimo.exe has no folder"))?;
        let appdata = std::env::var_os("APPDATA").filter(|v| !v.is_empty()).ok_or_else(|| anyhow!("APPDATA is not set"))?;
        let path = std::env::var_os("PATH").unwrap_or_default();
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        Ok(WebPlaces {
            relay_json: PathBuf::from(appdata).join("prestissimo").join(RELAY_JSON),
            relay_exe: dir.join(format!("prestissimo-relay{}", std::env::consts::EXE_SUFFIX)),
            worker_dir: worker_dir_near(dir),
            npx: find_program("npx", &path, &pathext),
            npm: find_program("npm", &path, &pathext),
        })
    }

    /// `relay-setup.json` next to relay.json ([`RELAY_SETUP_JSON`]).
    fn unfinished(&self) -> PathBuf {
        self.relay_json.with_file_name(RELAY_SETUP_JSON)
    }
}

/// The relay Worker's folder for prestissimo.exe in `exe_dir`: `relay` next to it (install.ps1 copies it
/// there), else `relay` at the root of the source checkout prestissimo.exe was built in (target\release).
pub(crate) fn worker_dir_near(exe_dir: &Path) -> Option<PathBuf> {
    let installed = exe_dir.join("relay");
    let checkout = exe_dir.parent().and_then(Path::parent).map(|root| root.join("relay"));
    std::iter::once(installed).chain(checkout).find(|d| is_worker_dir(d))
}

fn is_worker_dir(dir: &Path) -> bool {
    dir.join("package.json").is_file() && ["wrangler.jsonc", "wrangler.json", "wrangler.toml"].iter().any(|c| dir.join(c).is_file())
}

/// Whether the Worker's packages (Wrangler among them) must be installed first: none yet, or a
/// lock file newer than the installed packages (a prestissimo update).
pub(crate) fn packages_needed(dir: &Path) -> bool {
    let modified = |p: PathBuf| fs::metadata(p).and_then(|m| m.modified()).ok();
    if !dir.join("node_modules").join("wrangler").join("package.json").is_file() {
        return true;
    }
    match (modified(dir.join("node_modules").join(".package-lock.json")), modified(dir.join("package-lock.json"))) {
        (None, _) => true,
        (Some(installed), Some(lock)) => lock > installed,
        (Some(_), None) => false,
    }
}

/// How a program's standard streams are wired.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Io<'a> {
    /// Output captured and returned; no input.
    Capture,
    /// The program talks to the user's terminal (a sign-in, an install); nothing is captured.
    Terminal,
    /// `input` is written to its standard input, which is then closed; output captured. How the
    /// secrets reach Wrangler.
    Input(&'a str),
    /// Wrangler's sign-in, run with `--browser=false`: its output goes on to the terminal line by
    /// line, and the sign-in link it prints is opened here with [`open_url`]. Wrangler's own
    /// opener hands the link to Windows through a shell, which can mangle it: the browser then
    /// says access was granted while Wrangler never hears back.
    Login,
}

/// The Cloudflare sign-in link in a line of Wrangler's output, if there is one.
pub(crate) fn login_link(line: &str) -> Option<&str> {
    let at = line.find("https://dash.cloudflare.com/oauth2/")?;
    let rest = &line[at..];
    let end = rest.find(|c: char| c.is_whitespace() || c == '\u{1b}' || c == '"' || c == '\'').unwrap_or(rest.len());
    Some(&rest[..end])
}

/// The programs `prestissimo connect claude-web` runs (fakes in tests: no real Wrangler, npm or prestissimo-relay
/// is ever run by them).
pub(crate) trait Programs {
    /// Runs `program` to its end, in `dir`: whether it succeeded, and its output (standard
    /// output, then standard error; nothing for [`Io::Terminal`]).
    fn run(&self, program: &Path, args: &[&str], dir: Option<&Path>, io: Io<'_>) -> Result<(bool, String)>;
    /// Starts `program` detached (no window, none of our handles) and returns at once.
    fn start(&self, program: &Path) -> Result<()>;
    /// Whether a prestissimo-relay runs for this user.
    fn relay_running(&self) -> bool;
    /// Waits up to `limit` for prestissimo-relay to stop; whether it did.
    fn wait_relay_stopped(&self, limit: Duration) -> bool;
    /// Waits a moment between two checks of the new link.
    fn pause(&self, d: Duration);
}

/// The user's Run key (a fake in tests: the real registry is never touched by them).
pub(crate) trait RunKey {
    fn get(&self, name: &str) -> Result<Option<String>>;
    fn set(&self, name: &str, value: &str) -> Result<()>;
    /// Whether there was a value to remove.
    fn remove(&self, name: &str) -> Result<bool>;
}

/// relay.json as `prestissimo connect` writes it and prestissimo-relay reads it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RelayFile {
    /// The Worker's origin, `https://prestissimo-relay-abcdef.you.workers.dev`.
    pub url: String,
    /// RELAY_SECRET.
    pub relay_secret: String,
    /// APPROVAL_CODE, 16 characters without dashes.
    pub approval_code: String,
    /// The Worker's name, reused by every later deploy.
    pub worker: String,
}

impl std::fmt::Debug for RelayFile {
    // Neither secret ever shows in a debug print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayFile").field("url", &self.url).field("worker", &self.worker).finish_non_exhaustive()
    }
}

impl RelayFile {
    /// The file's text, its fields always in this order.
    pub(crate) fn to_json(&self) -> String {
        let s = |v: &str| Value::from(v).to_string();
        format!(
            "{{\n  \"url\": {},\n  \"relay_secret\": {},\n  \"approval_code\": {},\n  \"worker\": {}\n}}\n",
            s(&self.url),
            s(&self.relay_secret),
            s(&self.approval_code),
            s(&self.worker)
        )
    }

    /// A relay.json's fields; None when one is missing.
    pub(crate) fn parse(text: &str) -> Option<RelayFile> {
        let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        let field = |name: &str| v.get(name).and_then(Value::as_str).map(str::to_string);
        Some(RelayFile { url: field("url")?, relay_secret: field("relay_secret")?, approval_code: field("approval_code")?, worker: field("worker")? })
    }

    pub(crate) fn mcp_url(&self) -> String {
        format!("{}/mcp", self.url.trim_end_matches('/'))
    }
}

/// relay.json, if there is one, and whether only the user can read it.
pub(crate) fn read_relay_file(path: &Path) -> Result<Option<(RelayFile, bool)>> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!(e).context(format!("reading {}", path.display()))),
    };
    let file = RelayFile::parse(&text).ok_or_else(|| anyhow!("{} is not a relay config", path.display()))?;
    Ok(Some((file, private::is_owner_only(path).unwrap_or(false))))
}

/// Writes a file only the current user can open (from its creation on), flushed, then renamed
/// over the old one.
pub(crate) fn save_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).ok_or_else(|| anyhow!("{} has no folder", path.display()))?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = temp_sibling(path);
    let written = (|| -> io::Result<()> {
        let mut f = private::create_new(&tmp)?;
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

// ---- secrets ----

/// Bytes from the operating system's cryptographic generator.
pub(crate) fn random_bytes(buf: &mut [u8]) -> Result<()> {
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptGenRandom(algorithm: *mut std::ffi::c_void, buffer: *mut u8, length: u32, flags: u32) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;
        for chunk in buf.chunks_mut(1 << 20) {
            // SAFETY: a writable buffer of the length given; no algorithm handle with this flag.
            let status = unsafe { BCryptGenRandom(std::ptr::null_mut(), chunk.as_mut_ptr(), chunk.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
            if status != 0 {
                bail!("Windows could not make random numbers (NTSTATUS {status:#x})");
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).context("reading /dev/urandom")
    }
}

/// Base64url without padding.
pub(crate) fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// RELAY_SECRET: 32 random bytes, base64url without padding (43 characters).
pub(crate) fn new_relay_secret() -> Result<String> {
    let mut b = [0u8; 32];
    random_bytes(&mut b)?;
    Ok(base64url(&b))
}

/// APPROVAL_CODE: 16 random Crockford base32 characters (80 bits).
pub(crate) fn new_approval_code() -> Result<String> {
    let mut b = [0u8; 16];
    random_bytes(&mut b)?;
    // 256 is a multiple of 32, so every character is equally likely.
    Ok(b.iter().map(|x| CROCKFORD[(x & 31) as usize] as char).collect())
}

/// `prestissimo-relay-` and six random lowercase letters.
pub(crate) fn new_worker_name() -> Result<String> {
    let mut name = String::from(WORKER_PREFIX);
    let want = WORKER_PREFIX.len() + 6;
    while name.len() < want {
        let mut b = [0u8; 16];
        random_bytes(&mut b)?;
        // 234 is the largest multiple of 26 under 256: bytes above it would favour a to v.
        for x in b.iter().filter(|x| **x < 234).take(want - name.len()) {
            name.push((b'a' + x % 26) as char);
        }
    }
    Ok(name)
}

pub(crate) fn is_worker_name(s: &str) -> bool {
    s.strip_prefix(WORKER_PREFIX).is_some_and(|rest| rest.len() == 6 && rest.bytes().all(|b| b.is_ascii_lowercase()))
}

pub(crate) fn is_relay_secret(s: &str) -> bool {
    s.len() == 43 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn is_approval_code(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| CROCKFORD.contains(&b))
}

/// `ABCD-EFGH-JKMN-PQRS`, as people read and type it.
pub(crate) fn grouped_code(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    chars.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("-")
}

// ---- Wrangler's answers ----

/// Whether `wrangler whoami` says someone is signed in.
pub(crate) fn signed_in(ok: bool, output: &str) -> bool {
    let text = strip_ansi(output).to_lowercase();
    ok && text.contains("logged in") && !text.contains("not logged in") && !text.contains("not authenticated")
}

/// The Worker's origin in `wrangler deploy`'s output: `https://<worker>.<subdomain>.workers.dev`.
pub(crate) fn worker_url(output: &str, worker: &str) -> Option<String> {
    let text = strip_ansi(output);
    let prefix = format!("{worker}.");
    text.match_indices("https://").find_map(|(i, _)| {
        let rest = &text[i + "https://".len()..];
        let host: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-').collect();
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        (host.ends_with(".workers.dev") && host.starts_with(&prefix)).then(|| format!("https://{host}"))
    })
}

/// Why a Wrangler step (`what`, such as "Deploying the relay Worker prestissimo-relay-abcdef") failed,
/// with what to do for the failures people meet. Whichever Wrangler command first needs an
/// account meets them: on a first setup that is `wrangler secret put`, not the deploy. `output`
/// must hold no secret (see [`scrub`]).
fn wrangler_failure(what: &str, output: &str) -> String {
    let text = strip_ansi(output);
    let lower = text.to_lowercase();
    let hint = if lower.contains("more than one account") {
        "\nYour Cloudflare login can use several accounts: set CLOUDFLARE_ACCOUNT_ID to the one to use \
         (`$env:CLOUDFLARE_ACCOUNT_ID = '<account id>'`; `npx wrangler whoami` lists them), then run it again."
    } else if lower.contains("workers.dev subdomain") {
        "\nYour Cloudflare account has no workers.dev subdomain yet: open Workers & Pages in the Cloudflare \
         dashboard once to choose one, then run it again."
    } else {
        ""
    };
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(15)..].join("\n");
    format!("{what} failed. Wrangler said:\n{}{hint}", clip(&tail, 2000))
}

/// Wrangler's output with neither secret in it, for an error message.
fn scrubbed(output: &str, secrets: &[&str]) -> String {
    secrets.iter().fold(strip_ansi(output), |text, secret| scrub(&text, secret))
}

/// Said after a first setup failed once Cloudflare may have heard of its Worker.
fn unfinished_note(worker: &str, dir: &Path) -> String {
    format!(
        "Cloudflare may now have a Worker named {worker}. Running `prestissimo connect claude-web` again finishes that \
         same Worker. To delete it instead, run\n  npx wrangler delete --name {worker}\nin {}.",
        dir.display()
    )
}

// ---- the commands ----

fn web_command(args: &[&str], out: &mut dyn Write) -> Result<()> {
    let places = WebPlaces::from_system()?;
    match args {
        [] => connect_claude_web(&places, &SystemPrograms, &SystemRunKey, out),
        ["--code"] => show_code(&places, out),
        ["--revoke"] => revoke_web(&places, &SystemPrograms, out),
        ["--new-code"] => new_code_web(&places, &SystemPrograms, out),
        ["--remove"] => remove_web(&places, &SystemPrograms, &SystemRunKey, out),
        _ => bail!("`prestissimo connect claude-web` takes one of --code, --revoke, --new-code or --remove\n\n{CONNECT_USAGE}"),
    }
}

/// The Worker's folder, npx and npm, or what is missing (before anything runs).
fn wrangler_places(places: &WebPlaces) -> Result<(&Path, &Path, &Path)> {
    let dir = places.worker_dir.as_deref().ok_or_else(|| {
        anyhow!("The relay Worker's files are missing (a `relay` folder next to prestissimo.exe). Reinstall prestissimo with install.ps1.")
    })?;
    let (Some(npx), Some(npm)) = (places.npx.as_deref(), places.npm.as_deref()) else { bail!("{NODE_NEEDED}") };
    Ok((dir, npx, npm))
}

/// Installs the Worker's packages (Wrangler among them) when they are missing or stale, and signs
/// in to Cloudflare when Wrangler is not signed in.
fn wrangler_ready(dir: &Path, npx: &Path, npm: &Path, programs: &dyn Programs, out: &mut dyn Write) -> Result<()> {
    if packages_needed(dir) {
        writeln!(out, "Installing the relay's packages (npm)...")?;
        out.flush()?;
        let install: &[&str] =
            if dir.join("package-lock.json").is_file() { &["ci", "--no-audit", "--no-fund"] } else { &["install", "--no-audit", "--no-fund"] };
        let (ok, _) = programs.run(npm, install, Some(dir), Io::Terminal)?;
        if !ok {
            bail!("npm could not install the relay's packages (see above). Check your internet connection and run `prestissimo connect claude-web` again.");
        }
    }

    let (ok, text) = programs.run(npx, &["wrangler", "whoami"], Some(dir), Io::Capture)?;
    if !signed_in(ok, &text) {
        writeln!(out, "Sign in to Cloudflare in the browser window that opens (you can create a free account there).")?;
        writeln!(out, "If no window opens, or nothing happens here after you allow access, copy the link below into your browser.")?;
        out.flush()?;
        let (ok, _) = programs.run(npx, &["wrangler", "login", "--browser=false"], Some(dir), Io::Login)?;
        let (still, text) = programs.run(npx, &["wrangler", "whoami"], Some(dir), Io::Capture)?;
        if !ok || !signed_in(still, &text) {
            bail!("The Cloudflare sign-in did not finish. Run `prestissimo connect claude-web` again to retry.");
        }
    }
    Ok(())
}

/// relay.json's (or relay-setup.json's) fields when its Worker name is one setup made, and
/// whether only the user can read the file. A file that cannot be read is reported and skipped.
fn usable_relay_file(path: &Path, out: &mut dyn Write) -> Result<Option<(RelayFile, bool)>> {
    Ok(match read_relay_file(path) {
        Ok(Some((file, private))) if is_worker_name(&file.worker) => Some((file, private)),
        Ok(_) => None,
        Err(e) => {
            writeln!(out, "{e:#}: starting afresh.")?;
            None
        }
    })
}

/// `prestissimo connect claude-web`: deploys (or updates) the relay Worker in the user's Cloudflare
/// account and links this PC to it. Run again, it updates the Worker and keeps its name, secret
/// and approval code, so AI clients already connected keep working. A first setup that stopped
/// part way is finished on the same Worker.
pub(crate) fn connect_claude_web(places: &WebPlaces, programs: &dyn Programs, run_key: &dyn RunKey, out: &mut dyn Write) -> Result<()> {
    if !places.relay_exe.is_file() {
        bail!(
            "prestissimo-relay.exe is not next to prestissimo.exe ({}). Reinstall prestissimo with install.ps1 (or build it with \
             `.\\build.ps1 build --release`).",
            places.relay_exe.display()
        );
    }
    let (dir, npx, npm) = wrangler_places(places)?;
    writeln!(out, "claude.ai: setting up your own prestissimo relay on Cloudflare (the free plan is enough).")?;
    wrangler_ready(dir, npx, npm, programs, out)?;

    // The same Worker, secret and code as before, when there is a before: nothing connected
    // breaks. Without one, the Worker of a first setup that stopped part way, if any.
    let before = usable_relay_file(&places.relay_json, out)?;
    let unfinished = match before {
        Some(_) => None,
        None => usable_relay_file(&places.unfinished(), out)?,
    };
    let earlier = before.as_ref().or(unfinished.as_ref());
    let worker = match earlier {
        Some((file, _)) => file.worker.clone(),
        None => new_worker_name()?,
    };
    // Secrets another account could have read are replaced.
    let kept = earlier.filter(|(_, private)| *private).map(|(file, _)| file);
    let relay_secret = match kept {
        Some(f) if is_relay_secret(&f.relay_secret) => f.relay_secret.clone(),
        _ => new_relay_secret()?,
    };
    let approval_code = match kept {
        Some(f) if is_approval_code(&f.approval_code) => f.approval_code.clone(),
        _ => new_approval_code()?,
    };

    // The Worker's address stays relay.json's until the deploy says it.
    let draft = RelayFile { url: before.as_ref().map(|(file, _)| file.url.clone()).unwrap_or_default(), relay_secret, approval_code, worker };
    // A first setup writes down its Worker (and the secrets it gets) before Cloudflare hears of
    // it: `wrangler secret put` already creates the Worker, so a setup that fails after that
    // leaves no Worker whose name nobody knows, and a retry finishes the same one.
    if before.is_none() {
        save_private(&places.unfinished(), draft.to_json().as_bytes())?;
    }
    let url = match deploy_worker(dir, npx, &draft, programs, out) {
        Ok(url) => url,
        Err(e) if before.is_none() => bail!("{e:#}\n\n{}", unfinished_note(&draft.worker, dir)),
        Err(e) => return Err(e),
    };

    let file = RelayFile { url, ..draft };
    save_private(&places.relay_json, file.to_json().as_bytes())?;
    // relay.json remembers the Worker from now on.
    let _ = fs::remove_file(places.unfinished());
    run_key.set(RUN_VALUE, &format!("\"{}\"", path_text(&places.relay_exe)?))?;
    // A running prestissimo-relay sees the new relay.json by itself and links again.
    if !programs.relay_running() {
        programs.start(&places.relay_exe)?;
    }

    let mut linked = false;
    for n in 0..LINK_CHECKS {
        if n > 0 {
            programs.pause(Duration::from_secs(1));
        }
        if let Ok((true, _)) = relay_status(places, programs) {
            linked = true;
            break;
        }
    }
    writeln!(out)?;
    if linked {
        writeln!(out, "claude.ai: your relay is ready and this PC is linked to it.")?;
    } else {
        writeln!(
            out,
            "claude.ai: your relay is ready, but this PC is not linked to it yet. Check again in a minute with \
             `prestissimo connect --list` (prestissimo-relay's log: %LOCALAPPDATA%\\prestissimo\\relay.log)."
        )?;
    }
    writeln!(out)?;
    writeln!(out, "  Connector URL:  {}", file.mcp_url())?;
    writeln!(out, "  Approval code:  {}", grouped_code(&file.approval_code))?;
    writeln!(out)?;
    writeln!(
        out,
        "In claude.ai open Settings, then Connectors, and choose Add custom connector. Name it prestissimo and paste\n\
         the connector URL. When the relay's sign-in page asks for it, enter the approval code. Treat the\n\
         code like a password; `prestissimo connect claude-web --code` shows it again. prestissimo-relay keeps the link up in\n\
         the background and starts when you sign in to Windows, so claude.ai can play music while this PC is on."
    )?;
    Ok(())
}

/// Sets the two secrets of `draft` on its Worker, then deploys the Worker: its workers.dev
/// origin (`draft.url`, relay.json's, when Wrangler does not say it).
fn deploy_worker(dir: &Path, npx: &Path, draft: &RelayFile, programs: &dyn Programs, out: &mut dyn Write) -> Result<String> {
    let worker = draft.worker.as_str();
    let secrets = [draft.relay_secret.as_str(), draft.approval_code.as_str()];
    // The secrets first: `wrangler secret put` creates the Worker when it does not exist yet, a
    // Worker that declares them required cannot be deployed without them, and the new code
    // never runs without them.
    writeln!(out, "Setting the relay's secrets on the Worker {worker}...")?;
    out.flush()?;
    for (name, value) in [("APPROVAL_CODE", draft.approval_code.as_str()), ("RELAY_SECRET", draft.relay_secret.as_str())] {
        let (ok, text) = programs.run(npx, &["wrangler", "secret", "put", name, "--name", worker], Some(dir), Io::Input(value))?;
        if !ok {
            bail!("{}", wrangler_failure(&format!("Setting {name} on the Worker {worker}"), &scrubbed(&text, &secrets)));
        }
    }

    writeln!(out, "Deploying the relay Worker {worker}...")?;
    out.flush()?;
    let (ok, text) = programs.run(npx, &["wrangler", "deploy", "--name", worker], Some(dir), Io::Capture)?;
    if !ok {
        bail!("{}", wrangler_failure(&format!("Deploying the relay Worker {worker}"), &scrubbed(&text, &secrets)));
    }
    match worker_url(&text, worker) {
        Some(url) => Ok(url),
        None if draft.url.starts_with("https://") => Ok(draft.url.clone()),
        None => bail!(
            "The relay was deployed, but Wrangler did not say its workers.dev address. Make sure workers.dev is on \
             for {worker} (Cloudflare dashboard: Workers & Pages, {worker}, Settings, Domains & Routes), then run \
             `prestissimo connect claude-web` again."
        ),
    }
}

/// Asks the Worker, through prestissimo-relay, whether this PC is linked: (linked, grants).
fn relay_status(places: &WebPlaces, programs: &dyn Programs) -> Result<(bool, u64)> {
    let (ok, text) = programs.run(&places.relay_exe, &["status"], None, Io::Capture)?;
    let answer = text.lines().find_map(|l| serde_json::from_str::<Value>(l.trim()).ok().filter(Value::is_object));
    match answer {
        Some(v) if ok => match (v["linked"].as_bool(), v["grants"].as_u64()) {
            (Some(linked), Some(grants)) => Ok((linked, grants)),
            _ => bail!("prestissimo-relay gave an unexpected answer"),
        },
        _ => bail!("{}", clip(text.trim(), 400)),
    }
}

/// `prestissimo connect claude-web --code`.
pub(crate) fn show_code(places: &WebPlaces, out: &mut dyn Write) -> Result<()> {
    let Some((file, private)) = read_relay_file(&places.relay_json)? else {
        bail!("claude.ai is not set up on this PC yet: run `prestissimo connect claude-web`.");
    };
    writeln!(out, "Connector URL:  {}", file.mcp_url())?;
    writeln!(out, "Approval code:  {}", grouped_code(&file.approval_code))?;
    if !private {
        writeln!(
            out,
            "Other accounts on this PC can read {}, so prestissimo-relay will not use it: run `prestissimo connect claude-web` to save it again.",
            places.relay_json.display()
        )?;
    }
    Ok(())
}

/// `prestissimo connect claude-web --revoke`: every OAuth grant of the relay is revoked, so AI clients
/// must sign in again with the approval code.
pub(crate) fn revoke_web(places: &WebPlaces, programs: &dyn Programs, out: &mut dyn Write) -> Result<()> {
    if read_relay_file(&places.relay_json)?.is_none() {
        bail!("claude.ai is not set up on this PC: there is nothing to revoke.");
    }
    let n = revoke_all(places, programs)?;
    writeln!(
        out,
        "claude.ai: signed out every AI client ({}). To connect again, add the connector in claude.ai and enter the approval code.\n\
         The approval code itself has not changed: if someone else may have seen it, run `prestissimo connect claude-web --new-code`.",
        grants_revoked(n)
    )?;
    Ok(())
}

/// `prestissimo connect claude-web --new-code`: a new approval code on the Worker (the old one stops
/// working at once) and in relay.json, then every AI client is signed out, so whoever saw the old
/// code can no longer sign in or stay signed in. The relay secret and the link stay as they are.
pub(crate) fn new_code_web(places: &WebPlaces, programs: &dyn Programs, out: &mut dyn Write) -> Result<()> {
    let Some((mut file, private)) = read_relay_file(&places.relay_json)? else {
        bail!("claude.ai is not set up on this PC yet: run `prestissimo connect claude-web`.");
    };
    if !private {
        bail!(
            "Other accounts on this PC can read {}: run `prestissimo connect claude-web`, which makes a new relay secret and approval code.",
            places.relay_json.display()
        );
    }
    if !is_worker_name(&file.worker) {
        bail!("{} does not name a relay Worker prestissimo set up: run `prestissimo connect claude-web`.", places.relay_json.display());
    }
    let (dir, npx, npm) = wrangler_places(places)?;
    wrangler_ready(dir, npx, npm, programs, out)?;

    let code = new_approval_code()?;
    writeln!(out, "Setting a new approval code on the Worker {}...", file.worker)?;
    out.flush()?;
    let (ok, text) = programs.run(npx, &["wrangler", "secret", "put", "APPROVAL_CODE", "--name", &file.worker], Some(dir), Io::Input(&code))?;
    if !ok {
        let said = scrubbed(&text, &[code.as_str(), file.approval_code.as_str(), file.relay_secret.as_str()]);
        bail!("{}\nThe approval code did not change.", wrangler_failure(&format!("Setting APPROVAL_CODE on the Worker {}", file.worker), &said));
    }
    file.approval_code = code;
    save_private(&places.relay_json, file.to_json().as_bytes())
        .context("The relay has a new approval code, but this PC could not save it: run `prestissimo connect claude-web --new-code` again")?;
    writeln!(out, "claude.ai: the relay has a new approval code; the old one no longer works.")?;

    let revoked = revoke_all(places, programs);
    if let Ok(n) = &revoked {
        writeln!(out, "claude.ai: signed out every AI client ({}).", grants_revoked(*n))?;
    }
    writeln!(out)?;
    writeln!(out, "  Connector URL:  {}", file.mcp_url())?;
    writeln!(out, "  Approval code:  {}", grouped_code(&file.approval_code))?;
    writeln!(out)?;
    writeln!(out, "To connect an AI client again, add the connector in claude.ai and enter the new code. Treat it like a password.")?;
    if let Err(e) = revoked {
        bail!("AI clients already signed in could not be signed out ({e:#}). Run `prestissimo connect claude-web --revoke`.");
    }
    Ok(())
}

fn revoke_all(places: &WebPlaces, programs: &dyn Programs) -> Result<u64> {
    let (ok, text) = programs.run(&places.relay_exe, &["revoke-all"], None, Io::Capture)?;
    let answer = text.lines().find_map(|l| serde_json::from_str::<Value>(l.trim()).ok().filter(Value::is_object));
    match answer.and_then(|v| v["revoked"].as_u64()) {
        Some(n) if ok => Ok(n),
        _ => bail!("revoking failed: {}", clip(text.trim(), 400)),
    }
}

fn grants_revoked(n: u64) -> String {
    if n == 1 {
        "1 grant revoked".into()
    } else {
        format!("{n} grants revoked")
    }
}

/// `prestissimo connect claude-web --remove`: signs everyone out, removes the Run value and relay.json
/// (prestissimo-relay ends by itself when relay.json goes) and waits for prestissimo-relay to stop. The Worker
/// stays in the user's Cloudflare account. What a first setup that did not finish wrote down
/// goes too, after naming its Worker.
pub(crate) fn remove_web(places: &WebPlaces, programs: &dyn Programs, run_key: &dyn RunKey, out: &mut dyn Write) -> Result<()> {
    let file = match read_relay_file(&places.relay_json) {
        Ok(f) => f.map(|(f, _)| f),
        Err(e) => {
            writeln!(out, "{e:#}")?;
            None
        }
    };
    let unfinished = match read_relay_file(&places.unfinished()) {
        Ok(Some((f, _))) if is_worker_name(&f.worker) => Some(f.worker),
        _ => None,
    };
    match fs::remove_file(places.unfinished()) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow!(e).context(format!("removing {}", places.unfinished().display()))),
    }
    if file.is_some() && places.relay_exe.is_file() {
        match revoke_all(places, programs) {
            Ok(n) => writeln!(out, "claude.ai: signed out every AI client ({}).", grants_revoked(n))?,
            Err(e) => writeln!(out, "claude.ai: AI clients could not be signed out ({e:#}). Remove the prestissimo connector in claude.ai yourself.")?,
        }
    }
    if run_key.remove(RUN_VALUE)? {
        writeln!(out, "prestissimo-relay no longer starts when you sign in to Windows.")?;
    }
    match fs::remove_file(&places.relay_json) {
        Ok(()) => writeln!(out, "Removed {}.", places.relay_json.display())?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow!(e).context(format!("removing {}", places.relay_json.display()))),
    }
    if programs.relay_running() {
        if programs.wait_relay_stopped(RELAY_STOP_WAIT) {
            writeln!(out, "prestissimo-relay stopped.")?;
        } else {
            writeln!(out, "prestissimo-relay is still running; it stops within a minute (or end it in Task Manager).")?;
        }
    }
    let folder = places.worker_dir.as_deref().map_or_else(|| "the relay folder".to_string(), |d| d.display().to_string());
    match (file, unfinished) {
        (Some(f), _) => writeln!(
            out,
            "The relay Worker {} stays in your Cloudflare account (it costs nothing). To delete it, run\n  npx wrangler delete --name {}\nin {folder}.",
            f.worker, f.worker,
        )?,
        (None, Some(worker)) => writeln!(
            out,
            "A setup that did not finish may have left the relay Worker {worker} in your Cloudflare account. To delete it, run\n  \
             npx wrangler delete --name {worker}\nin {folder}."
        )?,
        (None, None) => writeln!(out, "claude.ai was not set up on this PC.")?,
    }
    Ok(())
}

/// The `claude.ai` line of `prestissimo connect --list`.
pub(crate) fn web_status_line(places: &WebPlaces, programs: &dyn Programs, run_key: &dyn RunKey) -> String {
    let file = match read_relay_file(&places.relay_json) {
        Ok(Some((file, _))) => file,
        Ok(None) if places.unfinished().is_file() => return "setup did not finish: run `prestissimo connect claude-web` again".into(),
        Ok(None) => return "not set up: run `prestissimo connect claude-web`".into(),
        Err(e) => return format!("{e:#}: run `prestissimo connect claude-web`"),
    };
    let at_sign_in = match run_key.get(RUN_VALUE) {
        Ok(Some(v)) if path_text(&places.relay_exe).is_ok_and(|p| same_path(&v, &p)) => "",
        Ok(_) => " (prestissimo-relay does not start at sign-in: run `prestissimo connect claude-web`)",
        Err(_) => "",
    };
    match relay_status(places, programs) {
        Ok((true, grants)) => {
            let sign_ins = if grants == 1 { "1 sign-in".to_string() } else { format!("{grants} sign-ins") };
            format!("linked: {} ({sign_ins}){at_sign_in}", file.mcp_url())
        }
        Ok((false, _)) => format!("set up, but this PC is not linked: is prestissimo-relay running? (log: %LOCALAPPDATA%\\prestissimo\\relay.log){at_sign_in}"),
        Err(e) => format!("set up; the relay could not be asked: {e:#}{at_sign_in}"),
    }
}

// ---- the real programs and registry ----

struct SystemPrograms;

impl Programs for SystemPrograms {
    fn run(&self, program: &Path, args: &[&str], dir: Option<&Path>, io: Io<'_>) -> Result<(bool, String)> {
        use std::process::{Command, Stdio};
        let mut cmd = Command::new(program);
        cmd.args(args);
        // No usage metrics from Wrangler.
        cmd.env("WRANGLER_SEND_METRICS", "false");
        if let Some(dir) = dir {
            cmd.current_dir(dir);
        }
        let name = program.display();
        let captured = |out: std::process::Output| {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            (out.status.success(), text)
        };
        match io {
            Io::Terminal => {
                let status = cmd.status().with_context(|| format!("running {name}"))?;
                Ok((status.success(), String::new()))
            }
            Io::Capture => Ok(captured(cmd.stdin(Stdio::null()).output().with_context(|| format!("running {name}"))?)),
            Io::Login => {
                use std::io::BufRead;
                let mut child = cmd.stdout(Stdio::piped()).spawn().with_context(|| format!("running {name}"))?;
                let mut opened = false;
                if let Some(stdout) = child.stdout.take() {
                    let mut terminal = std::io::stdout();
                    for line in std::io::BufReader::new(stdout).lines() {
                        let Ok(line) = line else { break };
                        let _ = writeln!(terminal, "{line}");
                        let _ = terminal.flush();
                        if !opened {
                            if let Some(link) = login_link(&line) {
                                opened = true;
                                if let Err(e) = open_url(link) {
                                    let _ = writeln!(terminal, "Could not open the browser ({e:#}): copy the link above into it.");
                                }
                            }
                        }
                    }
                }
                let status = child.wait().with_context(|| format!("running {name}"))?;
                Ok((status.success(), String::new()))
            }
            Io::Input(input) => {
                let mut child =
                    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().with_context(|| format!("running {name}"))?;
                if let Some(mut stdin) = child.stdin.take() {
                    // Dropped (closed) right after, which ends the value.
                    stdin.write_all(input.as_bytes()).with_context(|| format!("writing to {name}"))?;
                }
                Ok(captured(child.wait_with_output().with_context(|| format!("running {name}"))?))
            }
        }
    }

    fn start(&self, program: &Path) -> Result<()> {
        web_sys::start_detached(program).with_context(|| format!("starting {}", program.display()))
    }

    fn relay_running(&self) -> bool {
        web_sys::relay_mutex_name().is_some_and(|name| web_sys::relay_running(&name))
    }

    fn wait_relay_stopped(&self, limit: Duration) -> bool {
        web_sys::relay_mutex_name().is_none_or(|name| web_sys::wait_relay_stopped(&name, limit))
    }

    fn pause(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

struct SystemRunKey;

impl RunKey for SystemRunKey {
    fn get(&self, name: &str) -> Result<Option<String>> {
        web_sys::run_get(name).context("reading the Run key")
    }
    fn set(&self, name: &str, value: &str) -> Result<()> {
        web_sys::run_set(name, value).context("writing the Run key")
    }
    fn remove(&self, name: &str) -> Result<bool> {
        web_sys::run_remove(name).context("changing the Run key")
    }
}

/// Starting prestissimo-relay, finding it running, and the Run key, through plain Win32 calls.
#[cfg(windows)]
mod web_sys {
    use std::ffi::{c_void, OsStr};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::time::Duration;

    type Handle = *mut c_void;

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        x_size: u32,
        y_size: u32,
        x_count_chars: u32,
        y_count_chars: u32,
        fill_attribute: u32,
        flags: u32,
        show_window: u16,
        reserved2_len: u16,
        reserved2: *mut u8,
        std_input: Handle,
        std_output: Handle,
        std_error: Handle,
    }

    #[repr(C)]
    struct ProcessInformation {
        process: Handle,
        thread: Handle,
        process_id: u32,
        thread_id: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateProcessW(
            application: *const u16,
            command_line: *mut u16,
            process_attributes: *const c_void,
            thread_attributes: *const c_void,
            inherit_handles: i32,
            creation_flags: u32,
            environment: *const c_void,
            current_directory: *const u16,
            startup_info: *const StartupInfoW,
            process_information: *mut ProcessInformation,
        ) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn OpenMutexW(access: u32, inherit: i32, name: *const u16) -> Handle;
        fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
        fn ReleaseMutex(handle: Handle) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            key: Handle,
            subkey: *const u16,
            reserved: u32,
            class: *const u16,
            options: u32,
            access: u32,
            security: *const c_void,
            result: *mut Handle,
            disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(key: Handle, subkey: *const u16, options: u32, access: u32, result: *mut Handle) -> i32;
        fn RegQueryValueExW(key: Handle, name: *const u16, reserved: *mut u32, kind: *mut u32, data: *mut u8, size: *mut u32) -> i32;
        fn RegSetValueExW(key: Handle, name: *const u16, reserved: u32, kind: u32, data: *const u8, size: u32) -> i32;
        fn RegDeleteValueW(key: Handle, name: *const u16) -> i32;
        fn RegCloseKey(key: Handle) -> i32;
    }

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_ABANDONED: u32 = 0x80;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    /// HKEY_CURRENT_USER, sign-extended as Windows defines it.
    fn hkcu() -> Handle {
        0x8000_0001u32 as i32 as isize as Handle
    }

    /// Starts `program` inheriting no handle of ours at all (it needs none: it has no console),
    /// in its own process group and, when the job we run in allows it, outside that job, so it
    /// outlives this command and never holds the pipes a script ran `prestissimo connect` with.
    pub fn start_detached(program: &Path) -> io::Result<()> {
        let application = wide(program.as_os_str());
        let mut line = std::ffi::OsString::from("\"");
        line.push(program.as_os_str());
        line.push("\"");
        let line = wide(&line);
        let dir = program.parent().map(|d| wide(d.as_os_str()));
        let spawn = |flags: u32| -> io::Result<()> {
            let mut command_line = line.clone();
            // SAFETY: all-zero is a valid STARTUPINFOW and PROCESS_INFORMATION to fill in.
            let mut info: StartupInfoW = unsafe { std::mem::zeroed() };
            info.cb = std::mem::size_of::<StartupInfoW>() as u32;
            let mut process: ProcessInformation = unsafe { std::mem::zeroed() };
            // SAFETY: valid NUL-terminated strings and a writable command line; nothing is
            // inherited.
            let created = unsafe {
                CreateProcessW(
                    application.as_ptr(),
                    command_line.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    flags,
                    std::ptr::null(),
                    dir.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
                    &info,
                    &mut process,
                )
            };
            if created == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: handles CreateProcessW gave us, closed once.
            unsafe {
                CloseHandle(process.thread);
                CloseHandle(process.process);
            }
            Ok(())
        };
        let flags = CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS;
        match spawn(flags | CREATE_BREAKAWAY_FROM_JOB) {
            // A job that forbids breaking away refuses the flag: start it inside the job then.
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => spawn(flags),
            other => other,
        }
    }

    /// prestissimo-relay's single-instance mutex for this user, `Local\prestissimo-relay-<SID>`
    /// (crates/mcp/src/relay/sys.rs, `instance_name`).
    pub fn relay_mutex_name() -> Option<String> {
        let sid = super::private::user_sid().ok()?;
        Some(format!("Local\\prestissimo-relay-{sid}"))
    }

    /// Whether the mutex `name` exists: some process (prestissimo-relay) holds it.
    pub fn relay_running(name: &str) -> bool {
        let name = wide(OsStr::new(name));
        // SAFETY: a NUL-terminated name; the handle is closed here.
        unsafe {
            let h = OpenMutexW(SYNCHRONIZE, 0, name.as_ptr());
            if h.is_null() {
                return false;
            }
            CloseHandle(h);
            true
        }
    }

    /// Waits up to `limit` for whoever owns the mutex `name` to let it go; whether it did (or
    /// there is no such mutex). prestissimo-relay's main thread owns its mutex, so this wait ends (the
    /// mutex abandoned) the moment prestissimo-relay exits: no polling. A won mutex is released at once
    /// (that needs no more access than SYNCHRONIZE), so it never stays owned by this thread.
    pub fn wait_relay_stopped(name: &str, limit: Duration) -> bool {
        let name = wide(OsStr::new(name));
        // SAFETY: a NUL-terminated name; the handle is released (when won) and closed here.
        unsafe {
            let h = OpenMutexW(SYNCHRONIZE, 0, name.as_ptr());
            if h.is_null() {
                return true;
            }
            let r = WaitForSingleObject(h, limit.as_millis().min(u32::MAX as u128 - 1) as u32);
            let stopped = r == WAIT_OBJECT_0 || r == WAIT_ABANDONED;
            if stopped {
                ReleaseMutex(h);
            }
            CloseHandle(h);
            stopped
        }
    }

    /// What the mutex tests need besides the functions above: a mutex made and owned the way
    /// prestissimo-relay makes its own, and a second look at one from another thread.
    #[cfg(test)]
    pub mod testing {
        use super::*;

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateMutexW(attributes: *const c_void, initial_owner: i32, name: *const u16) -> Handle;
        }

        const WAIT_TIMEOUT: u32 = 0x102;

        /// Creates the mutex `name` owned by this thread, as prestissimo-relay does (`CreateMutexW` with
        /// initial ownership); the handle as a number. Never released or closed: the process
        /// ending abandons it.
        pub fn hold(name: &str) -> usize {
            let name = wide(OsStr::new(name));
            // SAFETY: a NUL-terminated name.
            let h = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
            assert!(!h.is_null(), "CreateMutexW failed: {}", io::Error::last_os_error());
            h as usize
        }

        /// Opens the mutex `name` (to keep it in existence); the handle as a number.
        pub fn open(name: &str) -> usize {
            let name = wide(OsStr::new(name));
            // SAFETY: a NUL-terminated name.
            let h = unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) };
            assert!(!h.is_null(), "OpenMutexW failed: {}", io::Error::last_os_error());
            h as usize
        }

        /// Whether the calling thread can take the mutex right now (WAIT_OBJECT_0 or
        /// WAIT_ABANDONED); it is released again at once when taken.
        pub fn free_now(handle: usize) -> bool {
            let h = handle as Handle;
            // SAFETY: an open mutex handle of the caller's.
            unsafe {
                match WaitForSingleObject(h, 0) {
                    WAIT_OBJECT_0 | WAIT_ABANDONED => {
                        assert!(ReleaseMutex(h) != 0, "ReleaseMutex failed: {}", io::Error::last_os_error());
                        true
                    }
                    WAIT_TIMEOUT => false,
                    other => panic!("WaitForSingleObject gave {other:#x}"),
                }
            }
        }

        pub fn close(handle: usize) {
            // SAFETY: an open handle of the caller's, closed once.
            unsafe { CloseHandle(handle as Handle) };
        }
    }

    fn open_run(write: bool) -> io::Result<Option<Handle>> {
        let subkey = wide(OsStr::new(RUN_KEY));
        let mut key: Handle = std::ptr::null_mut();
        // SAFETY: a NUL-terminated subkey and an out pointer to a local.
        let r = unsafe {
            if write {
                let access = KEY_SET_VALUE | KEY_QUERY_VALUE;
                RegCreateKeyExW(hkcu(), subkey.as_ptr(), 0, std::ptr::null(), 0, access, std::ptr::null(), &mut key, std::ptr::null_mut())
            } else {
                RegOpenKeyExW(hkcu(), subkey.as_ptr(), 0, KEY_QUERY_VALUE, &mut key)
            }
        };
        match r {
            0 => Ok(Some(key)),
            ERROR_FILE_NOT_FOUND => Ok(None),
            e => Err(io::Error::from_raw_os_error(e)),
        }
    }

    pub fn run_get(name: &str) -> io::Result<Option<String>> {
        let Some(key) = open_run(false)? else { return Ok(None) };
        let name = wide(OsStr::new(name));
        // SAFETY: an open key, a NUL-terminated name, and a buffer of the size asked for; the
        // key is closed here.
        unsafe {
            let (mut kind, mut size) = (0u32, 0u32);
            let r = RegQueryValueExW(key, name.as_ptr(), std::ptr::null_mut(), &mut kind, std::ptr::null_mut(), &mut size);
            if r != 0 {
                RegCloseKey(key);
                return if r == ERROR_FILE_NOT_FOUND { Ok(None) } else { Err(io::Error::from_raw_os_error(r)) };
            }
            let mut buf = vec![0u16; (size as usize).div_ceil(2) + 1];
            let mut size = (buf.len() * 2) as u32;
            let r = RegQueryValueExW(key, name.as_ptr(), std::ptr::null_mut(), &mut kind, buf.as_mut_ptr().cast(), &mut size);
            RegCloseKey(key);
            if r != 0 {
                return Err(io::Error::from_raw_os_error(r));
            }
            if kind != REG_SZ && kind != REG_EXPAND_SZ {
                return Ok(Some(String::new()));
            }
            let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
            Ok(Some(String::from_utf16_lossy(&buf[..len])))
        }
    }

    pub fn run_set(name: &str, value: &str) -> io::Result<()> {
        let key = open_run(true)?.ok_or_else(|| io::Error::from_raw_os_error(ERROR_FILE_NOT_FOUND))?;
        let name = wide(OsStr::new(name));
        let data = wide(OsStr::new(value));
        // SAFETY: an open key, a NUL-terminated name, and the data with its length in bytes
        // (its NUL included); the key is closed here.
        let r = unsafe {
            let r = RegSetValueExW(key, name.as_ptr(), 0, REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32);
            RegCloseKey(key);
            r
        };
        if r == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(r))
        }
    }

    pub fn run_remove(name: &str) -> io::Result<bool> {
        let Some(key) = open_run(true)? else { return Ok(false) };
        let name = wide(OsStr::new(name));
        // SAFETY: an open key and a NUL-terminated name; the key is closed here.
        let r = unsafe {
            let r = RegDeleteValueW(key, name.as_ptr());
            RegCloseKey(key);
            r
        };
        match r {
            0 => Ok(true),
            ERROR_FILE_NOT_FOUND => Ok(false),
            e => Err(io::Error::from_raw_os_error(e)),
        }
    }
}

#[cfg(not(windows))]
mod web_sys {
    use std::io;
    use std::path::Path;
    use std::time::Duration;

    fn unsupported() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "the claude.ai relay runs on Windows only")
    }
    pub fn start_detached(_program: &Path) -> io::Result<()> {
        Err(unsupported())
    }
    pub fn relay_mutex_name() -> Option<String> {
        None
    }
    pub fn relay_running(_name: &str) -> bool {
        false
    }
    pub fn wait_relay_stopped(_name: &str, _limit: Duration) -> bool {
        true
    }
    pub fn run_get(_name: &str) -> io::Result<Option<String>> {
        Ok(None)
    }
    pub fn run_set(_name: &str, _value: &str) -> io::Result<()> {
        Err(unsupported())
    }
    pub fn run_remove(_name: &str) -> io::Result<bool> {
        Ok(false)
    }
}

// ---------------------------------------------------------------------------------------------
// Codex: config.toml edited as text
// ---------------------------------------------------------------------------------------------

/// A TOML basic string: `"C:\\Tools\\prestissimo-mcp.exe"`.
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

/// Where `[mcp_servers.prestissimo]` is in a lexed config.toml.
struct PrestissimoTable {
    header: usize,
    command: Option<usize>,
    first_pair: Option<usize>,
}

fn is_prestissimo_path(path: &[String]) -> bool {
    path.len() == 2 && path[0] == "mcp_servers" && path[1] == SERVER_NAME
}

/// Finds `[mcp_servers.prestissimo]`. An error when prestissimo (or `mcp_servers`) is written in a form this
/// editor leaves alone: an inline table, dotted keys, or an array of tables.
fn find_prestissimo(lines: &[toml_text::Line]) -> Result<Option<PrestissimoTable>, String> {
    use toml_text::Kind;
    let mut current: &[String] = &[];
    let mut in_array = false;
    let mut found: Option<PrestissimoTable> = None;
    for (i, line) in lines.iter().enumerate() {
        match &line.kind {
            Kind::Header { path, array } => {
                let top = path.first().is_some_and(|p| p == "mcp_servers");
                if *array && top && (path.len() == 1 || is_prestissimo_path(path)) {
                    return Err("mcp_servers is written as an array of tables ([[...]])".into());
                }
                if !*array && is_prestissimo_path(path) {
                    if found.is_some() {
                        return Err(format!("[mcp_servers.{SERVER_NAME}] appears twice"));
                    }
                    found = Some(PrestissimoTable { header: i, command: None, first_pair: None });
                }
                current = path;
                in_array = *array;
            }
            Kind::Pair { key, .. } => {
                if !in_array && is_prestissimo_path(current) {
                    let t = found.as_mut().expect("the header came first");
                    t.first_pair.get_or_insert(i);
                    if key.len() == 1 && key[0] == "command" && t.command.is_none() {
                        t.command = Some(i);
                    }
                    continue;
                }
                // Keys in prestissimo's own sub-tables ([mcp_servers.prestissimo.env]) are fine; keys that
                // reach into prestissimo from a table above it are not.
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

/// The command prestissimo's table runs, None when there is no table; an error for forms this editor
/// leaves alone.
pub(crate) fn codex_registered(text: &str) -> Result<Option<String>, String> {
    let (_, body) = split_bom(text);
    let lines = toml_text::lex(body)?;
    let Some(t) = find_prestissimo(&lines)? else { return Ok(None) };
    let command = t.command.and_then(|c| match &lines[c].kind {
        toml_text::Kind::Pair { value, .. } => toml_string_value(&body[value.clone()]),
        _ => None,
    });
    Ok(Some(command.unwrap_or_else(|| "(no command)".into())))
}

/// config.toml with `[mcp_servers.prestissimo]` running `exe`; None when it already does. Only prestissimo's
/// `command` line changes (or is added); every other byte is kept.
pub(crate) fn codex_with_prestissimo(text: &str, exe: &str) -> Result<Option<String>, String> {
    let (bom, body) = split_bom(text);
    let lines = toml_text::lex(body)?;
    let nl = newline_of(body);
    let value = toml_basic(exe);
    let new = match find_prestissimo(&lines)? {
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
    // Read the result back: prestissimo's command must now be exe.
    let check = toml_text::lex(&new).map_err(|e| format!("the edit would not read back ({e}), a bug in prestissimo connect"))?;
    let table = find_prestissimo(&check)?.ok_or("the edit lost the table, a bug in prestissimo connect")?;
    let command = table.command.and_then(|c| match &check[c].kind {
        toml_text::Kind::Pair { value, .. } => toml_string_value(&new[value.clone()]),
        _ => None,
    });
    if command.as_deref() != Some(exe) {
        return Err("the edit did not read back as intended, a bug in prestissimo connect".into());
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

/// The command prestissimo's entry runs, None when there is none; an error for JSON that cannot be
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

/// claude_desktop_config.json with `mcpServers.prestissimo.command` set to `exe`; None when it already
/// is. Other keys of prestissimo's entry stay; every byte outside the change is kept, key order
/// included. Malformed JSON is an error, and nothing is written for it.
pub(crate) fn desktop_with_prestissimo(text: &str, exe: &str) -> Result<Option<String>, String> {
    let (bom, body) = split_bom(text);
    if body.trim().is_empty() {
        let nl = newline_of(body);
        return desktop_with_prestissimo(&format!("{bom}{{}}{nl}"), exe);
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

    const UNREADABLE: &str = "its layout could not be followed, a bug in prestissimo connect";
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
                    Some(prestissimo) => match last(&prestissimo, "command") {
                        Some((_, command_span)) => splice(body, command_span, &command),
                        None => insert_member(body, &prestissimo, "command", &Gen::Raw(command), unit, nl),
                    },
                    // prestissimo's entry is not an object: it becomes one.
                    None => {
                        let compact = own_line_indent(body, key_start).is_none();
                        splice(body, span, &render(&entry, line_indent(body, key_start), unit, nl, compact))
                    }
                },
            }
        }
    };
    let reread: Value = serde_json::from_str(&new).map_err(|_| "the edit would not be valid JSON, a bug in prestissimo connect")?;
    if reread != expected {
        return Err("the edit would change more tha prestissimo's entry, a bug in prestissimo connect".into());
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
                "prestissimo-setup-test-{tag}-{}-{}",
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
    /// is one (its press and release arrive together, as when prestissimo reads a little late), and a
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

    const EXE: &str = r"C:\Users\Jane Doe\AppData\Local\Programs\prestissimo\prestissimo-mcp.exe";
    const EXE_TOML: &str = r#""C:\\Users\\Jane Doe\\AppData\\Local\\Programs\\prestissimo\\prestissimo-mcp.exe""#;
    const EXE_JSON: &str = r#""C:\\Users\\Jane Doe\\AppData\\Local\\Programs\\prestissimo\\prestissimo-mcp.exe""#;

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
        // Only a release of Enter (the one that started `prestissimo setup`) does not finish.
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
            assert!(!raw.get(), "raw mode is off while Apple is asked, so Ctrl+C can stop prestissimo");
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

        // A key that arrives with its own release only (prestissimo read it late) is still an answer.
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
        let path = dir.join("prestissimo").join("user-token.txt");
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

    // -- after the sign-in window --------------------------------------------------------------

    /// Runs what `prestissimo setup` does once the sign-in window has closed. The terminal is the script,
    /// handed over at most once (None: the terminal must not be touched at all).
    fn after_window(outcome: login::Outcome, script: Option<Script>, apple: Option<&FakeApple>, path: &Path) -> (bool, String, usize) {
        let mut script = script;
        let mut out = Vec::new();
        let mut opened = 0;
        let mut keys = || -> Result<Box<dyn Keys>> { Ok(Box::new(script.take().expect("the terminal is asked for at most once, and only when needed"))) };
        let check = |t: &str| apple.expect("no checker").check(t);
        let checker: Option<&Checker<'_>> = if apple.is_some() { Some(&check) } else { None };
        let mut open = || -> Result<()> {
            opened += 1;
            Ok(())
        };
        let saved = finish_window_setup(outcome, &mut keys, &mut out, checker, &mut open, path).unwrap();
        (saved, String::from_utf8(out).unwrap(), opened)
    }

    #[test]
    fn a_window_sign_in_that_saved_says_so_without_touching_the_terminal() {
        let dir = TempDir::new("window-saved");
        let path = dir.join("user-token.txt");
        let (saved, out, _) = after_window(login::Outcome::Saved { storefront: Some("au".into()) }, None, None, &path);
        assert!(saved);
        assert!(out.contains("storefront: au") && out.contains("Saved to") && out.contains("only your Windows account"), "{out}");
        let (saved, out, _) = after_window(login::Outcome::Saved { storefront: None }, None, None, &path);
        assert!(saved && out.contains("Signed in.") && !out.contains("storefront"), "{out}");
        let (saved, out, _) = after_window(login::Outcome::Cancelled, None, None, &path);
        assert!(!saved && out.contains("Cancelled; nothing was saved."), "{out}");
    }

    #[test]
    fn without_webview2_setup_falls_back_to_the_paste_flow_with_one_sentence_why() {
        let dir = TempDir::new("window-missing");
        let path = dir.join("user-token.txt");
        let token = fake_token(500, 30);
        let why = login::runtime_problem(Err(0x8007_0002_u32 as i32)).expect("no runtime, no window");
        let apple = FakeApple::new(vec![valid()]);
        let script = Script::default().typed("n").pasted(&token).enter();
        let (saved, out, opened) = after_window(login::Outcome::Unavailable(why.clone()), Some(script), Some(&apple), &path);
        assert!(saved, "{out}");
        assert_eq!(opened, 0);
        assert_eq!(out.matches(why.as_str()).count(), 1, "{out}");
        assert!(out.find(why.as_str()) < out.find("Paste the token"), "the reason comes first: {out}");
        assert!(out.contains("developer tools"), "the paste flow explains where the token is: {out}");
        assert_eq!(*apple.asked.borrow(), vec![token.clone()]);
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
        assert_no_leak(&out, &token);
    }

    #[test]
    fn apple_unreachable_after_the_window_saves_only_on_yes() {
        let dir = TempDir::new("window-unchecked");
        let path = dir.join("user-token.txt");
        let token = fake_token(500, 31);
        let unchecked = || login::Outcome::Unchecked { token: Secret::from(token.clone()), why: "network down".into() };
        let (saved, out, _) = after_window(unchecked(), Some(Script::default().typed("n")), None, &path);
        assert!(!saved && !path.exists());
        assert!(out.contains("network down") && out.contains("Nothing was saved"), "{out}");
        // A paste at the question is no answer either.
        let (saved, out, _) = after_window(unchecked(), Some(Script::default().pasted(&token).typed("n")), None, &path);
        assert!(!saved && !path.exists());
        assert_no_leak(&out, &token);
        let (saved, out, _) = after_window(unchecked(), Some(Script::default().typed("y")), None, &path);
        assert!(saved, "{out}");
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
        assert_no_leak(&out, &token);
        #[cfg(windows)]
        assert!(private::is_owner_only(&path).unwrap());
    }

    #[test]
    fn paste_and_check_do_not_go_together() {
        let e = setup_command(&["--paste", "--check"]).unwrap_err();
        assert!(e.to_string().contains("`--check` goes alone"), "{e}");
        let e = setup_command(&["--sign-in"]).unwrap_err();
        assert!(e.to_string().contains("unknown option") && e.to_string().contains("--paste"), "{e}");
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
        assert!(e.to_string().contains("Run `prestissimo setup`"), "{e}");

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

        // PRESTISSIMO_USER_TOKEN wins over the file; extra text around a token is reported, not used.
        let env = fake_token(380, 11);
        let apple = FakeApple::new(vec![valid()]);
        let mut out = Vec::new();
        check_token(Some(Secret::from(format!(" {env}\n"))), &path, &mut out, &|t| apple.check(t)).unwrap();
        assert_eq!(*apple.asked.borrow(), vec![env.clone()]);
        assert!(String::from_utf8(out).unwrap().contains("PRESTISSIMO_USER_TOKEN"));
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
        assert_eq!(b1.file_name().unwrap(), "config.toml.prestissimo-backup-20261212-010203");
        assert_eq!(b2.file_name().unwrap(), "config.toml.prestissimo-backup-20261212-010203-1");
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
        assert_eq!(fs::read_to_string(&real).unwrap(), format!("{original}\n[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\n"));
        assert_eq!(fs::read_to_string(&link).unwrap(), fs::read_to_string(&real).unwrap());
        assert!(out.contains("is a link to"), "{out}");
        assert_eq!(dir.names(), ["config.toml", "dotfiles"], "no backup or temp file next to the link");
        let mut beside: Vec<String> = fs::read_dir(&dotfiles).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        beside.sort();
        assert_eq!(beside, ["config.toml", "config.toml.prestissimo-backup-20261212-010203"], "the backup is next to the real file");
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
        codex_with_prestissimo(text, EXE).unwrap()
    }

    #[test]
    fn codex_an_empty_or_missing_config_gets_just_the_table() {
        let expected = format!("[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\n");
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
        let expected = format!("{original}\n[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\n");
        assert_eq!(codex(original).unwrap(), expected);
        // No final line break, a blank last line, CRLF line breaks.
        assert_eq!(codex("a = 1").unwrap(), format!("a = 1\n\n[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\n"));
        assert_eq!(codex("a = 1\n\n").unwrap(), format!("a = 1\n\n[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\n"));
        assert_eq!(codex("a = 1\r\n").unwrap(), format!("a = 1\r\n\r\n[mcp_servers.prestissimo]\r\ncommand = {EXE_TOML}\r\n"));
    }

    #[test]
    fn codex_the_same_path_is_left_alone() {
        let same = format!("[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\nargs = []\n");
        assert_eq!(codex(&same), None);
        let literal = format!("[mcp_servers.prestissimo]\ncommand = '{EXE}'\n");
        assert_eq!(codex(&literal), None);
        let other_case = format!("[mcp_servers.prestissimo]\ncommand = '{}'\n", EXE.to_uppercase());
        assert_eq!(codex(&other_case), None);
        assert_eq!(codex_registered(&literal).unwrap().as_deref(), Some(EXE));
    }

    #[test]
    fn codex_another_path_changes_only_that_value() {
        let original = "# mine\n[mcp_servers.prestissimo]   # prestissimo\ncommand = \"C:\\\\old build\\\\prestissimo-mcp.exe\"   # old\n\
                        args = []\nenv = { PRESTISSIMO_PLAYER = 'C:\\x\\prestissimo.exe' }\n\n[mcp_servers.prestissimo.env2]\nX = \"1\"\n\n[other]\nk = 1\n";
        let expected = original.replace("\"C:\\\\old build\\\\prestissimo-mcp.exe\"", EXE_TOML);
        assert_ne!(expected, original);
        assert_eq!(codex(original).unwrap(), expected);
        // Quoted and spaced header parts are the same table.
        let spaced = "[ mcp_servers . \"prestissimo\" ]\ncommand = 'C:\\old.exe'\n";
        assert_eq!(codex(spaced).unwrap(), format!("[ mcp_servers . \"prestissimo\" ]\ncommand = {EXE_TOML}\n"));
    }

    #[test]
    fn codex_a_table_without_a_command_gets_one_after_its_header() {
        assert_eq!(
            codex("[mcp_servers.prestissimo]\nargs = []\n").unwrap(),
            format!("[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\nargs = []\n")
        );
        assert_eq!(
            codex("[mcp_servers.prestissimo]\n    args = []\n").unwrap(),
            format!("[mcp_servers.prestissimo]\n    command = {EXE_TOML}\n    args = []\n")
        );
        assert_eq!(codex("[mcp_servers.prestissimo]").unwrap(), format!("[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\n"));
        // Only a sub-table of prestissimo so far: the table itself is added (valid TOML after it).
        let sub = "[mcp_servers.prestissimo.env]\nAM_PLAYER = 'C:\\prestissimo.exe'\n";
        assert_eq!(codex(sub).unwrap(), format!("{sub}\n[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\n"));
    }

    #[test]
    fn codex_strings_arrays_and_comments_that_look_like_tables_are_not_tables() {
        let original = "notes = \"\"\"\n[mcp_servers.prestissimo]\ncommand = \"evil\"\n\"\"\"\n\
                        raw = '''\n[mcp_servers.prestissimo]\n'''\nmatrix = [\n  [1, 2],\n  [3]  # [mcp_servers.prestissimo]\n]\n\
                        inline = { a = \"[x]\", b = [1, { c = 2 }] }\n# [mcp_servers.prestissimo]\nwhen = 1979-05-27 07:32:00Z\n";
        let expected = format!("{original}\n[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\n");
        assert_eq!(codex(original).unwrap(), expected);
    }

    #[test]
    fn codex_forms_it_does_not_edit_are_refused_and_the_file_is_untouched() {
        let refused = [
            "[mcp_servers]\nprestissimo = { command = \"x\" }\n",
            "[mcp_servers]\nprestissimo.command = \"x\"\n",
            "mcp_servers.prestissimo.command = \"x\"\n",
            "mcp_servers = { }\n",
            "[[mcp_servers]]\nname = \"x\"\n",
            "[mcp_servers.prestissimo]\ncommand = \"a\"\n[mcp_servers.prestissimo]\n",
            "a = \"unterminated\n",
            "a = \"\"\"never closed\n",
            "[broken\n",
            "key without value\n",
        ];
        let dir = TempDir::new("codex-refused");
        let config = dir.join("config.toml");
        for text in refused {
            assert!(codex_with_prestissimo(text, EXE).is_err(), "{text:?}");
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
        assert_eq!(codex("\u{feff}a = 1\n").unwrap(), format!("\u{feff}a = 1\n\n[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\n"));
    }

    #[test]
    fn codex_connect_backs_up_first_and_is_idempotent() {
        let dir = TempDir::new("codex-files");
        let config = dir.join("config.toml");
        let original = "model = \"gpt-5\"\n";
        fs::write(&config, original).unwrap();
        let mut out = Vec::new();
        connect_codex(&config, Path::new(EXE), now(), &mut out).unwrap();
        assert_eq!(fs::read_to_string(&config).unwrap(), format!("{original}\n[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\n"));
        let names = dir.names();
        assert_eq!(names, ["config.toml", "config.toml.prestissimo-backup-20261212-010203"]);
        assert_eq!(fs::read_to_string(dir.join(&names[1])).unwrap(), original);
        // Again: nothing to do, no new backup.
        let mut out = Vec::new();
        connect_codex(&config, Path::new(EXE), now(), &mut out).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("Nothing to do"));
        assert_eq!(dir.names().len(), 2);
        // A new location: one more backup, the value replaced.
        connect_codex(&config, Path::new(r"D:\prestissimo\prestissimo-mcp.exe"), now(), &mut Vec::new()).unwrap();
        assert!(fs::read_to_string(&config).unwrap().ends_with("command = \"D:\\\\prestissimo\\\\prestissimo-mcp.exe\"\n"));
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
                text.push_str("[mcp_servers.prestissimo]\ncommand = 'C:\\old\\prestissimo-mcp.exe'\n\n");
            }
        }
        assert!(text.len() > 1_000_000, "{}", text.len());
        let t = Instant::now();
        let new = codex(&text).unwrap();
        let elapsed = t.elapsed();
        assert_eq!(new, text.replace("'C:\\old\\prestissimo-mcp.exe'", EXE_TOML));
        assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");
    }

    // -- Claude Desktop ------------------------------------------------------------------------

    fn desktop(text: &str) -> Option<String> {
        desktop_with_prestissimo(text, EXE).unwrap()
    }

    fn fresh_desktop() -> String {
        format!("{{\n  \"mcpServers\": {{\n    \"prestissimo\": {{\n      \"command\": {EXE_JSON}\n    }}\n  }}\n}}")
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
        assert_eq!(v["mcpServers"]["prestissimo"]["command"], EXE);
        assert_eq!(fs::read_dir(dir.join("Claude")).unwrap().count(), 1);
    }

    #[test]
    fn desktop_other_servers_and_keys_are_kept_in_their_order() {
        let original = "{\n  \"globalShortcut\": \"Ctrl+Space\",\n  \"mcpServers\": {\n    \"zeta\": {\n      \"command\": \"z.exe\",\n      \
                        \"args\": [\"--flag\", \"{\"]\n    },\n    \"alpha\": {\n      \"command\": \"a.exe\"\n    }\n  },\n  \"preferences\": {\"theme\": \"dark\"}\n}\n";
        let expected = original.replace(
            "\"a.exe\"\n    }\n  },",
            &format!("\"a.exe\"\n    }},\n    \"prestissimo\": {{\n      \"command\": {EXE_JSON}\n    }}\n  }},"),
        );
        assert_ne!(expected, original);
        assert_eq!(desktop(original).unwrap(), expected);
        // No mcpServers yet: added as the last key, in the file's own indentation.
        let original = "{\n    \"theme\": \"dark\",\n    \"zoom\": 1.5\n}";
        let expected = format!(
            "{{\n    \"theme\": \"dark\",\n    \"zoom\": 1.5,\n    \"mcpServers\": {{\n        \"prestissimo\": {{\n            \"command\": {EXE_JSON}\n        }}\n    }}\n}}"
        );
        assert_eq!(desktop(original).unwrap(), expected);
    }

    #[test]
    fn desktop_an_existing_entry_gets_only_its_command_changed() {
        let original = "{\"mcpServers\": {\"prestissimo\": {\"args\": [\"-v\"], \"command\": \"C:\\\\old\\\\prestissimo-mcp.exe\", \"env\": {\"A\": \"1\"}}}}";
        let expected = original.replace("\"C:\\\\old\\\\prestissimo-mcp.exe\"", EXE_JSON);
        assert_eq!(desktop(original).unwrap(), expected);
        let same = format!("{{\"mcpServers\": {{\"prestissimo\": {{\"command\": {EXE_JSON}}}}}}}");
        assert_eq!(desktop(&same), None);
        assert_eq!(desktop_registered(&same).unwrap().as_deref(), Some(EXE));
        // An entry without a command gains one; an entry that is not an object becomes one.
        let v: Value = serde_json::from_str(&desktop("{\"mcpServers\": {\"prestissimo\": {\"args\": []}}}").unwrap()).unwrap();
        assert_eq!(v, json!({"mcpServers": {"prestissimo": {"args": [], "command": EXE}}}));
        let v: Value = serde_json::from_str(&desktop("{\"mcpServers\": {\"prestissimo\": null}}").unwrap()).unwrap();
        assert_eq!(v, json!({"mcpServers": {"prestissimo": {"command": EXE}}}));
    }

    #[test]
    fn desktop_compact_crlf_and_bom_files_keep_their_style() {
        assert_eq!(
            desktop("{\"mcpServers\":{\"a\":{\"command\":\"a.exe\"}}}").unwrap(),
            format!("{{\"mcpServers\":{{\"a\":{{\"command\":\"a.exe\"}}, \"prestissimo\": {{\"command\": {EXE_JSON}}}}}}}")
        );
        let crlf = "\u{feff}{\r\n  \"a\": 1\r\n}\r\n";
        assert_eq!(
            desktop(crlf).unwrap(),
            format!("\u{feff}{{\r\n  \"a\": 1,\r\n  \"mcpServers\": {{\r\n    \"prestissimo\": {{\r\n      \"command\": {EXE_JSON}\r\n    }}\r\n  }}\r\n}}\r\n")
        );
    }

    #[test]
    fn desktop_malformed_json_is_refused_without_writing() {
        let dir = TempDir::new("desktop-bad");
        let config = dir.join(DESKTOP_CONFIG);
        for bad in ["{\"mcpServers\": {", "[1, 2]", "{\"mcpServers\": []}", "{\"a\": 1,}", "// comment\n{}", "\"text\""] {
            assert!(desktop_with_prestissimo(bad, EXE).is_err(), "{bad}");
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
        assert_eq!(names, [DESKTOP_CONFIG.to_string(), format!("{DESKTOP_CONFIG}.prestissimo-backup-20261212-010203")]);
        assert_eq!(fs::read_to_string(dir.join(&names[1])).unwrap(), original);
        let v: Value = serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(v, json!({"mcpServers": {"other": {"command": "o.exe"}, "prestissimo": {"command": EXE}}}));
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
        assert_eq!(v["mcpServers"]["prestissimo"]["command"], EXE);
    }

    // -- Claude Code ---------------------------------------------------------------------------

    const GET_SAME: &str = "prestissimo:\n  Scope: User config (available in all your projects)\n  Status: \u{1b}[32mConnected\u{1b}[0m\n  Type: stdio\n  \
                            Command: C:\\Users\\Jane Doe\\AppData\\Local\\Programs\\prestissimo\\prestissimo-mcp.exe\n  Args: \n";

    #[test]
    fn claude_code_not_on_path_prints_the_command() {
        let runner = FakeRunner::new(vec![]);
        let mut out = Vec::new();
        connect_claude_code(&runner, None, Path::new(EXE), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains(&format!("claude mcp add --scope user prestissimo -- \"{EXE}\"")), "{out}");
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn claude_code_adds_when_missing_and_does_nothing_when_present() {
        let claude = Path::new(r"C:\npm\claude.cmd");
        let runner = FakeRunner::new(vec![(false, "No MCP server found with name: prestissimo"), (true, "Added stdio MCP server prestissimo")]);
        connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut Vec::new()).unwrap();
        assert_eq!(runner.calls(), [format!("claude.cmd mcp get prestissimo"), format!("claude.cmd mcp add --scope user prestissimo -- {EXE}")]);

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
            ["claude.exe mcp get prestissimo".to_string(), "claude.exe mcp remove --scope user prestissimo".into(), format!("claude.exe mcp add --scope user prestissimo -- {EXE}")]
        );

        let local = other.replace("User config (available in all your projects)", "Local config (private to you in this project)");
        let runner = FakeRunner::new(vec![(true, &local)]);
        let e = connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut Vec::new()).unwrap_err();
        assert!(e.to_string().contains("claude mcp remove prestissimo"), "{e}");
        assert_eq!(runner.calls().len(), 1, "nothing removed or added");

        let runner = FakeRunner::new(vec![(false, ""), (false, "boom")]);
        let e = connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut Vec::new()).unwrap_err();
        assert!(e.to_string().contains("boom") && e.to_string().contains("claude mcp add --scope user"), "{e}");
    }

    #[test]
    fn claude_code_this_path_for_this_folder_only_still_gets_a_user_scope_entry() {
        let claude = Path::new(r"C:\bin\claude.exe");
        let local_same = GET_SAME.replace("User config (available in all your projects)", "Local config (private to you in this project)");
        let add = format!("claude.exe mcp add --scope user prestissimo -- {EXE}");

        let runner = FakeRunner::new(vec![(true, &local_same), (true, "Added stdio MCP server prestissimo to user config")]);
        let mut out = Vec::new();
        connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut out).unwrap();
        assert_eq!(runner.calls(), ["claude.exe mcp get prestissimo".to_string(), add.clone()]);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("this folder only") && out.contains("registered for every project"), "{out}");
        assert!(!out.contains("Nothing to do"), "{out}");

        // A project-scope entry, and a user-scope one already behind it.
        let project_same = GET_SAME.replace("User config (available in all your projects)", "Project config (shared via .mcp.json)");
        let runner = FakeRunner::new(vec![(true, &project_same), (false, "MCP server prestissimo already exists in user config")]);
        let mut out = Vec::new();
        connect_claude_code(&runner, Some(claude), Path::new(EXE), &mut out).unwrap();
        assert_eq!(runner.calls(), ["claude.exe mcp get prestissimo".to_string(), add]);
        assert!(String::from_utf8(out).unwrap().contains("from another folder"));

        // "already exists" with a user-scope entry seen as missing is still a failure.
        let runner = FakeRunner::new(vec![(false, ""), (false, "MCP server prestissimo already exists in user config")]);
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
    fn list_shows_each_client_and_whether_prestissimo_is_connected() {
        let dir = TempDir::new("list");
        let codex_config = dir.join("codex").join("config.toml");
        fs::create_dir_all(codex_config.parent().unwrap()).unwrap();
        fs::write(&codex_config, format!("[mcp_servers.prestissimo]\ncommand = {EXE_TOML}\n")).unwrap();
        let desktop_dir = dir.join("Claude");
        fs::create_dir_all(&desktop_dir).unwrap();
        fs::write(desktop_dir.join(DESKTOP_CONFIG), "{\"mcpServers\": {\"prestissimo\": {\"command\": \"C:\\\\old.exe\"}}}").unwrap();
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
        assert!(out.contains("Claude Code     found; not connected: run `prestissimo connect claude-code`"), "{out}");
        assert!(out.contains("Codex           connected"), "{out}");
        assert!(out.contains("Claude Desktop  found; prestissimo runs C:\\old.exe"), "{out}");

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
        connect(AiClient::ClaudeDesktop, Path::new(r"D:\prestissimo-mcp.exe"), &places, &runner, now(), &mut out).unwrap();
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

#[cfg(test)]
mod web_tests {
    //! `prestissimo connect claude-web` with a fake Wrangler, npm and prestissimo-relay, and a fake Run key: no real
    //! program is run, no registry is touched, and every file lives in a temporary folder.

    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::time::Instant;

    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!("prestissimo-web-test-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Temp(p)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// An installed prestissimo (prestissimo.exe, prestissimo-relay.exe and the relay folder) in a temporary folder.
    fn installed(temp: &Temp) -> WebPlaces {
        let programs = temp.0.join("Programs").join("prestissimo");
        let worker = programs.join("relay");
        fs::create_dir_all(&worker).unwrap();
        for f in ["prestissimo.exe", "prestissimo-relay.exe"] {
            fs::write(programs.join(f), "").unwrap();
        }
        fs::write(worker.join("package.json"), "{}").unwrap();
        fs::write(worker.join("wrangler.jsonc"), "{}").unwrap();
        fs::write(worker.join("package-lock.json"), "{}").unwrap();
        WebPlaces {
            relay_json: temp.0.join("Roaming").join("prestissimo").join(RELAY_JSON),
            relay_exe: programs.join("prestissimo-relay.exe"),
            worker_dir: worker_dir_near(&programs),
            npx: Some(PathBuf::from(r"C:\nodejs\npx.cmd")),
            npm: Some(PathBuf::from(r"C:\nodejs\npm.cmd")),
        }
    }

    /// What `npm ci` leaves behind.
    fn install_packages(dir: &Path) {
        fs::create_dir_all(dir.join("node_modules").join("wrangler")).unwrap();
        fs::write(dir.join("node_modules").join("wrangler").join("package.json"), "{}").unwrap();
        fs::write(dir.join("node_modules").join(".package-lock.json"), "{}").unwrap();
        // The lock file is older than what was installed from it.
        let lock = fs::File::options().write(true).open(dir.join("package-lock.json")).unwrap();
        lock.set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
    }

    fn deploy_output(worker: &str) -> String {
        format!(
            "\u{1b}[33m \u{26c5}\u{fe0f} wrangler 4.173.1\u{1b}[0m\n\
             ------------------------------\n\
             Total Upload: 120.33 KiB / gzip: 28.10 KiB\n\
             Your Worker has access to the following bindings:\n\
             env.RELAY (RelayHub)                      Durable Object\n\
             env.OAUTH_KV ({worker}-oauth-kv)          KV Namespace\n\
             See https://developers.cloudflare.com/workers/ for more.\n\
             Uploaded {worker} (3.12 sec)\n\
             Deployed {worker} triggers (1.05 sec)\n  \
             \u{1b}[4mhttps://{worker}.jane-doe.workers.dev\u{1b}[0m\n\
             Current Version ID: 0f1e2d3c-0000-4000-8000-000000000000\n"
        )
    }

    #[derive(Clone, Debug)]
    struct Call {
        program: String,
        args: Vec<String>,
        dir: Option<PathBuf>,
        io: &'static str,
        input: Option<String>,
    }

    impl Call {
        fn line(&self) -> String {
            format!("{} {}", self.program, self.args.join(" "))
        }
    }

    struct FakePrograms {
        calls: RefCell<Vec<Call>>,
        signed_in: Cell<bool>,
        login_works: bool,
        npm_works: bool,
        /// None: a good deploy.
        deploy: Option<(bool, String)>,
        /// A secret put that fails, and echoes its value (a misbehaving Wrangler).
        secret_fails: Option<&'static str>,
        /// What that failing secret put says before the value.
        secret_says: &'static str,
        /// How many status checks answer "not linked" before "linked".
        unlinked_checks: Cell<usize>,
        running: Cell<bool>,
        started: RefCell<Vec<PathBuf>>,
        pauses: Cell<usize>,
        status_fails: bool,
    }

    impl Default for FakePrograms {
        fn default() -> Self {
            FakePrograms {
                calls: RefCell::default(),
                signed_in: Cell::new(true),
                login_works: true,
                npm_works: true,
                deploy: None,
                secret_fails: None,
                secret_says: "X [ERROR] A request to the Cloudflare API failed.",
                unlinked_checks: Cell::new(0),
                running: Cell::new(false),
                started: RefCell::default(),
                pauses: Cell::new(0),
                status_fails: false,
            }
        }
    }

    impl FakePrograms {
        fn lines(&self) -> Vec<String> {
            self.calls.borrow().iter().map(Call::line).collect()
        }

        fn input_for(&self, secret: &str) -> String {
            let calls = self.calls.borrow();
            let call = calls.iter().find(|c| c.args.get(3).map(String::as_str) == Some(secret)).expect("the secret was put");
            assert_eq!(call.io, "input");
            call.input.clone().unwrap()
        }
    }

    impl Programs for FakePrograms {
        fn run(&self, program: &Path, args: &[&str], dir: Option<&Path>, io: Io<'_>) -> Result<(bool, String)> {
            let name = program.file_name().unwrap().to_string_lossy().into_owned();
            let (io_name, input) = match io {
                Io::Capture => ("capture", None),
                Io::Terminal => ("terminal", None),
                Io::Input(s) => ("input", Some(s.to_string())),
                Io::Login => ("login", None),
            };
            self.calls.borrow_mut().push(Call {
                program: name.clone(),
                args: args.iter().map(|a| a.to_string()).collect(),
                dir: dir.map(Path::to_path_buf),
                io: io_name,
                input: input.clone(),
            });
            Ok(match (name.as_str(), args) {
                ("npm.cmd", ["ci" | "install", ..]) => {
                    if self.npm_works {
                        install_packages(dir.unwrap());
                    }
                    (self.npm_works, String::new())
                }
                ("npx.cmd", ["wrangler", "whoami"]) if self.signed_in.get() => {
                    (true, "\u{1b}[1mGetting User settings...\u{1b}[0m\nYou are logged in with an OAuth Token, associated with the email jane@example.com.".into())
                }
                ("npx.cmd", ["wrangler", "whoami"]) => (true, "Getting User settings...\nYou are not authenticated. Please run `wrangler login`.".into()),
                ("npx.cmd", ["wrangler", "login", "--browser=false"]) => {
                    self.signed_in.set(self.login_works);
                    (self.login_works, String::new())
                }
                ("npx.cmd", ["wrangler", "secret", "put", secret, "--name", worker]) => {
                    if self.secret_fails == Some(*secret) {
                        (false, format!("{}\nvalue was {}", self.secret_says, input.unwrap_or_default()))
                    } else {
                        (true, format!("Creating the secret for the Worker \"{worker}\"\nSuccess! Uploaded secret {secret}"))
                    }
                }
                ("npx.cmd", ["wrangler", "deploy", "--name", worker]) => match &self.deploy {
                    Some(answer) => answer.clone(),
                    None => (true, deploy_output(worker)),
                },
                ("prestissimo-relay.exe", ["status"]) if self.status_fails => (false, "could not reach the Worker at x.workers.dev: timed out".into()),
                ("prestissimo-relay.exe", ["status"]) => {
                    let unlinked = self.unlinked_checks.get();
                    self.unlinked_checks.set(unlinked.saturating_sub(1));
                    (true, format!("{{\"grants\":2,\"linked\":{}}}\n", unlinked == 0 && self.running.get()))
                }
                ("prestissimo-relay.exe", ["revoke-all"]) => (true, "{\"revoked\":3}\n".into()),
                _ => panic!("unexpected program: {name} {args:?}"),
            })
        }

        fn start(&self, program: &Path) -> Result<()> {
            self.started.borrow_mut().push(program.to_path_buf());
            self.running.set(true);
            Ok(())
        }

        fn relay_running(&self) -> bool {
            self.running.get()
        }

        fn wait_relay_stopped(&self, _limit: Duration) -> bool {
            self.running.set(false);
            true
        }

        fn pause(&self, _d: Duration) {
            self.pauses.set(self.pauses.get() + 1);
        }
    }

    #[derive(Default)]
    struct FakeRunKey(RefCell<HashMap<String, String>>);

    impl RunKey for FakeRunKey {
        fn get(&self, name: &str) -> Result<Option<String>> {
            Ok(self.0.borrow().get(name).cloned())
        }
        fn set(&self, name: &str, value: &str) -> Result<()> {
            self.0.borrow_mut().insert(name.into(), value.into());
            Ok(())
        }
        fn remove(&self, name: &str) -> Result<bool> {
            Ok(self.0.borrow_mut().remove(name).is_some())
        }
    }

    fn text(out: Vec<u8>) -> String {
        String::from_utf8(out).unwrap()
    }

    fn connect_web(places: &WebPlaces, programs: &FakePrograms, run_key: &FakeRunKey) -> Result<String> {
        let mut out = Vec::new();
        let r = connect_claude_web(places, programs, run_key, &mut out);
        let out = text(out);
        assert!(!out.contains('\u{2014}'), "no em dash: {out}");
        r.map(|_| out)
    }

    // -- the full setup ------------------------------------------------------------------------

    #[test]
    fn the_sign_in_link_is_read_whole_out_of_wranglers_output() {
        let link = "https://dash.cloudflare.com/oauth2/auth?response_type=code&client_id=54d11594-84e4-41aa-b438-e81b8fa78ee7&redirect_uri=http%3A%2F%2Flocalhost%3A8976%2Foauth%2Fcallback&scope=account%3Aread%20offline_access&state=a.b&code_challenge=x-y_z&code_challenge_method=S256";
        assert_eq!(login_link(&format!("Visit this link to authenticate: {link}")), Some(link));
        assert_eq!(login_link(&format!("Opening a link in your default browser: {link}")), Some(link));
        assert_eq!(login_link(&format!("\u{1b}[2m{link}\u{1b}[0m")), Some(link), "colour codes are not part of it");
        assert_eq!(login_link(&format!("  {link}  ")), Some(link));
        assert_eq!(login_link("Attempting to login via OAuth..."), None);
        assert_eq!(login_link("see https://developers.cloudflare.com/cf/"), None);
    }

    #[test]
    fn a_first_setup_signs_in_deploys_and_links_without_ever_showing_the_relay_secret() {
        let temp = Temp::new("first");
        let places = installed(&temp);
        let programs = FakePrograms { signed_in: Cell::new(false), ..FakePrograms::default() };
        let run_key = FakeRunKey::default();
        let out = connect_web(&places, &programs, &run_key).unwrap();

        let file = RelayFile::parse(&fs::read_to_string(&places.relay_json).unwrap()).unwrap();
        let worker = file.worker.clone();
        assert!(is_worker_name(&worker), "{worker}");
        assert_eq!(
            programs.lines(),
            [
                "npm.cmd ci --no-audit --no-fund".to_string(),
                "npx.cmd wrangler whoami".into(),
                "npx.cmd wrangler login --browser=false".into(),
                "npx.cmd wrangler whoami".into(),
                format!("npx.cmd wrangler secret put APPROVAL_CODE --name {worker}"),
                format!("npx.cmd wrangler secret put RELAY_SECRET --name {worker}"),
                format!("npx.cmd wrangler deploy --name {worker}"),
                "prestissimo-relay.exe status".into(),
            ]
        );
        let calls = programs.calls.borrow().clone();
        let worker_dir = places.worker_dir.clone().unwrap();
        for c in &calls {
            if c.program != "prestissimo-relay.exe" {
                assert_eq!(c.dir.as_deref(), Some(worker_dir.as_path()), "{} runs in the relay folder", c.line());
            }
        }
        assert_eq!(calls[0].io, "terminal", "npm shows its progress");
        assert_eq!(calls[2].io, "login", "the sign-in talks to the user, and the link is opened by prestissimo");
        assert_eq!(calls[2].args, ["wrangler", "login", "--browser=false"], "Wrangler does not open the link itself");

        // The secrets went to Wrangler on its input, and are what relay.json holds.
        assert_eq!(programs.input_for("RELAY_SECRET"), file.relay_secret);
        assert_eq!(programs.input_for("APPROVAL_CODE"), file.approval_code);
        assert!(is_relay_secret(&file.relay_secret) && is_approval_code(&file.approval_code), "{file:?}");
        for c in &calls {
            let line = c.line();
            assert!(!line.contains(&file.relay_secret) && !line.contains(&file.approval_code), "a secret on a command line: {line}");
        }
        assert_eq!(file.url, format!("https://{worker}.jane-doe.workers.dev"));
        assert!(private::is_owner_only(&places.relay_json).unwrap(), "relay.json is readable by its owner only");
        let keys: Vec<String> = serde_json::from_str::<Value>(&file.to_json()).unwrap().as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys.len(), 4, "{keys:?}");

        // Started now and at every sign-in.
        assert_eq!(*programs.started.borrow(), [places.relay_exe.clone()]);
        assert_eq!(run_key.get(RUN_VALUE).unwrap(), Some(format!("\"{}\"", places.relay_exe.display())));

        // The user sees the connector URL and the code, never the relay secret.
        assert!(out.contains(&format!("Connector URL:  https://{worker}.jane-doe.workers.dev/mcp")), "{out}");
        assert!(out.contains(&format!("Approval code:  {}", grouped_code(&file.approval_code))), "{out}");
        assert!(out.contains("linked to it") && out.contains("Add custom connector"), "{out}");
        assert!(!out.contains(&file.relay_secret), "{out}");
        assert!(fs::read_dir(places.relay_json.parent().unwrap()).unwrap().count() == 1, "no temporary file is left");
    }

    #[test]
    fn running_it_again_keeps_the_worker_and_its_secrets_so_nothing_connected_breaks() {
        let temp = Temp::new("again");
        let places = installed(&temp);
        install_packages(places.worker_dir.as_ref().unwrap());
        let first = FakePrograms::default();
        let run_key = FakeRunKey::default();
        connect_web(&places, &first, &run_key).unwrap();
        let before = RelayFile::parse(&fs::read_to_string(&places.relay_json).unwrap()).unwrap();

        let again = FakePrograms { running: Cell::new(true), ..FakePrograms::default() };
        let out = connect_web(&places, &again, &run_key).unwrap();
        let after = RelayFile::parse(&fs::read_to_string(&places.relay_json).unwrap()).unwrap();
        assert_eq!(after, before, "same Worker, secret and code");
        assert!(!again.lines().iter().any(|l| l.starts_with("npm") || l.contains("login")), "{:?}", again.lines());
        assert!(again.started.borrow().is_empty(), "the running prestissimo-relay picks up relay.json itself");
        assert_eq!(again.input_for("RELAY_SECRET"), before.relay_secret, "the Worker gets the same secret again");
        assert!(out.contains("linked to it"), "{out}");
    }

    #[test]
    fn secrets_others_could_read_are_replaced_and_a_newer_lock_file_reinstalls() {
        let temp = Temp::new("exposed");
        let places = installed(&temp);
        install_packages(places.worker_dir.as_ref().unwrap());
        let old = RelayFile {
            url: "https://prestissimo-relay-qwerty.jane-doe.workers.dev".into(),
            relay_secret: "A".repeat(43),
            approval_code: "ABCDEFGHJKMNPQRS".into(),
            worker: "prestissimo-relay-qwerty".into(),
        };
        fs::create_dir_all(places.relay_json.parent().unwrap()).unwrap();
        // A plain file takes its folder's access list: not owner-only.
        fs::write(&places.relay_json, old.to_json()).unwrap();
        // A prestissimo update brought a newer lock file.
        let lock = fs::File::options().write(true).open(places.worker_dir.as_ref().unwrap().join("package-lock.json")).unwrap();
        lock.set_modified(SystemTime::now() + Duration::from_secs(60)).unwrap();
        drop(lock);
        let programs = FakePrograms::default();
        connect_web(&places, &programs, &FakeRunKey::default()).unwrap();
        let new = RelayFile::parse(&fs::read_to_string(&places.relay_json).unwrap()).unwrap();
        assert_eq!(new.worker, old.worker, "the same Worker");
        assert_ne!(new.relay_secret, old.relay_secret);
        assert_ne!(new.approval_code, old.approval_code);
        assert!(private::is_owner_only(&places.relay_json).unwrap());
        assert_eq!(programs.lines()[0], "npm.cmd ci --no-audit --no-fund");
    }

    #[test]
    fn failures_leave_relay_json_the_run_key_and_the_relay_alone() {
        // A login with several Cloudflare accounts: the first Wrangler command that needs an
        // account says so, and that is the first secret put (before any deploy).
        let temp = Temp::new("deploy-fails");
        let places = installed(&temp);
        install_packages(places.worker_dir.as_ref().unwrap());
        let programs = FakePrograms {
            secret_fails: Some("APPROVAL_CODE"),
            secret_says: "\u{1b}[31mX [ERROR]\u{1b}[0m More than one account available but unable to select one in non-interactive mode.",
            ..FakePrograms::default()
        };
        let run_key = FakeRunKey::default();
        let e = format!("{:#}", connect_web(&places, &programs, &run_key).unwrap_err());
        let code = programs.input_for("APPROVAL_CODE");
        let worker = RelayFile::parse(&fs::read_to_string(places.unfinished()).unwrap()).unwrap().worker;
        assert!(e.contains(&format!("Setting APPROVAL_CODE on the Worker {worker} failed")), "{e}");
        assert!(e.contains("CLOUDFLARE_ACCOUNT_ID") && e.contains("More than one account"), "the hint reaches a failed secret put: {e}");
        assert!(!e.contains(&code), "the code Wrangler echoed is cut out: {e}");
        assert!(!programs.lines().iter().any(|l| l.contains("RELAY_SECRET") || l.contains("deploy")), "{:?}", programs.lines());
        assert!(!places.relay_json.exists());
        assert!(run_key.0.borrow().is_empty());
        assert!(programs.started.borrow().is_empty());

        // A secret that cannot be set: the error never repeats its value.
        let programs = FakePrograms { secret_fails: Some("RELAY_SECRET"), ..FakePrograms::default() };
        let e = format!("{:#}", connect_web(&places, &programs, &run_key).unwrap_err());
        let secret = programs.input_for("RELAY_SECRET");
        assert!(e.contains("Setting RELAY_SECRET") && !e.contains(&secret), "{e}");
        assert!(e.contains(&format!("npx wrangler delete --name {worker}")), "the Worker of the unfinished setup is named: {e}");
        assert!(!programs.lines().iter().any(|l| l.contains("deploy")), "nothing is deployed without its secrets");
        assert!(!places.relay_json.exists() && run_key.0.borrow().is_empty());

        // A sign-in that does not finish.
        let programs = FakePrograms { signed_in: Cell::new(false), login_works: false, ..FakePrograms::default() };
        let e = connect_web(&places, &programs, &run_key).unwrap_err();
        assert!(format!("{e:#}").contains("sign-in did not finish"), "{e:#}");
        assert!(!programs.lines().iter().any(|l| l.contains("secret") || l.contains("deploy")));

        // npm cannot install the packages.
        let fresh = Temp::new("npm-fails");
        let places = installed(&fresh);
        let programs = FakePrograms { npm_works: false, ..FakePrograms::default() };
        let e = connect_web(&places, &programs, &run_key).unwrap_err();
        assert!(format!("{e:#}").contains("npm could not install"), "{e:#}");
        assert_eq!(programs.lines().len(), 1);

        // A deploy that names no workers.dev address, on a first setup.
        let programs = FakePrograms { deploy: Some((true, "Uploaded prestissimo-relay-x (1 sec)\nNo deploy targets".into())), ..FakePrograms::default() };
        install_packages(places.worker_dir.as_ref().unwrap());
        let e = connect_web(&places, &programs, &run_key).unwrap_err();
        assert!(format!("{e:#}").contains("workers.dev"), "{e:#}");
        assert!(!places.relay_json.exists());
    }

    #[test]
    fn a_first_setup_that_failed_after_cloudflare_heard_of_its_worker_is_finished_on_that_worker() {
        // A new Cloudflare account without a workers.dev subdomain: the secrets are set (which
        // already creates the Worker), then the deploy fails.
        let temp = Temp::new("retry");
        let places = installed(&temp);
        install_packages(places.worker_dir.as_ref().unwrap());
        let run_key = FakeRunKey::default();
        let failing = FakePrograms {
            deploy: Some((false, "X [ERROR] You need to register a workers.dev subdomain before publishing to workers.dev".into())),
            ..FakePrograms::default()
        };
        let e = format!("{:#}", connect_web(&places, &failing, &run_key).unwrap_err());
        let pending = RelayFile::parse(&fs::read_to_string(places.unfinished()).unwrap()).unwrap();
        let worker = pending.worker.clone();
        assert!(is_worker_name(&worker), "{worker}");
        assert!(failing.lines().contains(&format!("npx.cmd wrangler secret put APPROVAL_CODE --name {worker}")), "{:?}", failing.lines());
        assert!(e.contains(&format!("Deploying the relay Worker {worker} failed")) && e.contains("Workers & Pages"), "{e}");
        assert!(e.contains("finishes that same Worker") && e.contains(&format!("npx wrangler delete --name {worker}")), "{e}");
        assert!(!e.contains(&pending.relay_secret) && !e.contains(&pending.approval_code), "{e}");
        assert_eq!(pending.url, "", "no address yet");
        assert_eq!(failing.input_for("RELAY_SECRET"), pending.relay_secret, "what was written down is what Cloudflare got");
        assert_eq!(failing.input_for("APPROVAL_CODE"), pending.approval_code);
        assert!(private::is_owner_only(&places.unfinished()).unwrap(), "the secrets written down are readable by the user alone");
        assert!(!places.relay_json.exists(), "prestissimo-relay gets nothing until the deploy worked");
        assert!(run_key.0.borrow().is_empty() && failing.started.borrow().is_empty());
        assert_eq!(web_status_line(&places, &failing, &run_key), "setup did not finish: run `prestissimo connect claude-web` again");

        // The retry finishes the same Worker with the same secrets: no second Worker.
        let retry = FakePrograms::default();
        connect_web(&places, &retry, &run_key).unwrap();
        let file = RelayFile::parse(&fs::read_to_string(&places.relay_json).unwrap()).unwrap();
        assert_eq!(file.worker, worker, "the same Worker");
        assert_eq!((&file.relay_secret, &file.approval_code), (&pending.relay_secret, &pending.approval_code), "the same secrets");
        let named: Vec<String> = retry.lines().into_iter().filter(|l| l.contains("--name")).collect();
        assert_eq!(named.len(), 3, "{named:?}");
        assert!(named.iter().all(|l| l.ends_with(&format!("--name {worker}"))), "{named:?}");
        assert!(!places.unfinished().exists(), "relay.json remembers the Worker from now on");
        assert_eq!(fs::read_dir(places.relay_json.parent().unwrap()).unwrap().count(), 1, "only relay.json is left");

        // A failed setup that is then removed: the Worker it may have left is named.
        let other = Temp::new("retry-remove");
        let places = installed(&other);
        install_packages(places.worker_dir.as_ref().unwrap());
        let run_key = FakeRunKey::default();
        let failing = FakePrograms { deploy: Some((false, "X [ERROR] Something else went wrong".into())), ..FakePrograms::default() };
        connect_web(&places, &failing, &run_key).unwrap_err();
        let worker = RelayFile::parse(&fs::read_to_string(places.unfinished()).unwrap()).unwrap().worker;
        let mut out = Vec::new();
        remove_web(&places, &failing, &run_key, &mut out).unwrap();
        let out = text(out);
        assert!(out.contains("did not finish") && out.contains(&format!("npx wrangler delete --name {worker}")), "{out}");
        assert!(!places.unfinished().exists());
        assert_eq!(web_status_line(&places, &failing, &run_key), "not set up: run `prestissimo connect claude-web`");
    }

    #[test]
    fn what_is_missing_is_said_before_anything_runs() {
        let temp = Temp::new("missing");
        let places = installed(&temp);
        let programs = FakePrograms::default();
        let run_key = FakeRunKey::default();

        let no_node = WebPlaces { npx: None, ..places.clone() };
        let e = connect_web(&no_node, &programs, &run_key).unwrap_err();
        assert!(format!("{e:#}").contains("https://nodejs.org"), "{e:#}");

        let no_worker = WebPlaces { worker_dir: None, ..places.clone() };
        let e = connect_web(&no_worker, &programs, &run_key).unwrap_err();
        assert!(format!("{e:#}").contains("relay"), "{e:#}");

        let no_relay = WebPlaces { relay_exe: temp.0.join("nowhere").join("prestissimo-relay.exe"), ..places.clone() };
        let e = connect_web(&no_relay, &programs, &run_key).unwrap_err();
        assert!(format!("{e:#}").contains("prestissimo-relay.exe is not next to prestissimo.exe"), "{e:#}");
        assert!(programs.calls.borrow().is_empty(), "nothing was run");
    }

    #[test]
    fn a_link_that_is_slow_to_come_up_is_checked_ten_times_then_reported() {
        let temp = Temp::new("slow");
        let places = installed(&temp);
        install_packages(places.worker_dir.as_ref().unwrap());
        let programs = FakePrograms { unlinked_checks: Cell::new(100), ..FakePrograms::default() };
        let out = connect_web(&places, &programs, &FakeRunKey::default()).unwrap();
        assert_eq!(programs.lines().iter().filter(|l| l.ends_with("status")).count(), LINK_CHECKS);
        assert_eq!(programs.pauses.get(), LINK_CHECKS - 1);
        assert!(out.contains("not linked to it yet") && out.contains("relay.log"), "{out}");
        assert!(out.contains("Approval code:"), "the code is shown all the same");

        let programs = FakePrograms { unlinked_checks: Cell::new(2), ..FakePrograms::default() };
        let out = connect_web(&places, &programs, &FakeRunKey::default()).unwrap();
        assert_eq!(programs.pauses.get(), 2);
        assert!(out.contains("linked to it") && !out.contains("not linked"), "{out}");
    }

    // -- --code, --revoke, --remove, --list --------------------------------------------------------

    #[test]
    fn code_revoke_remove_and_list() {
        let temp = Temp::new("manage");
        let places = installed(&temp);
        install_packages(places.worker_dir.as_ref().unwrap());
        let run_key = FakeRunKey::default();
        let programs = FakePrograms::default();

        // Before setup.
        assert!(show_code(&places, &mut Vec::new()).is_err());
        assert!(revoke_web(&places, &programs, &mut Vec::new()).is_err());
        assert_eq!(web_status_line(&places, &programs, &run_key), "not set up: run `prestissimo connect claude-web`");

        connect_web(&places, &programs, &run_key).unwrap();
        let file = RelayFile::parse(&fs::read_to_string(&places.relay_json).unwrap()).unwrap();

        let mut out = Vec::new();
        show_code(&places, &mut out).unwrap();
        let out = text(out);
        assert!(out.contains(&grouped_code(&file.approval_code)) && out.contains(&file.mcp_url()), "{out}");
        assert!(!out.contains(&file.relay_secret));

        let line = web_status_line(&places, &programs, &run_key);
        assert_eq!(line, format!("linked: {} (2 sign-ins)", file.mcp_url()));
        let unlinked = FakePrograms { unlinked_checks: Cell::new(1), ..FakePrograms::default() };
        assert!(web_status_line(&places, &unlinked, &run_key).starts_with("set up, but this PC is not linked"));
        let down = FakePrograms { status_fails: true, ..FakePrograms::default() };
        assert!(web_status_line(&places, &down, &run_key).contains("could not be asked: could not reach the Worker"));
        let no_run = FakeRunKey::default();
        assert!(web_status_line(&places, &programs, &no_run).contains("does not start at sign-in"));

        let mut out = Vec::new();
        revoke_web(&places, &programs, &mut out).unwrap();
        assert!(text(out).contains("3 grants revoked"));
        assert!(programs.lines().last().unwrap().ends_with("prestissimo-relay.exe revoke-all"));

        let mut out = Vec::new();
        remove_web(&places, &programs, &run_key, &mut out).unwrap();
        let out = text(out);
        assert!(out.contains("3 grants revoked") && out.contains("no longer starts") && out.contains("prestissimo-relay stopped"), "{out}");
        assert!(out.contains(&format!("npx wrangler delete --name {}", file.worker)), "{out}");
        assert!(!places.relay_json.exists());
        assert!(run_key.0.borrow().is_empty());
        assert!(!programs.running.get());
        assert!(!out.contains('\u{2014}'));

        // Removing twice is fine.
        let mut out = Vec::new();
        remove_web(&places, &programs, &run_key, &mut out).unwrap();
        assert!(text(out).contains("was not set up"));
        assert_eq!(web_status_line(&places, &programs, &run_key), "not set up: run `prestissimo connect claude-web`");
    }

    #[test]
    fn a_new_approval_code_replaces_the_old_one_and_signs_everyone_out() {
        let temp = Temp::new("new-code");
        let places = installed(&temp);
        install_packages(places.worker_dir.as_ref().unwrap());
        let run_key = FakeRunKey::default();
        let programs = FakePrograms::default();
        let e = format!("{:#}", new_code_web(&places, &programs, &mut Vec::new()).unwrap_err());
        assert!(e.contains("not set up"), "{e}");
        assert!(programs.calls.borrow().is_empty(), "nothing runs before setup");
        connect_web(&places, &programs, &run_key).unwrap();
        let before = RelayFile::parse(&fs::read_to_string(&places.relay_json).unwrap()).unwrap();

        let programs = FakePrograms { running: Cell::new(true), ..FakePrograms::default() };
        let mut out = Vec::new();
        new_code_web(&places, &programs, &mut out).unwrap();
        let out = text(out);
        let after = RelayFile::parse(&fs::read_to_string(&places.relay_json).unwrap()).unwrap();
        assert!(is_approval_code(&after.approval_code), "{after:?}");
        assert_ne!(after.approval_code, before.approval_code, "a new code");
        assert_eq!(RelayFile { approval_code: before.approval_code.clone(), ..after.clone() }, before, "and nothing else changed");
        assert_eq!(
            programs.lines(),
            [
                "npx.cmd wrangler whoami".to_string(),
                format!("npx.cmd wrangler secret put APPROVAL_CODE --name {}", before.worker),
                "prestissimo-relay.exe revoke-all".into(),
            ]
        );
        assert_eq!(programs.input_for("APPROVAL_CODE"), after.approval_code, "the new code reached Wrangler on its input");
        for line in programs.lines() {
            assert!(!line.contains(&after.approval_code) && !line.contains(&after.relay_secret), "a secret on a command line: {line}");
        }
        assert!(private::is_owner_only(&places.relay_json).unwrap());
        assert!(out.contains(&format!("Approval code:  {}", grouped_code(&after.approval_code))), "{out}");
        assert!(out.contains("old one no longer works") && out.contains("3 grants revoked"), "{out}");
        assert!(!out.contains(&after.relay_secret) && !out.contains(&grouped_code(&before.approval_code)) && !out.contains('\u{2014}'), "{out}");
        let mut shown = Vec::new();
        show_code(&places, &mut shown).unwrap();
        assert!(text(shown).contains(&grouped_code(&after.approval_code)), "--code shows the new one");

        // Wrangler refuses: nothing changes, nobody is signed out, and no code is repeated.
        let refusing = FakePrograms { secret_fails: Some("APPROVAL_CODE"), ..FakePrograms::default() };
        let e = format!("{:#}", new_code_web(&places, &refusing, &mut Vec::new()).unwrap_err());
        let tried = refusing.input_for("APPROVAL_CODE");
        assert!(e.contains("did not change") && !e.contains(&tried) && !e.contains(&after.approval_code), "{e}");
        assert_eq!(RelayFile::parse(&fs::read_to_string(&places.relay_json).unwrap()).unwrap(), after, "relay.json is untouched");
        assert!(!refusing.lines().iter().any(|l| l.contains("revoke-all")), "{:?}", refusing.lines());

        // A relay.json other accounts can read: a full setup replaces both secrets instead.
        fs::remove_file(&places.relay_json).unwrap();
        fs::write(&places.relay_json, after.to_json()).unwrap();
        let readable = FakePrograms::default();
        let e = format!("{:#}", new_code_web(&places, &readable, &mut Vec::new()).unwrap_err());
        assert!(e.contains("Other accounts") && e.contains("prestissimo connect claude-web"), "{e}");
        assert!(readable.calls.borrow().is_empty());
    }

    // -- prestissimo-relay's single-instance mutex, across processes ------------------------------------

    #[cfg(windows)]
    const MUTEX_HELD: &str = "prestissimo-test-mutex-held";

    /// The other half of the test below, which runs this test binary again for this test alone:
    /// it makes the mutex named in PRESTISSIMO_TEST_MUTEX as prestissimo-relay makes its own (owned from the
    /// start), says so, and exits still holding it once its input closes. Run any other way, it
    /// does nothing.
    #[cfg(windows)]
    #[test]
    #[ignore = "a helper process of the_wait_for_the_relay_ends_when_the_mutex_owner_exits"]
    fn mutex_owner_child() {
        let Ok(name) = std::env::var("PRESTISSIMO_TEST_MUTEX") else { return };
        web_sys::testing::hold(&name);
        println!("{MUTEX_HELD}");
        io::stdout().flush().unwrap();
        let _ = io::stdin().read_to_end(&mut Vec::new());
        // Never released: Windows abandons it when the process ends, as when prestissimo-relay exits.
        std::process::exit(0);
    }

    #[cfg(windows)]
    #[test]
    fn the_wait_for_the_relay_ends_when_the_mutex_owner_exits() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};
        static N: AtomicU32 = AtomicU32::new(0);
        let name = format!("Local\\prestissimo-relay-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        assert!(!web_sys::relay_running(&name), "no mutex, no prestissimo-relay");
        assert!(web_sys::wait_relay_stopped(&name, Duration::from_secs(5)), "no mutex: nothing to wait for");

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "setup::web_tests::mutex_owner_child", "--ignored", "--nocapture", "--test-threads=1"])
            .env("PRESTISSIMO_TEST_MUTEX", &name)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut lines = io::BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(lines.any(|l| l.is_ok_and(|l| l.contains(MUTEX_HELD))), "the child made the mutex");
        assert!(web_sys::relay_running(&name), "a held mutex is a running prestissimo-relay");
        let t = Instant::now();
        assert!(!web_sys::wait_relay_stopped(&name, Duration::from_millis(200)), "it is still held");
        assert!(t.elapsed() >= Duration::from_millis(150), "the wait gave up after {:?}", t.elapsed());
        // A second handle keeps the mutex in existence after the wait, so whether the wait
        // released what it won shows.
        let observer = web_sys::testing::open(&name);

        let told = Instant::now();
        drop(child.stdin.take());
        assert!(web_sys::wait_relay_stopped(&name, Duration::from_secs(10)), "the owner exited");
        let took = told.elapsed();
        eprintln!("the wait ended {took:?} after the mutex owner was told to exit");
        assert!(took < Duration::from_secs(3), "the wait ended {took:?} after the owner was told to exit");
        assert!(child.wait().unwrap().success());
        // What the wait won, with SYNCHRONIZE access alone, it released: another thread takes it.
        let free = std::thread::spawn(move || web_sys::testing::free_now(observer)).join().unwrap();
        assert!(free, "the mutex stayed owned by the thread that waited");
        web_sys::testing::close(observer);
        assert!(!web_sys::relay_running(&name), "no prestissimo-relay once its mutex is gone");
        drop(lines);
    }

    // -- secrets and formats ---------------------------------------------------------------------

    #[test]
    fn secrets_codes_and_names_have_the_contract_formats() {
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(&[0xfb, 0xff, 0xfe]), "-__-");
        assert_eq!(grouped_code("ABCDEFGHJKMNPQRS"), "ABCD-EFGH-JKMN-PQRS");

        // Largest plausible use, many times over: 10,000 of each, well within a second or two.
        let t = Instant::now();
        let mut seen = std::collections::HashSet::new();
        let mut counts = [0usize; 32];
        for _ in 0..10_000 {
            let secret = new_relay_secret().unwrap();
            assert!(is_relay_secret(&secret), "{secret}");
            assert!(seen.insert(secret));
            let code = new_approval_code().unwrap();
            assert!(is_approval_code(&code), "{code}");
            assert!(!code.contains(['I', 'L', 'O', 'U']));
            for b in code.bytes() {
                counts[CROCKFORD.iter().position(|c| *c == b).unwrap()] += 1;
            }
            let name = new_worker_name().unwrap();
            assert!(is_worker_name(&name), "{name}");
        }
        let took = t.elapsed();
        assert!(took < Duration::from_secs(3), "10,000 secrets, codes and names took {took:?}");
        // 160,000 characters over 32 symbols: 5,000 each; a fair generator stays well within 15%.
        for (i, n) in counts.iter().enumerate() {
            assert!((4_250..=5_750).contains(n), "{} came up {n} times", CROCKFORD[i] as char);
        }
        assert!(!is_worker_name("prestissimo-relay-ABCDEF") && !is_worker_name("prestissimo-relay-abcde") && !is_worker_name("other-abcdef"));
        assert!(!is_relay_secret(&"A".repeat(42)) && !is_relay_secret(&format!("{}=", "A".repeat(42))));
        assert!(!is_approval_code("ABCDEFGHJKMNPQRI"));
    }

    #[test]
    fn the_relay_json_the_relay_reads_is_the_one_written_here() {
        // The fixture crates/mcp/src/relay/config.rs parses: the same four fields.
        let fixture = "{\n  \"url\": \"https://prestissimo-relay-abcdef.jane.workers.dev\",\n  \"relay_secret\": \
                       \"AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8\",\n  \"approval_code\": \"ABCDEFGHJKMNPQRS\",\n  \
                       \"worker\": \"prestissimo-relay-abcdef\"\n}\n";
        let file = RelayFile::parse(fixture).unwrap();
        assert_eq!(file.to_json(), fixture, "written exactly as prestissimo-relay's test reads it");
        assert_eq!(base64url(&(0u8..32).collect::<Vec<_>>()), file.relay_secret);
        assert!(!format!("{file:?}").contains(&file.relay_secret) && !format!("{file:?}").contains(&file.approval_code));
        assert_eq!(file.mcp_url(), "https://prestissimo-relay-abcdef.jane.workers.dev/mcp");
    }

    // -- Wrangler's output -----------------------------------------------------------------------

    #[test]
    fn the_worker_address_and_the_sign_in_are_read_from_wranglers_output() {
        let worker = "prestissimo-relay-abcdef";
        assert_eq!(worker_url(&deploy_output(worker), worker).as_deref(), Some("https://prestissimo-relay-abcdef.jane-doe.workers.dev"));
        assert_eq!(worker_url("https://prestissimo-relay-zzzzzz.jane.workers.dev", worker), None, "another Worker's address");
        assert_eq!(worker_url("https://dash.cloudflare.com/x", worker), None);
        assert_eq!(worker_url("  https://PRESTISSIMO-RELAY-ABCDEF.Jane.workers.dev.", worker).as_deref(), Some("https://prestissimo-relay-abcdef.jane.workers.dev"));

        // Largest plausible output: a megabyte of build log before the address, read quickly.
        let mut big = "Uploading https://example.com/asset.js ok\n".repeat(25_000);
        big.push_str(&deploy_output(worker));
        let t = Instant::now();
        assert!(worker_url(&big, worker).is_some());
        assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
        // Failure text made from the same megabyte, secrets cut out first, within the budget too.
        let t = Instant::now();
        let failure = wrangler_failure("Deploying the relay Worker prestissimo-relay-abcdef", &scrubbed(&big, &["AAAA", "BBBB"]));
        assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
        assert!(failure.len() < 2500, "only the end of a long log is repeated");
        assert!(failure.starts_with("Deploying the relay Worker prestissimo-relay-abcdef failed. Wrangler said:"), "{failure}");

        assert!(signed_in(true, "You are logged in with an OAuth Token, associated with the email x@y.z."));
        assert!(signed_in(true, "\u{1b}[32mYou are logged in with an User API Token.\u{1b}[0m"));
        assert!(!signed_in(true, "You are not authenticated. Please run `wrangler login`."));
        assert!(!signed_in(false, "You are logged in"));
        assert!(!signed_in(true, ""));
        assert!(wrangler_failure("Deploying", "You need to register a workers.dev subdomain before publishing").contains("Workers & Pages"));
        let said = scrubbed("\u{1b}[31mX [ERROR]\u{1b}[0m More than one account available\nvalue was SECRET-1 and SECRET-2", &["SECRET-1", "SECRET-2"]);
        let failure = wrangler_failure("Setting APPROVAL_CODE on the Worker prestissimo-relay-abcdef", &said);
        assert!(failure.contains("CLOUDFLARE_ACCOUNT_ID") && !failure.contains("SECRET-") && !failure.contains('\u{1b}'), "{failure}");
        assert!(wrangler_failure("Deploying", "X [ERROR] Something else").ends_with("X [ERROR] Something else"), "no hint for other failures");
    }

    #[test]
    fn the_worker_folder_is_found_installed_or_in_a_checkout_and_packages_are_installed_when_stale() {
        let temp = Temp::new("folders");
        let checkout = temp.0.join("prestissimo");
        let release = checkout.join("target").join("release");
        fs::create_dir_all(&release).unwrap();
        assert_eq!(worker_dir_near(&release), None);
        let relay = checkout.join("relay");
        fs::create_dir_all(&relay).unwrap();
        fs::write(relay.join("package.json"), "{}").unwrap();
        assert_eq!(worker_dir_near(&release), None, "a folder without a Wrangler config is not the Worker");
        fs::write(relay.join("wrangler.jsonc"), "{}").unwrap();
        assert_eq!(worker_dir_near(&release), Some(relay.clone()), "a source checkout's relay folder");
        let next_to = release.join("relay");
        fs::create_dir_all(&next_to).unwrap();
        fs::write(next_to.join("package.json"), "{}").unwrap();
        fs::write(next_to.join("wrangler.toml"), "").unwrap();
        assert_eq!(worker_dir_near(&release), Some(next_to), "the installed copy wins");

        fs::write(relay.join("package-lock.json"), "{}").unwrap();
        assert!(packages_needed(&relay), "nothing installed yet");
        install_packages(&relay);
        assert!(!packages_needed(&relay));
        fs::File::options().write(true).open(relay.join("package-lock.json")).unwrap().set_modified(SystemTime::now() + Duration::from_secs(60)).unwrap();
        assert!(packages_needed(&relay), "the lock file changed since");
        assert!(is_claude_web("claude-web") && is_claude_web("Claude.ai") && !is_claude_web("claude-code"));
    }
}
