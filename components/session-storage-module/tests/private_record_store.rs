//! Compile the real private adapters and their invariant tests despite the worker
//! binary disabling its test harness. Factory transport is tested separately.
#[allow(dead_code)]
#[path = "../src/record_store/mod.rs"]
mod record_store;
