//! The project-agnostic loader runtime substrate. Today: the shared HTTP client
//! (`net`). The FHS-entry / component-mount / splash machinery is extracted here
//! incrementally; the consuming launcher re-exports these modules so its lifecycle
//! orchestration keeps driving them.
pub mod net;
