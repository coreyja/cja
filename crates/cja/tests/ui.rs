//! Compile-fail tests for typed routes.
//!
//! Gated to the `testing` feature: only the `--all-features` CI lane enables
//! it, and typed routes are feature-independent, so exactly one lane pays
//! the trybuild fixture-build cost (each fixture is its own crate compiling
//! cja's full dependency tree). The other nine lanes compile an empty
//! (zero-test) binary here.
#![cfg(feature = "testing")]

// The `.stderr` snapshots are blessed against the stable toolchain that
// `rust-toolchain.toml` pins. The nightly CI lanes gate
// `cargo build/test --all-targets` (only their clippy step is
// `continue-on-error`), so without this attribute the same snapshots would
// run under nightly rustc and redden every PR on diagnostic drift.
#[rustversion::attr(not(stable), ignore)]
#[test]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/fail/*.rs");
}
