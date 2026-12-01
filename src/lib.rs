pub mod api;
mod autostart;
#[cfg(feature = "benchmarks")]
pub mod benchmarks;
pub mod catalog;
pub mod client;
pub mod daemon;
#[cfg(test)]
mod frontend_contract;
pub mod history;
pub mod hyprland;
pub mod launch;
mod metrics;
pub mod model;
mod owned_store;
mod ownership;
mod platform;
mod process;
pub mod projection;
pub mod protocol;
pub mod resources;
pub mod service;
pub mod settings;
pub mod software;
mod store_recovery;
