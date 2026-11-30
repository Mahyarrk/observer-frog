//! Library root: every module is reachable for tests and for the binary.

pub mod auth;
pub mod catalog;
pub mod config;
pub mod db;
pub mod discover;
pub mod ingest;
pub mod install;
pub mod lan;
pub mod settings;
pub mod metrics;
pub mod notify;
pub mod pair;
pub mod poller;
pub mod probes;
pub mod runtime;
pub mod server;
pub mod silence;
pub mod simplex;
pub mod simplex_route;
pub mod socks_shim;
pub mod state;
pub mod tail;
pub mod telegram;
pub mod telegram_api;
pub mod watchdog;
