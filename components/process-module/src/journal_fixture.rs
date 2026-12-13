//! Standalone process for the physical journal benchmark. Never packaged.
mod test_storage;

fn main() -> anyhow::Result<()> {
    proteus_module_sdk::run(test_storage::load)
}
