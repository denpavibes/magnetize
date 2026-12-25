#![cfg_attr(not(test), warn(clippy::cognitive_complexity, clippy::too_many_lines))]

pub mod bot;
pub mod build_info;
pub mod config;
pub mod domain;
pub mod downloader;
pub mod error;
pub mod manager;
pub mod rss;
pub mod state;
pub mod torrent;
pub mod traits;
pub mod transmission;
