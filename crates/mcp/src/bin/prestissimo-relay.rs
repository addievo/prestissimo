//! prestissimo-relay: keeps this PC linked to the user's own prestissimo relay Worker so claude.ai (web and
//! mobile) can use prestissimo's MCP tools. No console window: Windows starts it at sign-in. See
//! docs/remote-mcp.md and `prestissimo_mcp::relay`.

#![windows_subsystem = "windows"]

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    prestissimo_mcp::relay::cli::main(&args)
}
