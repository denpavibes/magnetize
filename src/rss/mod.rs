//! Optional authenticated RSS 2.0 magnet feed.
//!
//! Pure-Rust counterpart of the bot's `/feed` command: HMAC-SHA256 token
//! derivation/verification ([`auth`]), a dependency-free RSS 2.0 renderer
//! ([`xml`]), and a minimal `axum` HTTP server ([`server`]). Runtime wiring
//! (bind + graceful shutdown in `main`) lands in Phase 12.

pub mod auth;
pub mod server;
pub mod xml;
