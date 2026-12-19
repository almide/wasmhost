<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# wasmhost

Run a WebAssembly guest from an Almide program, on
[wasmtime](https://wasmtime.dev/) 51.0.1, under limits the program sets, with
the network the program decides.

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
| `compiled_dir: Preopen?` | `none` | A directory the guest's compiled code is kept in, for the next program that runs it (below). The guest does not see it. |
| `workdir: String` | `""` | Nothing: the directory the guest starts in, an absolute guest path, where a relative path it opens is found (below). |

A directory is not a string. `preopen_read(host, guest)` and
`preopen_write(host, guest)` make a `Preopen`, and only they do: each lists
the host directory (and `preopen_write` also makes it where it already is), so
`[permissions] fs` judges it there, and refuses one outside its scope, before
any guest sees it.

A working directory is a convention of the guest's own runtime, since
WebAssembly has no process to hold one. `workdir` is told to the guest as
`PWD` in its environment, after the variables of `env`, and to a component as
`wasi:cli`'s `initial-cwd`. Almide and Go programs read `PWD`, so a relative
path they open is found there; a C, C++ or Rust program built on wasi-libc
reads neither yet and starts at `/`. It opens nothing: for the guest to reach
it, it is a directory of `dirs`. A `workdir` that is not absolute, or one
given with a `PWD` in `env` (or in a prepared guest's `GuestCall.env`), does
not start.

## What a run used

Every `GuestRun` says what the run used, measured where only wasmtime sees it:

```almide
type GuestUsage = { cpu_us: Int, memory_peak_bytes: Int, memory_limit_hit: Bool }
```

- `cpu_us`: the CPU time of the thread that ran the guest, in microseconds,
  from its instantiation to its end. Compiling and linking are before it and
  not counted, nor what the host does for the guest on other threads (a
  request `run_with` sends on, say). `run` and `invoke` run the guest on the
  calling thread; `run_with` on a thread of its own, for this. `invoke_with`
  runs it on the calling thread between the policy's answers, and counts
  only that: the policy's own time is not the guest's.
- `memory_peak_bytes`: the most linear memory the guest held at once, in
  bytes: what its memories were granted, summed, which is their peak, since a
  linear memory never shrinks. Tables, stacks and what the host holds are not
  counted.
- `memory_limit_hit`: `memory_bytes` refused a growth past it.

These are the measures, by the same definitions, of the `run` line Nautra's
audit record writes.

## A guest's network

`run` gives a guest no network: each socket, each name lookup and each
outgoing `wasi:http` request is refused (a component that imports
`wasi:http` starts, and its requests fail). `run_with` gives it the network a
`GuestPolicy` decides:

```almide
type GuestPolicy = {
  sockets: Bool,                                          // TCP and UDP at all
  lookups: Bool,                                          // name lookup at all
  socket: effect (String, String, Int) -> GuestSocket,    // each socket use
  lookup: effect (String) -> List[String]?,               // each name
  request: effect (GuestRequest) -> GuestReply,           // each outgoing wasi:http request
  sent: effect (GuestRequest, GuestSent) -> Unit,         // what became of one sent on
}
```

Each use is a question the guest waits on while `run_with` answers it with the
policy's functions, on the thread that called `run_with`, one at a time. So a
policy is ordinary Almide code: it may keep state in variables its functions
close over, write a record, look a name up itself, or run another guest. A
function that fails refuses.

- **Sockets.** With `sockets`, each use is asked of `socket` by its wasmtime
  name (`TcpConnect`, `TcpBind`, `TcpListen`, `TcpAccept`, `UdpBind`,
  `UdpSend`, `UdpReceive`), its address and its port, the bind wasmtime makes
  itself before a connect (`TcpBind` at `0.0.0.0` or `::`, port 0) included.
  The answer is `Deny`, `Allow`, or, for a bind the guest asks for,
  `BindAt(address, port)`: the bind is made there, and the guest is told the
  address it asked for. Without `sockets` nothing is asked and nothing opens.
- **Names.** With `lookups`, each name is asked of `lookup`: `none` refuses
  it, `some(addresses)` is what the guest is told, and all it is told. The
  name is never looked up behind the policy's back, so a policy that leaves
  out the addresses it refuses leaves them out for the guest. Without
  `lookups` nothing is asked and every lookup is refused.
- **Outgoing `wasi:http`.** Every request is asked of `request` as a
  `GuestRequest` (method, scheme, host, port, path, query, headers, and its
  body as far as the policy has seen it). The reply is one of:
  `Refuse`; `NameNotFound`; `Fail(message)`; `ReadBody(limit)`, which asks
  again with the body read whole (`BodyRead`) or `BodyTooLarge`;
  `Answer(GuestResponse)`, the policy's own response; or
  `Forward(GuestForward)`, which sends it on:

  ```almide
  type GuestForward = { addresses: List[String], headers: List[(String, String)], keep: Bool = false, replace: List[(Bytes, Bytes)] = [] }
  ```

  A forward goes to `addresses` in order, never to the name in the URL (used
  for TLS only: the server name and the certificate, checked against the
  Web PKI with the offer Almide's `http` client makes), with `headers` in
  place of the guest's: this is where the program puts a secret in place of
  its placeholder, decided in Almide. `replace` puts each value back as
  something else in everything the response carries, its headers and its
  body however it is cut as it arrives, before `sent` or the guest sees it.
  `keep` reads the response whole and hands it to `sent` first. `sent` is
  told what came back (`Received`, with the address it came from) or why it
  was not sent (`NotSent`).

How a run ends is the same for both: `Exited(code)` with the guest's own exit
code (a component whose `run` returns its error exits 1), `PastDeadline`,
`OutOfFuel`, or `Trapped(why)`. A guest waiting for its policy is still held
to its deadline.

## A prepared guest with a network

`invoke_with(guest, call, policy)` runs a guest `prepare` compiled and linked,
in a fresh instance from the pool, as `invoke` does, with the network a
`GuestPolicy` decides, as `run_with` gives one. The guest runs on the calling
thread, and stops at each question until the policy has answered it there:
nothing crosses a thread, so a question costs what the policy does. Its slot
is held until it ends, the time its policy takes included, and its deadline
counts that time too.

An http app runs in several instances and reads no local of `main` (E095), so
a prepared guest it invokes is found by a name: `name_guest(guest, name)`
names it, and `guest_named(name)` finds it on any thread. A name given again
moves to the new guest.

## Compiled code kept on disk

Compiling is most of a large guest's start. With `compiled_dir`, the code
wasmtime compiles a guest to is kept in that directory, and the next program
that runs the guest loads it instead. From `preopen_write` code is loaded and
kept; from `preopen_read` only loaded.

- **Its name** is the guest's kind, the SHA-256 of its bytes, and a hash of
  wasmtime's compatibility key for the engine (its full version, every
  setting that changes the code, and the machine):
  `component-<sha256>-<engine>.cwasm` or `module-<…>`. Another wasmtime or
  another setting (fuel, a deadline, a pool) finds another file.
- **What is loaded** is native code, and runs as it is, so a file is loaded
  only when it and the directory are this user's, neither is a link, neither
  can be written by the group or by others, the file ends with the sum of
  what is before it (written with it and checked before it is loaded), and
  wasmtime takes it as its own for this engine. Anything else is passed over:
  the guest is compiled, and the file replaced by one of this user's own. A
  directory just made under a umask that leaves the group in is made `0700`
  while it is still empty.
- **Runs that start together** are safe: a file is written whole under a name
  of its own (the process, the moment, a count), `0600`, and renamed into
  place, so no run loads half of one; two that compile together each write
  their own, and the last rename stands.
- Not being able to keep a file is no error. On a system without Unix owners
  and modes nothing is kept.

Within one process a guest is also compiled once and found again by its
digest, with or without `compiled_dir`.

## API

```almide
type GuestCommand = { args, env, stdin, inherit_stdin, capture, dirs, memory_bytes, fuel, timeout_ms, compiled_dir, workdir }   // above
type GuestEnd = | Exited(Int) | PastDeadline | OutOfFuel | Trapped(String)
type GuestRun = { ended: GuestEnd, stdout: Bytes, stderr: Bytes, usage: GuestUsage }
type GuestUsage = { cpu_us: Int, memory_peak_bytes: Int, memory_limit_hit: Bool }   // above
mod type Preopen

effect fn preopen_read(host: String, guest: String) -> Result[Preopen, String]
effect fn preopen_write(host: String, guest: String) -> Result[Preopen, String]
fn preopen_path(p: Preopen) -> String
fn preopen_is_readonly(p: Preopen) -> Bool

effect fn run(wasm: Bytes, c: GuestCommand) -> Result[GuestRun, String]

type GuestPolicy = { sockets, lookups, socket, lookup, request, sent }   // above
type GuestSocket = | Deny | Allow | BindAt(String, Int)
type GuestRequest = { method: String, scheme: String, host: String, port: Int, path: String, query: String, headers: List[(String, String)], body: GuestBody }
type GuestBody = | BodyNotRead | BodyRead(Bytes) | BodyTooLarge
type GuestReply = | Refuse | NameNotFound | Fail(String) | ReadBody(Int) | Forward(GuestForward) | Answer(GuestResponse)
type GuestForward = { addresses: List[String], headers: List[(String, String)], keep: Bool = false, replace: List[(Bytes, Bytes)] = [] }
type GuestResponse = { status: Int, headers: List[(String, String)], body: Bytes }
type GuestSent = | Received(GuestReceived) | NotSent(String)
type GuestReceived = { address: String, status: Int, headers: List[(String, String)], body: Bytes? }

effect fn run_with(wasm: Bytes, c: GuestCommand, policy: GuestPolicy) -> Result[GuestRun, String]

mod type Guest
type GuestFit = | Ready(Guest) | DoesNotFit(String)
type GuestCall = { stdin: Bytes? = none, env: List[(String, String)] = [] }
type GuestInvoked = | Finished(GuestRun) | PoolFull

effect fn prepare(wasm: Bytes, c: GuestCommand, slots: Int) -> Result[GuestFit, String]
effect fn invoke(g: Guest, call: GuestCall) -> Result[GuestInvoked, String]
effect fn invoke_with(g: Guest, call: GuestCall, policy: GuestPolicy) -> Result[GuestInvoked, String]
effect fn name_guest(g: Guest, name: String) -> Unit
effect fn guest_named(name: String) -> Guest?
```

`run` and `run_with` are `ok` for every ending, a trap included. They are
`err` only when the run cannot start: bytes that are not WebAssembly or not a
WASI command, settings that are not valid (a negative limit, an environment
name with `=`, a NUL in an argument, stdin both given and inherited, two
directories at one guest path, a `workdir` that is not absolute or with a
`PWD` in `env`), or a directory that cannot be opened.

`prepare` compiles and links a guest once, for wasmtime's pooling allocator,
and `invoke` runs it in a fresh instance each time, on the calling thread,
with the stdin and the extra environment of that call, and no network. At
most `slots` run at once (`0`: as many as the pool holds); past that `invoke`
answers `PoolFull` and runs nothing. A guest the pool cannot hold (a 64-bit
memory, say) is `DoesNotFit`, and can still be run with `run`. Only `prepare`
makes a `Guest`.

## Using it

wasmhost brings native code (wasmtime, through `native/wasmhost_engine.rs`),
so a program that depends on it grants it by name, and says what wasmhost may
reach on its behalf: a guest's run (`Wasm`), the directories it is to hand a
guest or keep compiled code in (`FS.read`, and `FS.write` for
`preopen_write`, with their places), the requests a policy forwards
(`Net.fetch`; the policy gives the addresses, so no place is named), and the
program's stdout, which wasmhost flushes before a guest that shares it writes
(`IO.stdout`):

```toml
[dependencies]
wasmhost = { git = "https://github.com/almide/wasmhost", tag = "v0.1.1" }

[permissions]
allow = ["FS.read", "FS.write", "IO.stdout", "Net.fetch", "Wasm"]
fs = { read = ["guest.wasm", "data"], write = ["cache"] }
net = []
native = ["wasmhost"]

[permissions.of.wasmhost]
allow = ["FS.read", "FS.write", "IO.stdout", "Net.fetch", "Wasm"]
fs = { read = ["data", "cache"], write = ["cache"] }
net = []
```

A program that uses only `run` drops `Net.fetch` and `net`, and one that keeps
no compiled code drops `FS.write` and `cache`. CI checks a program granted
this way (`ci/consumer/`), and one that tries to make a `Preopen` or a `Guest`
itself, which the compiler refuses (`ci/forge/`).

Running a guest is the `Wasm` capability: a guest reaches what its command
and its policy open to it, so a program that runs one holds that much.
`run_with` and `invoke_with` also hold `Net.fetch`, since wasmhost sends
what the policy forwards. wasmhost's native fns declare these (`@category`),
and the declarations take effect through the review record of its native code,
`review/native.toml` (ADR-0046 D3), which every build checks against the
package: the hash of `native/**` and of `almide-native.lock`, each native
fn's declaration, each direct crate, and the one `unsafe` line, the loader of
kept code, with why it holds. The record is not signed yet, so
`--profile critical` does not admit it. The other files in `review/` are
provenance from the standard-library module this package replaces.

## Testing

```sh
for guest in fetch dial look; do
  (cd spec/guests/net && almide build --target wasm "$guest.almd" -o "$guest.wasm")
done
(cd spec/guests/cwd && almide build --target wasm here.almd -o here.wasm)
almide test --locked spec/
```

`spec/wasmhost_test.almd` runs small WASI 0.1 guests (assembled by
`spec/guests/guests.py`), checks the kept code and what a run used, and runs
`spec/guests/cwd/here.almd`, built as above, in a working directory. `spec/network_test.almd`
runs the Almide programs in `spec/guests/net/`, built to WASI 0.3 components
as above, under policies, with `run_with` and `invoke_with`, against an HTTP
server on 127.0.0.1 (`spec/guests/server.py`, which needs `python3`).
`spec/wasmhost_test.almd` also runs a prepared guest 500 times and prints
what a run took: not a benchmark, a floor far below it that catches a path a
hundred times slower than it should be.

## Layout

| | |
|---|---|
| `src/mod.almd` | the API, the checks of a command, `Preopen`, the digest, what an ending means, and how each of a guest's questions reads and is answered |
| `native/wasmhost_engine.rs` | the wasmtime calls only: engines, compiling, linking WASI and `wasi:http`, a store under its limits, a run, a run with a network taken one question at a time, the pool |
| `native/wasmhost_engine/` | included by it: `binds.rs`, `net.rs` (lookups, outgoing requests, sending), `replace.rs`, `frame.rs` (a question and its answer as bytes), `usage.rs` (what a run used), `kept.rs` and `kept_load.rs` (compiled code on disk), `tls_offer.rs` (Almide's `http` TLS offer, copied) |
| `spec/` | the tests above |
| `review/` | `native.toml`, the review record; the rest is provenance from almide/almide's `docs/wasmhost-package/` |
| `ci/` | a program granted as above, and one that tries to forge a `Preopen` and a `Guest` |

The Almide side is 642 lines (`src/mod.almd`); the Rust side is 1,183
(`native/wasmhost_engine.rs`) and 1,694 included from
`native/wasmhost_engine/` (236 of them `tls_offer.rs`), with eight entry
points (`run`, `start_with`, `step`, `prepare`, `invoke`, `invoke_with`,
`name`, `named`) taking flat lists, numbers and bytes, and answering one byte
frame that `src/mod.almd` reads. Nothing calls back into Almide: `run_with`
and `invoke_with` take each question with `step` and hand its answer to the
next. The Rust holds one `unsafe` line, `kept_load.rs`.

## License

MIT or Apache-2.0, at your option: [LICENSE-MIT](LICENSE-MIT),
[LICENSE-APACHE](LICENSE-APACHE).
