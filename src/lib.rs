//! A small, synchronous entrypoint for Clamp applications.
//!
//! ```
//! use rustclamp::prelude::*;
//!
//! let answer = Clamp::run(|| 42);
//! assert_eq!(answer, 42);
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

#[cfg(feature = "broadcast")]
pub mod broadcast;
#[cfg(feature = "build")]
pub mod build;
#[cfg(feature = "cache")]
pub mod cache;
#[cfg(feature = "cli")]
pub mod cli;
#[cfg(feature = "config")]
pub mod config;
#[cfg(feature = "crypto")]
pub mod crypto;
#[cfg(feature = "db-core")]
pub mod db;
#[cfg(all(
    feature = "db-core",
    not(any(feature = "sqlite", feature = "postgres"))
))]
compile_error!("`db-core` has no engine: add `sqlite` (or `db`) or `postgres`");
#[cfg(all(test, feature = "db-core", not(feature = "sqlite")))]
compile_error!("rustclamp's own tests open SQLite in memory: add the `sqlite` feature");
pub mod error;
#[cfg(feature = "events")]
pub mod events;
#[cfg(feature = "log")]
pub mod log;
#[cfg(feature = "mail")]
pub mod mail;
#[cfg(feature = "metrics")]
pub mod metrics;
#[cfg(feature = "queue")]
pub mod queue;
#[cfg(feature = "redis")]
pub mod redis;
#[cfg(feature = "schedule")]
pub mod schedule;
#[cfg(feature = "storage")]
pub mod storage;
#[cfg(feature = "time")]
pub mod time;
#[cfg(feature = "uuid")]
pub mod uuid;
#[cfg(feature = "web")]
pub mod web;

/// Entrypoints for running a Clamp application.
///
/// The closure entrypoint has no application state or required runtime.
pub struct Clamp;

impl Clamp {
    /// Calls `run` once on the current thread and returns its result unchanged.
    ///
    /// The closure may borrow local data or consume owned captures; it need not
    /// be `Send` or `'static`. Errors are ordinary return values. Panics propagate
    /// according to the application's panic strategy, just as a direct call does.
    ///
    /// This entrypoint adds no allocation, background work, composition, or
    /// lifecycle handling. Returning a future does not poll or execute it.
    #[inline]
    pub fn run<F, R>(run: F) -> R
    where
        F: FnOnce() -> R,
    {
        run()
    }
}

/// The small set of imports needed by a basic Clamp application.
pub mod prelude {
    pub use crate::Clamp;
}
