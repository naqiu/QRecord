//! QRecord core: paths, configuration, logging and crash handling.
//! Depends on no media, UI or Windows-API crates beyond `std`.

pub mod config;
pub mod crash;
pub mod logging;
pub mod paths;
pub mod time;

pub use config::Config;
