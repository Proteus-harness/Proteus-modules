mod config_schema;
mod dispatch;
mod registry;
mod test_storage;

fn main() {
    proteus_module_runtime::initialize_process();
    if let Err(error) = run() {
        eprintln!("proteus-reference-module: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    let args = std::env::args_os().collect::<Vec<_>>();
    if args.len() == 2 && args[1] == "--version" {
        println!("proteus-reference-module {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.len() == 1 {
        return dispatch::run();
    }
    anyhow::bail!("usage: proteus-reference-module [--version]");
}
