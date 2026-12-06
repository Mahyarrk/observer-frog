//! Library root: every module is reachable for tests and for the binary.

pub mod alerts;
pub mod auth;
pub mod backup;
pub mod catalog;
pub mod config;
pub mod db;
pub mod discover;
pub mod doctor;
pub mod ingest;
pub mod install;
pub mod lan;
pub mod settings;
pub mod metrics;
pub mod notify;
pub mod pair;
pub mod poller;
#[cfg(windows)]
pub mod wizard;
pub mod portainer;
pub mod probes;
pub mod push;
pub mod runtime;
pub mod server;
pub mod silence;
pub mod state;
pub mod tail;
pub mod telegram;
pub mod telegram_api;
#[cfg(windows)]
pub mod tray;
pub mod watchdog;
