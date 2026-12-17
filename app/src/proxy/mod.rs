// app/src/proxy/mod.rs
//
// Generic reverse proxy to Kanidm: allowlist, privilege precheck,
// forwarding, error normalization. No per-endpoint handlers by design.

pub mod allowlist;
pub mod bulk;
pub mod error_map;
pub mod forwarder;
pub mod handler;

// The integration tests drive the real testcontainer chain, so they
// only exist when that subsystem is compiled in.
#[cfg(all(test, feature = "testcontainer"))]
mod integration;

// Per-feature proxy test modules (proxy_<name>/ under tests/): build.rs
// generates one gated `mod <name>_integration;` per directory, at
// module level so the files' `super::integration` paths resolve.
include!(concat!(env!("OUT_DIR"), "/proxy_test_modules.rs"));
