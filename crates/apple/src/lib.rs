//! Apple Music over HTTP for amtui: authentication (user token, cached developer token), the
//! catalogue and library APIs, lyrics, and the web player's stream source and license endpoint.
//! Tokens are never printed, logged or written anywhere but the token cache.

mod client;
pub mod models;

pub use client::*;
pub use models::*;
