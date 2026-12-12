//! The claude.ai relay, PC side (docs/remote-mcp.md): `prestissimo-relay` keeps an outbound WebSocket to
//! the user's own Cloudflare Worker and answers the MCP messages claude.ai sends through it with
//! the same handler `prestissimo-mcp` serves over stdio.

pub mod cli;
pub mod config;
pub mod link;
pub mod log;
pub mod sys;
