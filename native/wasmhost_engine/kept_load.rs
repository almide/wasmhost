// SPDX-License-Identifier: MIT OR Apache-2.0
//
// wasmhost's one `unsafe` line: loading code wasmtime compiled before, from
// a file kept.rs checked. Adapted from
// crates/almide-rt-core/src/wasmhost_code_sys.rs of almide/almide at
// 678184cf97 (#5198; the owner's ruling of 2026-12-10, carried in
// review/runtime-unsafe-allowlist.toml). `include!`d into
// wasmhost_engine.rs on Unix, where kept.rs can tell whose a file is.

#[cfg(unix)]
#[allow(unsafe_code)]
mod kept_load {
    use super::kept::Checked;
    use super::{Code, Component, Engine, Module};

    /// The code in a checked file, mapped from it. `Err` when wasmtime does
    /// not take it as its own for `engine`: it refuses another version's code
    /// and another engine's.
    ///
    /// Both functions below ask that the file be what `serialize` wrote and
    /// that nobody change it while it is mapped. A `Checked` file is this
    /// user's own, in a directory of this user's own, neither writable by
    /// anyone else, its content unchanged since kept.rs wrote it there; and
    /// it is never written in place, only replaced by a rename, which leaves
    /// a mapping of the old one as it was.
    pub fn load(engine: &Engine, code: &Checked<'_>) -> wasmtime::Result<Code> {
        // SAFETY: the file is `serialize`'s, whole, and nobody else's to
        // change, as `Checked` says (above).
        unsafe { if code.component() { Component::deserialize_file(engine, code.file()).map(Code::Component) } else { Module::deserialize_file(engine, code.file()).map(Code::Module) } }
    }
}
