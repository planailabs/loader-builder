//! The project-agnostic loader runtime: the shared HTTP client (`net`) + the
//! FHS-entry / component-mount / pool-discovery / cache+lock substrate (`runtime`,
//! re-exported at the crate root). The launch-time progress UI lives in `loader-splash`
//! and is re-exported through `runtime` (with a thin `show_splash` wrapper). The
//! consuming launcher re-exports these (`pub(crate) use loader_core::*`) so its
//! lifecycle state machine drives them.
pub mod net;
mod runtime;
pub use runtime::*;
/// Brand-parameterized lifecycle locales (`{$brand}` filled from the project's name).
pub mod i18n;
/// The crash-safe self-updater: manifest diff + download (`update`) and the
/// power-loss-safe apply onto the drive (`apply`).
pub mod apply;
pub mod update;
/// The run lifecycle: the Phase state machine + the `Project` trait the consumer's
/// launcher implements (mounts, session, splash text).
pub mod lifecycle;
/// The process sidecar: the registry of processes the loader launched, so teardown
/// reaps a known, labelled set rather than inferring it from `/proc` alone.
pub mod proc;
/// Teardown as a tiny sidecar state machine: stop the session, reap the process
/// tree, then drive each component mount through its own unmount state machine.
pub mod teardown;
