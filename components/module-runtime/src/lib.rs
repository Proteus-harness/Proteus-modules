//! Shared wiring for independently linked implementations. Wire, authority and
//! callbacks remain owned by the pinned Core SDK; this crate selects no modules.
// Every request builds and drops large JSON trees next to small rows that live
// for the whole chat. glibc cannot return a page while one such row remains on
// it; jemalloc keeps sizes on separate pages, and its background thread
// releases the free ones. One arena suits these mostly sequential processes.
#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
mod allocator {
    #[global_allocator]
    static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

    // jemalloc reads this C string pointer before main.
    #[allow(non_upper_case_globals)]
    #[unsafe(export_name = "_rjem_malloc_conf")]
    pub static malloc_conf: Option<&'static std::ffi::c_char> = Some(unsafe {
        &*c"narenas:1,lg_tcache_max:8,dirty_decay_ms:200,muzzy_decay_ms:0,background_thread:true"
            .as_ptr()
    });
}

mod exports;
mod registry;
mod slots;

#[doc(hidden)]
pub use slots::package_slots;

pub use exports::ModuleExport;
pub use proteus_contracts as contracts;

/// Process-wide allocator defaults where this crate installs no allocator.
/// Call in main before spawning threads.
pub fn initialize_process() {
    #[cfg(not(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")))]
    proteus_module_sdk::process_memory::initialize_history();
}

use anyhow::{Result, bail};
use proteus_contracts::{
    contracts::{ProcessComponentExportInitialize, ProcessToolInvokeInput},
    domain::{ContextBundle, ModuleConfigSchema},
    process_module::{
        ContextBuilderModuleHostMut, ContextBuilderModuleInput, ModuleRegistry, ProcessModuleResult,
    },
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
    run_registry::<{ slots::ALL }>(name, version, exports, register, schema);
}

// Private stock-package interface, not part of the process protocol or SDK.
#[doc(hidden)]
pub type NativeContextBuild = fn(
    &str,
    ContextBuilderModuleInput,
    &mut ContextBuilderModuleHostMut<'_>,
) -> ProcessModuleResult<ContextBundle>;

/// Start one stock context package with its typed implementation. Registry
/// selection, scope and contract dispatch are the same as for legacy builders.
#[doc(hidden)]
pub fn run_native_context_registry(
    name: &str,
    version: &str,
    exports: &str,
    register: impl Fn(&mut dyn ModuleRegistry, &ProcessComponentExportInitialize) -> Result<()>,
    schema: impl Fn(&ProcessComponentExportInitialize) -> Option<ModuleConfigSchema>,
    build: NativeContextBuild,
) {
    run_registry_with::<{ slots::CONTEXT }>(name, version, exports, register, schema, |module| {
        module.with_native_context(build)
    });
}

// Private opt-in for a linked tool adapter. Returning None goes through the
// original JSON contract, and the result always uses the existing decoder.
#[doc(hidden)]
pub type NativeToolInvoke = fn(&ProcessToolInvokeInput) -> Option<ProcessModuleResult<String>>;

#[doc(hidden)]
pub fn run_registry<const SLOTS: u8>(
    name: &str,
    version: &str,
    exports: &str,
    register: impl Fn(&mut dyn ModuleRegistry, &ProcessComponentExportInitialize) -> Result<()>,
    schema: impl Fn(&ProcessComponentExportInitialize) -> Option<ModuleConfigSchema>,
) {
    run_registry_with::<SLOTS>(name, version, exports, register, schema, |module| module);
}

/// Attach an in-process adapter after the unchanged registry selection.
#[doc(hidden)]
pub fn run_registry_with<const SLOTS: u8>(
    name: &str,
    version: &str,
    exports: &str,
    register: impl Fn(&mut dyn ModuleRegistry, &ProcessComponentExportInitialize) -> Result<()>,
    schema: impl Fn(&ProcessComponentExportInitialize) -> Option<ModuleConfigSchema>,
    bind: impl Fn(ModuleExport) -> ModuleExport,
) {
    main_with_export(name, version, exports, |binding| {
        let module = ModuleExport::register(binding, &register, &schema)?;
        Ok(Box::new(bind(module).into_stock::<SLOTS>()))
    });
}

/// Run a registry package. The same embedded manifest specializes the invoke
/// adapter at compile time and supplies the exact allowlist at startup.
#[macro_export]
macro_rules! registry_main {
    ($register:expr, $schema:expr $(,)?) => {{
        const EXPORTS: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/exports.json"));
        $crate::run_registry::<{ $crate::package_slots(EXPORTS) }>(
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION"),
            EXPORTS,
            $register,
            $schema,
        );
    }};
}

/// Declare a package whose registration and schema do not depend on its binding.
#[macro_export]
macro_rules! static_registry_main {
    ($register:path $(, $schema:path)? $(,)?) => {
        fn main() {
            $crate::registry_main!(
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
