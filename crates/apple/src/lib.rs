//! Apple Music over HTTP for prestissimo: authentication (user token, cached developer token), the
//! catalogue and library APIs, lyrics, and the web player's stream source and license endpoint.
//! Tokens are never printed, logged or written anywhere but the token cache.

mod api;
mod artists;
pub mod browse;
mod client;
pub mod models;
mod pages;
pub mod pins;
pub mod radio;
mod requests;
pub mod search;
mod shelves;
mod ttml;
mod wire;

#[cfg(test)]
mod browse_tests;
#[cfg(test)]
mod radio_tests;
#[cfg(test)]
mod tests;

pub use api::artwork_url;
pub use client::*;
pub use models::*;
pub use ttml::parse_ttml;
