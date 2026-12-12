//! Prestissimo started from Explorer or a shortcut belongs in a Windows Terminal window: a
//! double-click on prestissimo.exe (or prs.exe) that lands in a bare console of its own hands the
//! start over to Windows Terminal and steps aside. Started from a shell, it runs right there.

use std::path::PathBuf;

/// Whether to hand this start over to Windows Terminal: not already inside it, started into a
/// console of its own (a double-click, not a shell), Windows Terminal is installed, and the
/// hand-over is not turned off (`PRESTISSIMO_NO_WT=1`).
pub fn should_relaunch(in_windows_terminal: bool, own_console: bool, windows_terminal_found: bool, turned_off: bool) -> bool {
    !in_windows_terminal && own_console && windows_terminal_found && !turned_off
}

/// Whether this process is the only one on its console: Explorer started it into a new console,
/// rather than a shell (which shares its console) running it.
pub fn own_console() -> bool {
    let mut ids = [0u32; 4];
    // SAFETY: the buffer is valid for its length; the call only writes process ids into it.
    let n = unsafe { windows::Win32::System::Console::GetConsoleProcessList(&mut ids) };
    n == 1
}

/// Windows Terminal's launcher (`wt.exe`, an app execution alias), when installed.
pub fn windows_terminal() -> Option<PathBuf> {
    let alias = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join(r"Microsoft\WindowsApps\wt.exe"));
    if let Some(p) = alias.filter(|p| p.exists()) {
        return Some(p);
    }
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join("wt.exe"))
        .find(|p| p.is_file())
}

/// Hands this start over to a new Windows Terminal window when [`should_relaunch`] says so.
/// True when Windows Terminal took over (the caller then exits).
pub fn hand_over_to_windows_terminal(args: &[String]) -> bool {
    let in_wt = std::env::var_os("WT_SESSION").is_some();
    let turned_off = std::env::var_os("PRESTISSIMO_NO_WT").is_some_and(|v| v == "1");
    let wt = if in_wt || turned_off { None } else { windows_terminal() };
    if !should_relaunch(in_wt, own_console(), wt.is_some(), turned_off) {
        return false;
    }
    let (Some(wt), Ok(exe)) = (wt, std::env::current_exe()) else { return false };
    std::process::Command::new(wt)
        .args(["-w", "new", "--title", "Prestissimo"])
        .arg(exe)
        .args(args)
        .spawn()
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::should_relaunch;

    #[test]
    fn only_a_double_click_outside_windows_terminal_is_handed_over() {
        // A double-click into a bare console, Windows Terminal installed: hand over.
        assert!(should_relaunch(false, true, true, false));
        // Already in Windows Terminal (its own tab, or Windows hands consoles to it by default).
        assert!(!should_relaunch(true, true, true, false));
        // Typed in a shell: the shell shares the console, so it runs right there.
        assert!(!should_relaunch(false, false, true, false));
        // No Windows Terminal: runs in the console it has.
        assert!(!should_relaunch(false, true, false, false));
        // Turned off with PRESTISSIMO_NO_WT=1.
        assert!(!should_relaunch(false, true, true, true));
    }
}
