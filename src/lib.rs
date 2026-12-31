#![allow(mismatched_lifetime_syntaxes)]

pub mod codegen;
mod definition_collection;
pub mod dependencies;
pub mod find_files;
pub mod lexer;
pub mod mir;
pub mod name_resolution;
pub mod parser;
pub mod type_inference;

// Util modules:
pub mod cli;
pub mod diagnostics;
pub mod files;
pub mod incremental;
mod iterator_extensions;
pub mod lazy_storage;
pub mod manifest;
pub mod paths;
pub mod project;
pub mod shared_arc;
pub mod timings;
pub mod vecmap;
