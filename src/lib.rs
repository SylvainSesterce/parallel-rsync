//! Scheduling primitives used by the `prsync` binary.
//!
//! The binary handles process orchestration and signal handling; this library
//! contains the pieces that are worth testing in isolation: command-line
//! parsing, parsing of rsync's dry-run listing, greedy chunk assignment, and
//! temporary-directory management.

pub mod chunks;
pub mod cli;
pub mod listing;
pub mod logger;
pub mod rsync_args;
pub mod tempdir;
