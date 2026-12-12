fn main() {
    proteus_module_runtime::main(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        include_str!("../exports.json"),
        |registry, _| Ok(web_fetch::register_modules(registry)?),
        |_| Some(Default::default()),
    );
}
