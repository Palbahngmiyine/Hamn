//! Links the C code that `build.rs` compiles and has nothing of its own:
//! `control/service/policy` declares its functions and is their only caller.
//! On macOS the same files are part of the C core instead (`Makefile`).
#![no_std]
