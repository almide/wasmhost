<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# wasmhost

Run a WebAssembly guest from an Almide program, on
[wasmtime](https://wasmtime.dev/) 51.0.1, under limits the program sets, with
the network the program decides.

A guest is a WASI command: a core module that exports `_start` (WASI 0.1),
or a component that exports `wasi:cli/run` (WASI 0.2 or 0.3). A `wasi:http`
handler component is served one request at a time, the request handed in by
the program's own server (below). wasmhost is for the native target only.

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
  not counted, nor what the host does for the guest on other threads. `run`
  and `invoke` run the guest on one thread, the calling one unless an `invoke`
  waited for its turn. `run_with`, `invoke_with`
  and `handle` run it on the calling thread between the policy's answers,
  and count only that: the policy's own time is not the guest's. `run` and
  `run_with` drive the guest's sockets and timers on that thread too, with
  no thread of their own, so a request `run_with` sends on is counted; for
  `invoke_with` and `handle` that is done on the runtime's threads, and is
  not.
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
  A WASI 0.2 guest's connect asks both before its start returns, so a refusal
  is the connect's first answer: wasi-libc takes a connect that is not done
  at once as one in progress, and would otherwise read a refusal that came
  later as a connection made.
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

## A run whose questions the program takes itself

`run_with` and `invoke_with` answer each question with a `GuestPolicy`'s
functions. A program can take the questions as data instead, and answer them
in a loop of its own: `start_with(wasm, c, sockets, lookups)` starts a guest as
`run_with` does, `invoke_stepped(guest, call, sockets, lookups)` a prepared
one as `invoke_with` does, and `step(run, answer)` runs it on, on the calling
thread, to its next question (`Asks`) or its end (`Ends`). The answer to each
question is given with the next `step`; the first `step` is given `none`.

What the program learns from one question to the next is then the loop's own
variables. A policy's functions are closures, and a closure that keeps state
closes over a `var`: an http server's handler may reach no such `var` (Almide's
E008), so a program that runs guests from its handlers steps them.

```almide
let run = wasmhost.start_with(wasm, command, true, true)!
var next = wasmhost.step(run, none)!
var going = true
while going {
  match next {
    Ends(_) => { going = false },
    Asks(q) => {
      let answer = match q {
        AskSocket(_, _, _) => SocketIs(Deny),
        AskLookup(_) => LookupIs(none),
        AskRequest(_) => RequestIs(Refuse),
        TellSent(_, _) => Noted,
      }
      next = wasmhost.step(run, some(answer))!
    },
  }
}
```

## Serving a wasi:http handler

The program's own server takes the connection and reads the request (Almide's
`http.serve_keep_alive`, say); wasmhost runs the handler for it.

```almide
let POLICY = wasmhost.GuestPolicy { ... }   // a top-level let: an app reads no local of main (E095)

effect fn app(req: HttpRequest) -> HttpResponse = match wasmhost.handler_named("web")! {
  some(h) => {
    let request = wasmhost.HandlerRequest { method: http.method(req), target: http.path(req), headers: http.headers(req), body: http.body_bytes(req) }
    match wasmhost.handle(h, request, POLICY)! {
      Responded(served) => http.response(served.response.status, served.response.body),
      NoResponse(run) => http.response(502, "the handler gave no response"),
      HandlerBusy => http.response(503, "busy"),
    }
  },
  none => http.response(503, "not ready"),
}

effect fn main() -> Unit = {
  let h = wasmhost.prepare_handler(fs.read_bytes("web.wasm")!, wasmhost.GuestCommand { timeout_ms: 5000 }, 64, true)!
  wasmhost.name_handler(h, "web")!
  http.serve_keep_alive(8080, (req) => app(req)!, { ...http.serve_limits(), host: "127.0.0.1" }, 5000)!
}
```

- `prepare_handler(wasm, command, slots, reuse)` compiles and links a
  component that exports `wasi:http/handler` (WASI 0.3) or
  `wasi:http/incoming-handler` (0.2) once, from the pool when it fits one and
  instance by instance when it does not. At most `slots` requests are in it
  at once (`0`: as many as the pool holds); past that `handle` answers
  `HandlerBusy`. Its command is a guest's: arguments, environment,
  directories, limits, kept code; a handler has no stdin.
- `handle(handler, request, policy)` runs one request on the calling thread
  and reads the response whole. Each question the handler's network asks
  (its own outgoing requests, sockets, names) is answered by `policy` there,
  as for `invoke_with`. The command's deadline, fuel and memory ceiling hold
  for each request. The answer is `Responded(GuestServed)` (the response,
  what the guest wrote when the command captured it, what the request used),
  `NoResponse(GuestRun)` when the run ended without one (a trap, its deadline,
  its fuel), or `HandlerBusy`.
- The request's URL is `http://` and its authority: `HandlerRequest.authority`
  when given, else its `Host` header, else `localhost`; a `Host` header is
  added when there is none.
- **Instances.** Without `reuse`, every request has a fresh instance. With
  it, an instance of a 0.3 handler serves one request after another, as
  `wasmtime serve`'s do, one request at a time: what a request leaves in it
  the next one sees, and each request's questions are asked of that request's
  policy. An instance whose request did not end with a whole response is
  dropped. A 0.2 handler, and one whose command captures its output, always
  has a fresh instance.
- `handle_stepped(handler, request, sockets, lookups)` hands a request in
  as `handle` does, and `step_handler` brings each question its network asks
  to the program's own loop, as `invoke_stepped` and `step` do for a prepared
  guest: an http server's handler can keep no `var` across a policy's
  functions (E008), and a loop's variables are its own. The last step is
  `HandlerEnds` with what `handle` would have answered.
- `stop_handler(handler)` stops it: a later `handle` is `err`, and requests
  already in it end as they would have.
- The response's headers are the handler's, and the program decides what it
  passes on. Almide's `http` writes `Content-Type` from the body's type
  only, so the handler's own reaches a caller through `http.typed` and a
  literal type, or not at all.

An http app runs in several instances and reads no local of `main` (E095), so
a prepared guest or handler is found by a name: `name_guest(guest, name)` and
`guest_named(name)`, `name_handler(handler, name)` and `handler_named(name)`.
A name given again moves to the new one; a stopped handler loses its name.

## A wasi:http handler wasmhost serves itself

`serve_handler` serves a prepared handler on an address of this machine with
wasmhost's own server: hyper reads each request and hands it to the handler,
and an instance of a WASI 0.3 handler prepared with `reuse` takes requests
side by side (a 0.2 handler, or one prepared without `reuse`, has an
instance a request). What is the program's to decide reaches it on its own
thread, by `next_served`, and nothing else does:

```almide
effect fn main() -> Unit = {
  let h = wasmhost.prepare_handler(fs.read_bytes("web.wasm")!, wasmhost.GuestCommand { timeout_ms: 5000 }, 0, true)!
  let s = wasmhost.serve_handler(h, "127.0.0.1", 8080, { ...wasmhost.ServeRule {}, set: [("x-content-type-options", "nosniff")], stop_on_signal: true })!
  var going = true
  while going {
    match wasmhost.next_served(s)! {
      ServedAsks(q, asked) => wasmhost.answer_served_question(q, my_answer(asked))!,
      Unanswered(r, run) => wasmhost.answer_served(r, wasmhost.GuestResponse { status: 500, headers: [], body: bytes.new() })!,
      Arrived(r, head) => wasmhost.pass_served(r)!,
      ServerStopped => { going = false },
    }
  }
}
```

- `serve_handler(handler, address, port, rule)` listens on `address` and
  `port` with `net.tcp_listen` first and lets it go, so `[permissions]`
  judges the address as it judges any listen; then wasmhost listens there.
  `rule.set` is the headers set on every response the handler gives, in place
  of any of the same name; `rule.sockets` and `rule.lookups` open each
  instance's network as a `GuestPolicy`'s fields do; with
  `rule.stop_on_signal`, SIGINT and SIGTERM stop the server. A handler whose
  command captures its output is refused: a served handler writes to this
  process's stdout and stderr.
- `next_served` waits for the next of: `ServedAsks(question, asked)`, a
  question an instance's network asks, which `answer_served_question` answers
  (the questions of every request come to this one thread, one at a time, so
  what one answer learns is the loop's for the next); `Unanswered(request,
  run)`, a request the handler gave no response to (a trap, its deadline, its
  fuel) and how its run ended, which `answer_served` answers with the response
  the program chooses; `Arrived(request, head)`, with `rule.ask_each`, a
  request's method, target, headers and peer address before the handler sees
  it, which `pass_served` hands on and `answer_served` answers instead; and
  `ServerStopped`, after `stop_server` or a signal.
- A response the handler gives is sent as the handler gave it, streamed, with
  `rule.set` set on it; its request's body is streamed to the handler as it
  arrives. The request's URL is `http://`, the authority its `Host` header or
  else the address served on. The command's deadline, fuel and memory
  ceiling hold for each instance, the deadline for each request.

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

mod type GuestStepped
type GuestQuestion = | AskSocket(String, String, Int) | AskLookup(String) | AskRequest(GuestRequest) | TellSent(GuestRequest, GuestSent)
type GuestAnswer = | SocketIs(GuestSocket) | LookupIs(List[String]?) | RequestIs(GuestReply) | Noted
type GuestStep = | Asks(GuestQuestion) | Ends(GuestInvoked)

effect fn start_with(wasm: Bytes, c: GuestCommand, sockets: Bool, lookups: Bool) -> Result[GuestStepped, String]
effect fn invoke_stepped(g: Guest, call: GuestCall, sockets: Bool, lookups: Bool) -> Result[GuestStepped, String]
effect fn step(s: GuestStepped, answer: GuestAnswer?) -> Result[GuestStep, String]

mod type Handler
type HandlerRequest = { method: String, target: String, headers: List[(String, String)] = [], body: Bytes, authority: String = "" }
type GuestServed = { response: GuestResponse, stdout: Bytes, stderr: Bytes, usage: GuestUsage }
type GuestHandled = | Responded(GuestServed) | NoResponse(GuestRun) | HandlerBusy

effect fn prepare_handler(wasm: Bytes, c: GuestCommand, slots: Int, reuse: Bool) -> Result[Handler, String]
effect fn handle(h: Handler, request: HandlerRequest, policy: GuestPolicy) -> Result[GuestHandled, String]
mod type HandlerStepped
type HandlerStep = | HandlerAsks(GuestQuestion) | HandlerEnds(GuestHandled)
effect fn handle_stepped(h: Handler, request: HandlerRequest, sockets: Bool, lookups: Bool) -> Result[HandlerStepped, String]
effect fn step_handler(s: HandlerStepped, answer: GuestAnswer?) -> Result[HandlerStep, String]
effect fn stop_handler(h: Handler) -> Unit
effect fn name_handler(h: Handler, name: String) -> Unit
effect fn handler_named(name: String) -> Handler?

mod type HandlerServer
type ServeRule = { ask_each: Bool = false, set: List[(String, String)] = [], sockets: Bool = false, lookups: Bool = false, stop_on_signal: Bool = false }
mod type ServedRequest
mod type ServedQuestion
type ServedHead = { method: String, target: String, headers: List[(String, String)], peer: String }
type ServedEvent = | Arrived(ServedRequest, ServedHead) | ServedAsks(ServedQuestion, GuestQuestion) | Unanswered(ServedRequest, GuestRun) | ServerStopped

effect fn serve_handler(h: Handler, address: String, port: Int, rule: ServeRule) -> Result[HandlerServer, String]
effect fn next_served(s: HandlerServer) -> Result[ServedEvent, String]
effect fn pass_served(r: ServedRequest) -> Unit
effect fn answer_served(r: ServedRequest, response: GuestResponse) -> Result[Unit, String]
effect fn answer_served_question(q: ServedQuestion, a: GuestAnswer) -> Unit
effect fn stop_server(s: HandlerServer) -> Unit
```

`run` and `run_with` are `ok` for every ending, a trap included. They are
`err` only when the run cannot start: bytes that are not WebAssembly or not a
WASI command, settings that are not valid (a negative limit, an environment
name with `=`, a NUL in an argument, stdin both given and inherited, two
directories at one guest path, a `workdir` that is not absolute or with a
`PWD` in `env`), or a directory that cannot be opened.

`prepare` compiles and links a guest once, for wasmtime's pooling allocator,
and `invoke` runs it in a fresh instance each time, with the stdin and the
extra environment of that call, and no network. As many runs of prepared
guests go on at once as there are cores: one that finds no turn free waits
for one, and an `invoke` that waited is run on a thread of wasmhost's own
rather than the calling one, so a server that hands each request to a thread
of its own keeps its cores on the runs. A run with no deadline holds up no
other for longer than about 10 ms. At
most `slots` run at once (`0`: as many as the pool holds); past that `invoke`
answers `PoolFull` and runs nothing. A guest the pool cannot hold (a 64-bit
memory, say) is `DoesNotFit`, and can still be run with `run`. Only `prepare`
makes a `Guest`, and only `prepare_handler` a `Handler`.

`handle` is `err` when the request cannot start: the handler was stopped, or
its method, target (a path, starting with `/`) or a header is not one.

## Using it

wasmhost brings native code (wasmtime, through `native/wasmhost_engine.rs`),
so a program that depends on it grants it by name, and says what wasmhost may
reach on its behalf: a guest's run (`Wasm`), the directories it is to hand a
guest or keep compiled code in (`FS.read`, and `FS.write` for
`preopen_write`, with their places), the requests a policy forwards
(`Net.fetch`; the policy gives the addresses, so no place is named), and the
program's stdout, which wasmhost flushes before a guest that shares it writes
(`IO.stdout`). wasmhost listens on nothing: a program that serves a handler
grants `Net.listen` to itself, for its own server.

```toml
[dependencies]
wasmhost = { git = "https://github.com/almide/wasmhost", tag = "v0.2.0" }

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
this way (`ci/consumer/`, which also serves a handler), and one that tries to
make a `Preopen`, a `Guest` or a `Handler` itself, which the compiler refuses
(`ci/forge/`).

Running a guest is the `Wasm` capability: a guest reaches what its command
and its policy open to it, so a program that runs one holds that much.
`run_with`, `invoke_with` and `handle` also hold `Net.fetch`, since wasmhost
sends what the policy forwards. wasmhost's native fns declare these
(`@category`), and the declarations take effect through the review record of its native code,
`review/native.toml` (ADR-0046 D3), which every build checks against the
package: the hash of `native/**` and of `almide-native.lock`, each native
fn's declaration, each direct crate, and the one `unsafe` line, the loader of
kept code, with why it holds. The record is not signed yet, so
`--profile critical` does not admit it. The other files in `review/` are
provenance from the standard-library module this package replaces.

## Testing

```sh
for guest in fetch dial look web; do
  (cd spec/guests/net && almide build --target wasm "$guest.almd" -o "$guest.wasm")
done
(cd spec/guests/cwd && almide build --target wasm here.almd -o here.wasm)
(cd spec/guests/rust && cargo build --release --target wasm32-wasip2 &&
  cp target/wasm32-wasip2/release/connect.wasm .)
almide test --locked spec/
```

`spec/wasmhost_test.almd` runs small WASI 0.1 guests (assembled by
`spec/guests/guests.py`), checks the kept code and what a run used, and runs
`spec/guests/cwd/here.almd`, built as above, in a working directory. `spec/network_test.almd`
runs the Almide programs in `spec/guests/net/`, built to WASI 0.3 components
as above, under policies, with `run_with` and `invoke_with`, against an HTTP
server on 127.0.0.1 (`spec/guests/server.py`, which needs `python3`), and
`spec/guests/rust/`, a Rust program built to a WASI 0.2 component (it needs
the `wasm32-wasip2` target), whose connect goes through wasi-libc.
`spec/serve_test.almd` serves `spec/guests/net/web.almd`, a `wasi:http`
handler, with `handle`. Each of the two files with a prepared guest has a
test that runs it 500 times and prints what a run took, and
`spec/wasmhost_test.almd` runs a guest 300 times each with `run` and
`run_with`: not benchmarks, floors far below them that catch a path a
hundred times slower than it should be (`almide test --show-output` prints
the times).

## Layout

| | |
|---|---|
| `src/mod.almd` | the API, the checks of a command, `Preopen`, what an ending means, and how each of a guest's questions reads and is answered |
| `native/wasmhost_engine.rs` | the wasmtime calls only: engines, compiling, linking WASI and `wasi:http`, a store under its limits, a run, a run with a network taken one question at a time, the pool, a handler's requests |
| `native/wasmhost_engine/` | included by it: `binds.rs`, `net.rs` (lookups, outgoing requests, sending), `replace.rs`, `frame.rs` (a question and its answer as bytes), `usage.rs` (what a run used), `kept.rs` and `kept_load.rs` (compiled code on disk), `tls_offer.rs` (Almide's `http` TLS offer, copied), `handler.rs` (a `wasi:http` handler, one request at a time) |
| `spec/` | the tests above |
| `review/` | `native.toml`, the review record; the rest is provenance from almide/almide's `docs/wasmhost-package/` |
| `ci/` | a program granted as above, and one that tries to forge a `Preopen`, a `Guest` and a `Handler` |

The Almide side is 785 lines (`src/mod.almd`); the Rust side is 1,291
(`native/wasmhost_engine.rs`) and 2,004 included from
`native/wasmhost_engine/` (236 of them `tls_offer.rs`), with twelve entry
points (`digest`, `run`, `start_with`, `step`, `prepare`, `invoke`,
`invoke_with`, `prepare_handler`, `handle`, `stop_handler`, `name`, `named`)
taking flat lists, numbers and bytes, and answering one byte frame that
`src/mod.almd` reads (`digest`, the SHA-256 of a guest, answers its hex).
Nothing calls back into Almide: `run_with`, `invoke_with` and `handle` take
each question with `step` and hand its answer to the next.
The Rust holds one `unsafe` line, `kept_load.rs`.

## License

MIT or Apache-2.0, at your option: [LICENSE-MIT](LICENSE-MIT),
[LICENSE-APACHE](LICENSE-APACHE).
