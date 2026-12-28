//! `aas-core` — foundational, provider-agnostic layer.
//!
//! Data + filesystem logic: platform paths, account store, profile homes, sharing categories,
//! JWT claim decode, keychain service-name derivation + secure credential store, and the
//! structured usage model. Network HTTP lives in `aas-providers`; the proxy in `aas-proxy`.
//! (The one subprocess here is the macOS `security` CLI, used by `secure_store`/`keychain`.)

pub mod backoff;
mod codex_history;
pub mod codex_hooks;
pub mod execargs;
pub mod jwt;
pub mod keychain;
pub mod keyed_lock;
pub mod migrate;
pub mod model;
pub mod naming;
pub mod pick;
pub mod platform;
pub mod secure_store;
pub mod share;
#[cfg(any(windows, test))]
mod shared_file;
pub mod shell_startup;
pub mod store;
#[cfg(all(test, unix))]
#[path = "../../../tests/test_program.rs"]
mod test_program;
pub mod usage;
pub mod usage_cache;

pub use model::{AccountRecord, ProfileType, Store};

/// Serializes tests that mutate process-wide state (`AAS_CONFIG_DIR`), since Cargo runs all of a
/// crate's tests in one process across many threads.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
