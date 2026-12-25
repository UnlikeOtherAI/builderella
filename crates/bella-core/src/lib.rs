//! Builderella domain model, state machines and wire contracts.
//!
//! This crate performs no I/O. Every other crate depends on it, so its types
//! are the contract between the controller, workers, clients and the
//! dashboard. Changing a serialized shape here is a protocol change.

pub mod api;
pub mod defaults;
pub mod error;
pub mod ids;
pub mod job;
pub mod lease;
pub mod machine;
pub mod platform;
pub mod protocol;
pub mod resources;
pub mod snapshot;
pub mod store;
pub mod time;
pub mod version;

pub use error::{ApiError, ErrorCode};
pub use ids::*;
pub use time::{Clock, ManualClock, SystemClock, UnixMillis};

/// Binary version including git commit SHA on release builds (or when
/// `BELLA_BUILD_SHA` is supplied at compile time), e.g. `0.1.0+5686adc`.
pub const BUILD_VERSION: &str = env!("BELLA_BUILD_VERSION");
