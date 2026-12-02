//! `lego-tv`: persistent multi-title LEGO TV daemon, route playlist scheduler,
//! 3-mode (`Script` / `Agent` / `Human`) state machine, and seamless
//! HTTP/WebSocket/SSE proxy (#461).

pub mod cli;
pub mod playlist;
pub mod proxy;
pub mod runner;
pub mod server;
pub mod state;
