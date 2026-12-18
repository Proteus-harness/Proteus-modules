//! Shared wiring for independently linked implementations. Wire, authority and
//! callbacks remain owned by the pinned Core SDK; this crate selects no modules.
mod exports;
mod process_memory;
mod registry;

pub use exports::ModuleExport;
pub use process_memory::initialize as initialize_process;
pub use proteus_contracts as contracts;

use anyhow::{Result, bail};
use proteus_contracts::{
    contracts::ProcessComponentExportInitialize, domain::ModuleConfigSchema,
    process_module::ModuleRegistry,
};

/// One package admits only its declared exports. A `*` module id permits
/// caller-defined identities within that slot (for configured model aliases).
pub fn main(
    name: &str,
    version: &str,
    exports: &str,
    register: impl Fn(&mut dyn ModuleRegistry, &ProcessComponentExportInitialize) -> Result<()>,
    schema: impl Fn(&ProcessComponentExportInitialize) -> Option<ModuleConfigSchema>,
) {
    main_with_export(name, version, exports, |binding| {
        Ok(Box::new(
            ModuleExport::register(binding, &register, &schema)?.into_stock(),
        ))
    });
}

/// Declare a package whose registration and schema do not depend on its binding.
/// Custom or binding-dependent packages keep using `main` or `main_with_export`.
#[macro_export]
macro_rules! static_registry_main {
    ($register:path $(, $schema:path)? $(,)?) => {
        fn main() {
            $crate::main(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
                include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/exports.json")),
                |registry, _| Ok($register(registry)?),
                |_| Some($crate::static_registry_main!(@schema $($schema)?)),
            );
        }
    };
    (@schema $schema:path) => { $schema() };
    (@schema) => { Default::default() };
}

/// Run a typed SDK export with the same package CLI and export allowlist as
/// registry-backed implementations.
pub fn main_with_export(
    name: &str,
    version: &str,
    exports: &str,
    load: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn proteus_module_sdk::Export>>,
) {
    initialize_process();
    let result = (|| {
        let args: Vec<_> = std::env::args_os().collect();
        if args.len() == 2 && args[1] == "--version" {
            println!("{name} {version}");
            return Ok(());
        }
        if args.len() != 1 {
            bail!("usage: {name} [--version]");
        }
        let exports: std::collections::BTreeMap<String, Vec<String>> =
            serde_json::from_str(exports)?;
        proteus_module_sdk::run(|binding| {
            if !exports
                .get(&binding.slot)
                .is_some_and(|ids| ids.iter().any(|id| id == "*" || id == &binding.module_id))
            {
                bail!(
                    "{name} has no {} module {:?}",
                    binding.slot,
                    binding.module_id
                );
            }
            load(binding)
        })
    })();
    if let Err(error) = result {
        eprintln!("{name}: {error:#}");
        std::process::exit(1);
    }
}
