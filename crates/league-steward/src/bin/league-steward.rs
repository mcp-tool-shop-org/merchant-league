//! Thin binary wrapper for the `league-steward` production Game Mode daemon.
//!
//! All CLI parsing, security guards, and daemon orchestration live in
//! [`league_steward::daemon`] so `cargo llvm-cov` measures every branch cleanly.

use std::process::ExitCode;

fn main() -> ExitCode {
    league_steward::daemon::run_cli_main()
}
