//! `am setup` and `am connect`: first-run setup (SETUP track builds it).

/// Runs `am setup ...` or `am connect ...`; `args` are the command-line arguments after `am`.
pub fn run(args: &[String]) -> anyhow::Result<()> {
    anyhow::bail!("`am {}` is not built yet", args.first().map(String::as_str).unwrap_or(""))
}
