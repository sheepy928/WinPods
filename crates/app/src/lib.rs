//! Application services for WinPods.exe and winpods-cli.exe (workstream: app).
//! CONTRACT: the public items are used by both binaries; keep signatures.

pub mod autostart;
pub mod config;
pub mod install;
pub mod logging;
pub mod paths;
pub mod schedule;
pub mod single_instance;
pub mod update_key;
pub mod updater;

mod win;

#[cfg(test)]
mod test_support;

pub use config::Config;
