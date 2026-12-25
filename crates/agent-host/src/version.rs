//! Agent build identity.
//!
//! ## Invariants
//! - Machine-readable version fields retain plain SemVer.

/// UTC timestamp embedded at build time.
pub const BUILT_AT: &str = env!("RUNVIL_BUILT_AT");

/// Version displayed in CLI and MCP discovery.
pub const DISPLAY_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("RUNVIL_BUILT_AT"),
    ")"
);
