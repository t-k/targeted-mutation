//! Targeted mutation testing: find the wrong implementations your tests would let through.
//!
//! # This library is not a supported API
//!
//! The library target exists for the `cargo-tmt` binary and for this crate's own
//! integration tests. Its modules, types and functions are implementation details: they
//! change in any release, are hidden from the documentation, and are **exempt from the
//! crate's SemVer promise**. Do not depend on `targeted-mutation` as a library.
//!
//! The supported interfaces, which the changelog and version numbers describe, are:
//!
//! - the command line of `cargo tmt` (options, exit codes),
//! - the configuration file `tmt.toml`,
//! - the JSON, JSONL and SARIF output.

#[doc(hidden)]
pub mod baseline;
mod campaign_identity;
mod checkpoint;
#[doc(hidden)]
pub mod config;
#[doc(hidden)]
pub mod driver;
#[doc(hidden)]
pub mod explain;
mod git_index;
#[doc(hidden)]
pub mod instrument;
#[doc(hidden)]
pub mod interrupt;
mod leftovers;
mod modules;
#[doc(hidden)]
pub mod open_flags;
#[doc(hidden)]
pub mod output_fixture;
#[doc(hidden)]
pub mod plan;
mod progress;
#[doc(hidden)]
pub mod propagation;
#[doc(hidden)]
pub mod report;
mod reverts;

/// The public names of the mutations and the filter by them.
pub mod rules;
#[doc(hidden)]
pub mod scope;
#[doc(hidden)]
pub mod trace;
#[doc(hidden)]
pub mod weakened_scope;
mod witness;
mod work_lock;

/// The runtime injected into the crate under test, compiled here so that its logic can be
/// checked against the planner.
// The runtime reaches `std` through this alias (see `runtime/tmt_rt.rs`). It is declared
// unconditionally so that the tool can also be run on itself.
#[doc(hidden)]
extern crate std as __tmt_std;

#[cfg(test)]
#[path = "runtime/tmt_rt.rs"]
mod tmt_rt;

/// Source of the injected runtime module.
#[doc(hidden)]
pub const RUNTIME_SOURCE: &str = include_str!("runtime/tmt_rt.rs");
