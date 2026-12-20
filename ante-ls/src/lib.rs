//! The language server's features, usable without a running server.

mod auto_import;
pub mod code_action;
pub mod completion;
pub mod definition;
/// The server's document syncing and diagnostics, not built for WebAssembly
#[cfg(not(target_family = "wasm"))]
pub mod diagnostics;
mod exports;
pub mod hover;
#[cfg(test)]
mod module_case_tests;
pub mod rename;
pub mod util;
