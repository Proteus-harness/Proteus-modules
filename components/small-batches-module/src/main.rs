fn main() {
    proteus_module_runtime::main_with_export(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        include_str!("../exports.json"),
        small_batches::load,
    );
}
