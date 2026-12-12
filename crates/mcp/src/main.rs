//! prestissimo-mcp: the prestissimo MCP server. AI clients (Claude Code, Codex, Claude Desktop) start it and
//! talk MCP over its stdin and stdout; it drives the prestissimo player over the player's control pipe
//! (starting `prestissimo --headless` when no player runs) and searches the local library and the Apple
//! Music catalogue itself. See README.md for the tools and how to register it.
//!
//! Startup does nothing but the handshake: the player, the library and Apple Music are reached
//! only when a tool needs them. stdout carries MCP only; nothing else is ever printed there.

use prestissimo_mcp::server::AmServer;
use rmcp::ServiceExt;
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    // Two workers serve the protocol; every tool runs on a blocking thread of its own.
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let result = runtime.block_on(serve());
    // A tool stuck on a pipe or the network must not keep the process alive after the client left.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

async fn serve() -> anyhow::Result<()> {
    let service = AmServer::real().serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
