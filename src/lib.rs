pub mod api;
pub mod cdp;
pub mod config;
pub mod engine;
pub mod events;
pub mod frametray;
pub mod mcp;
pub mod models;
pub mod platform;
pub mod policy;
pub mod storage;
#[cfg(feature = "tray")]
pub mod tray;

pub use config::AppConfig;
pub use engine::DeskTrayEngine;
pub use storage::Storage;
