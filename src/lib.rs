#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), warn(clippy::unwrap_used, clippy::expect_used))]

/// Command-line interface entry point and error types.
pub mod cli;
mod git;
mod history;
mod lockfile;
mod nix;
mod policy;
mod resolution;
mod shared;
mod transaction;
