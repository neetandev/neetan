//! Passes the settings of the browser build to the Emscripten linker.

/// The settings of the Emscripten linker. The main thread gets an 8 MiB stack. The heap grows on
/// demand. The output is a JavaScript module that exports one function.
const LINKER_SETTINGS: [&str; 6] = [
    "STACK_SIZE=8388608",
    "ALLOW_MEMORY_GROWTH=1",
    "MODULARIZE=1",
    "EXPORT_ES6=1",
    "ENVIRONMENT=web",
    "EXPORTED_RUNTIME_METHODS=ccall,FS,HEAPU8",
];

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|system| system == "emscripten") {
        for setting in LINKER_SETTINGS {
            println!("cargo::rustc-link-arg-bins=-s{setting}");
        }
    }
}
