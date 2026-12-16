<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# wasmhost

Run a WebAssembly guest from an Almide program, on
[wasmtime](https://wasmtime.dev/) 51.0.1, under limits the program sets.

A guest is a WASI command: a core module that exports `_start` (WASI 0.1),
or a component that exports `wasi:cli/run` (WASI 0.2 or 0.3). Version 0.1 is
for the native target only.

```almide
import wasmhost

effect fn main() -> Unit = {
  let wasm = fs.read_bytes("guest.wasm")!
  let data = wasmhost.preopen_read("./data", "/data")!
  let run = wasmhost.run(wasm, wasmhost.GuestCommand { args: ["guest"], dirs: [data], capture: 65536, timeout_ms: 5000 })!
  match run.ended {
    Exited(code) => println("exit ${int.to_string(code)}: ${bytes.to_string(run.stdout) ?? ""}"),
    PastDeadline => println("stopped at its deadline"),
    OutOfFuel => println("stopped: its fuel is used up"),
    Trapped(why) => println("trapped: ${why}"),
  }
}
```

## What a guest is given

A guest's settings are one record, `GuestCommand`. Each field opens one thing,
and a field left at its default opens nothing: a guest given only its bytes
runs with no arguments, no environment, a closed stdin, no directory, no
network and no limit.

| Field | Default | What it opens |
|---|---|---|
| `args: List[String]` | `[]` | The guest's arguments; `args[0]` is its own name. |
| `env: List[(String, String)]` | `[]` | Environment variables, these and no others. |
| `stdin: Bytes?` | `none` | Bytes the guest reads on stdin. |
| `inherit_stdin: Bool` | `false` | This process's own stdin (not with `stdin`). |
| `capture: Int` | `0` | `0`: the guest writes to this process's stdout and stderr. Above 0: each is kept, up to that many bytes, and returned in `GuestRun`. |
| `dirs: List[Preopen]` | `[]` | Directories of this machine, each at its guest path, read-only or read-write as the `Preopen` was made. |
| `memory_bytes: Int` | `0` | `0`: no ceiling. Otherwise the guest's memory cannot grow past it. |
| `fuel: Int` | `0` | `0`: no ceiling. Otherwise the guest stops (`OutOfFuel`) when it has used this much. |
| `timeout_ms: Int` | `0` | `0`: no ceiling. Otherwise the guest stops (`PastDeadline`) after this long. |

A guest has no network in this version: no socket, no name lookup, and no
`wasi:http` (a component that imports it does not start).

A directory is not a string. `preopen_read(host, guest)` and
`preopen_write(host, guest)` make a `Preopen`, and only they do: each lists
the host directory (and `preopen_write` also makes it where it already is), so
`[permissions] fs` judges it there, and refuses one outside its scope, before
any guest sees it.

## API

```almide
type GuestCommand = { args, env, stdin, inherit_stdin, capture, dirs, memory_bytes, fuel, timeout_ms }   // above
type GuestEnd = | Exited(Int) | PastDeadline | OutOfFuel | Trapped(String)
type GuestRun = { ended: GuestEnd, stdout: Bytes, stderr: Bytes }
mod type Preopen

effect fn preopen_read(host: String, guest: String) -> Result[Preopen, String]
effect fn preopen_write(host: String, guest: String) -> Result[Preopen, String]
fn preopen_path(p: Preopen) -> String
fn preopen_is_readonly(p: Preopen) -> Bool

effect fn run(wasm: Bytes, c: GuestCommand) -> Result[GuestRun, String]

mod type Guest
type GuestFit = | Ready(Guest) | DoesNotFit(String)
type GuestCall = { stdin: Bytes? = none, env: List[(String, String)] = [] }
type GuestInvoked = | Finished(GuestRun) | PoolFull

effect fn prepare(wasm: Bytes, c: GuestCommand, slots: Int) -> Result[GuestFit, String]
effect fn invoke(g: Guest, call: GuestCall) -> Result[GuestInvoked, String]
```

`run` is `ok` for every ending, a trap included. It is `err` only when the
run cannot start: bytes that are not WebAssembly or not a WASI command,
settings that are not valid (a negative limit, an environment name with `=`,
a NUL in an argument, stdin both given and inherited, two directories at one
guest path), or a directory that cannot be opened.

`prepare` compiles and links a guest once, for wasmtime's pooling allocator,
and `invoke` runs it in a fresh instance each time, on the calling thread,
with the stdin and the extra environment of that call. At most `slots` run at
once (`0`: as many as the pool holds); past that `invoke` answers `PoolFull`
and runs nothing. A guest the pool cannot hold (a 64-bit memory, say) is
`DoesNotFit`, and can still be run with `run`. Only `prepare` makes a `Guest`.

A guest is compiled once per process and found again by the SHA-256 of its
bytes. Compiled code is not kept on disk in this version.

## Using it

wasmhost brings native code (wasmtime, through `native/wasmhost_engine.rs`),
so a program that depends on it grants it by name, and says what wasmhost may
reach on its behalf: the directories it is to hand a guest (`FS.read`, and
`FS.write` for `preopen_write`, with their places), and the program's stdout,
which wasmhost flushes before a guest that shares it writes (`IO.stdout`):

```toml
[dependencies]
wasmhost = { git = "https://github.com/almide/wasmhost", tag = "v0.1.0" }

[permissions]
allow = ["FS.read", "IO.stdout"]
fs = { read = ["guest.wasm", "data"] }
native = ["wasmhost"]

[permissions.of.wasmhost]
allow = ["FS.read", "IO.stdout"]
fs = { read = ["data"] }
```

CI checks a program granted this way (`ci/consumer/`), and one that tries to
make a `Preopen` or a `Guest` itself, which the compiler refuses
(`ci/forge/`).

Running a guest is the `Wasm` capability: a guest reaches what its command
opens to it, so a program that runs one holds that much. The Almide release
this version is built with (0.72.0-rc1) lets only the standard library
declare a function's capability (`@category`), so wasmhost 0.1 cannot declare
`Wasm` on its functions yet; the `native` grant above is what admits it.

A signed review record of the native code (`review/native.toml`) comes in a
later version, once an Almide release holds packages to review records. The
files in `review/` now are provenance from the standard-library module this
package replaces.

## Layout

| | |
|---|---|
| `src/mod.almd` | the API, the checks of a command, `Preopen`, the digest, what an ending means |
| `native/wasmhost_engine.rs` | the wasmtime calls only: engines, compiling, linking WASI, a store under its limits, a run, the pool |
| `spec/wasmhost_test.almd` | runs small WASI guests (assembled by `spec/guests/guests.py`) |
| `review/` | provenance from almide/almide's `docs/wasmhost-package/` |
| `ci/` | a program granted as above, and one that tries to forge a `Preopen` and a `Guest` |

The Almide side is 295 lines (`src/mod.almd`); the Rust side is 619
(`native/wasmhost_engine.rs`), three entry points (`run`, `prepare`,
`invoke`) taking flat lists, numbers and bytes, and answering one byte frame
that `src/mod.almd` reads. The Rust holds no `unsafe` code.

## License

MIT or Apache-2.0, at your option: [LICENSE-MIT](LICENSE-MIT),
[LICENSE-APACHE](LICENSE-APACHE).
