// SPDX-License-Identifier: MIT OR Apache-2.0
//
// The wasmtime calls behind wasmhost. Everything that decides is Almide
// (src/mod.almd): what a guest is given, whether the settings are valid, what
// an ending means, and every question a guest's network asks. This file only
// sets up wasmtime from settings already decided, runs the guest, carries its
// questions out and the program's answers in, and says how it ended; and it
// computes the SHA-256 a compiled guest is found again by (`digest`), which
// src/mod.almd passes back to it.
//
// Adapted from crates/almide-rt-core/src/wasmhost_core.rs and the files it
// includes, of almide/almide at 678184cf97 (the branch
// archive/wasmhost-in-stdlib), without its served component, which
// handler.rs serves anew: one request at a time, handed in by the program's
// own server. The files in wasmhost_engine/ are `include!`d into this
// module, as they were into wasmhost_core.rs, and share its imports:
//
// - binds.rs     a guest's binds, made where the program says (#5197)
// - net.rs       its name lookups and outgoing wasi:http requests (#5136)
// - replace.rs   values put back as something else in a response (#5199)
// - frame.rs     a question as the program reads it, and its answer
// - kept.rs      compiled code kept on disk between programs (#5198)
// - kept_load.rs the one `unsafe` line: loading such code
// - usage.rs     what a run used: its thread's CPU time, its peak memory
// - tls_offer.rs the TLS offer of Almide's `http` client, for a request sent
// - handler.rs   a wasi:http handler, one request at a time
// - server.rs    a wasi:http handler served on an address by hyper, its
//                questions and failed requests the program's to answer
// - embed.rs     a core module whose imports the program's own native code
//                provides, run on an engine and a store made here
//
// A run with a network asks questions (a socket use, a name, an outgoing
// request, what became of one sent on); each waits until the program, on its
// own thread, takes it with `step` and gives its answer with the next
// `step`. A run start_with, invoke_with or handle starts is a future `step`
// polls on the program's thread until it asks or ends, so its questions
// cross no thread and no thread is started for it. Nothing here calls back
// into Almide.
//
// Each call answers one frame of cells (each an i64 LE length and that many
// bytes): kind, number, text, stdout, stderr. src/mod.almd reads it. A frame
// that ends a run (kinds 0 to 3) has three more, what the run used: the CPU
// time of the thread that ran the guest in microseconds, the most linear
// memory it held at once in bytes, and 1 when the memory ceiling refused a
// growth (else 0).
// kind: 0 exited (number: its code), 1 past its deadline, 2 out of fuel,
// 3 trapped (text: what the trap says), 4 not run because every instance a
// prepared guest may have is in use, 5 could not start (text: why),
// 6 prepared (number: its handle), 7 does not fit a pool (text: why),
// 8 started (number: the run's handle), 9 a question (number: its kind;
// stdout: the question, as frame.rs writes it), 10 a handler's response
// (number: its status; after what the run used, the header names, the header
// values and the body), 11 a served request's head (number: its number;
// text: the method; stdout: the target; stderr: the address it came from;
// then the header names and values), 12 a served request that ended without
// a response (number: its number; stdout: how its run ended, as a run's end
// frame), 13 a server's end.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, SyncSender};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, SizeHint};
use wasmtime::component::{Accessor, Component, HasData, Linker as ComponentLinker, Resource, ResourceTable};
use wasmtime::{Config, Engine, Error, InstancePre, Linker, Module, ResourceLimiter, Store, StoreLimits, StoreLimitsBuilder, Trap, UpdateDeadline};
use wasmtime_wasi::p1::WasiP1Ctx;
use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};
use wasmtime_wasi::sockets::{SocketAddrUse, WasiSocketsCtxView, WasiSocketsView};
use wasmtime_wasi::{FsPerms, I32Exit, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use wasmtime_wasi_http::{RequestOptions, WasiBody, WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks, WasiHttpView};

type HttpError = wasmtime_wasi_http::Error;

const EXITED: i64 = 0;
const PAST_DEADLINE: i64 = 1;
const OUT_OF_FUEL: i64 = 2;
const TRAPPED: i64 = 3;
const POOL_FULL: i64 = 4;
const NOT_STARTED: i64 = 5;
const READY: i64 = 6;
const DOES_NOT_FIT: i64 = 7;
const STARTED: i64 = 8;
const ASKED: i64 = 9;
const RESPONDED: i64 = 10;
const ARRIVED: i64 = 11;
const UNANSWERED: i64 = 12;
const SERVER_STOPPED: i64 = 13;

fn frame(kind: i64, number: i64, text: &str, out: &[u8], err: &[u8]) -> Vec<u8> {
    let mut f = Vec::new();
    for cell in [&kind.to_le_bytes()[..], &number.to_le_bytes()[..], text.as_bytes(), out, err] {
        put_cell(&mut f, cell);
    }
    f
}

fn put_cell(f: &mut Vec<u8>, cell: &[u8]) {
    f.extend_from_slice(&(cell.len() as i64).to_le_bytes());
    f.extend_from_slice(cell);
}

/// A run's end, with what it used after it.
fn ended_frame(kind: i64, number: i64, text: &str, out: &[u8], err: &[u8], used: Used) -> Vec<u8> {
    let mut f = frame(kind, number, text, out, err);
    let as_i64 = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    for n in [as_i64(used.cpu_us), as_i64(used.memory_peak_bytes as u64), i64::from(used.memory_limit_hit)] {
        put_cell(&mut f, &n.to_le_bytes());
    }
    f
}

fn not_started(why: String) -> Vec<u8> {
    frame(NOT_STARTED, 0, &why, &[], &[])
}

// ── Settings, as src/mod.almd has checked them ─────────────────────────────

struct Dir {
    host: String,
    guest: String,
    readonly: bool,
}

struct Settings {
    args: Vec<String>,
    env: Vec<(String, String)>,
    /// 0: the guest writes to this process's stdout and stderr; above 0
    /// each is kept, up to that many bytes.
    capture: usize,
    dirs: Vec<Dir>,
    /// 0 for no ceiling, as for fuel and timeout_ms.
    memory_bytes: usize,
    fuel: u64,
    timeout_ms: u64,
    /// Where the guest's compiled code is kept between programs.
    keep: Option<Keep>,
    /// The guest's working directory, as a component is told it
    /// (`initial-cwd`); empty for none. src/mod.almd puts it in PWD too.
    workdir: String,
}

/// The directory compiled code is kept in. `readonly`: code there is loaded,
/// and none is added.
struct Keep {
    dir: String,
    readonly: bool,
}

#[allow(clippy::too_many_arguments)]
fn settings_of(
    args: &[String],
    env_names: &[String],
    env_values: &[String],
    capture: i64,
    dir_hosts: &[String],
    dir_guests: &[String],
    dir_readonly: &[bool],
    memory_bytes: i64,
    fuel: i64,
    timeout_ms: i64,
    compiled_dir: &str,
    compiled_readonly: bool,
    workdir: &str,
) -> Settings {
    Settings {
        args: args.to_vec(),
        env: env_names.iter().cloned().zip(env_values.iter().cloned()).collect(),
        capture: usize::try_from(capture.max(0)).unwrap_or(usize::MAX),
        dirs: dir_hosts
            .iter()
            .zip(dir_guests)
            .zip(dir_readonly)
            .map(|((host, guest), readonly)| Dir { host: host.clone(), guest: guest.clone(), readonly: *readonly })
            .collect(),
        memory_bytes: usize::try_from(memory_bytes.max(0)).unwrap_or(usize::MAX),
        fuel: fuel.max(0).unsigned_abs(),
        timeout_ms: timeout_ms.max(0).unsigned_abs(),
        keep: (!compiled_dir.is_empty()).then(|| Keep { dir: compiled_dir.to_string(), readonly: compiled_readonly }),
        workdir: workdir.to_string(),
    }
}

enum Input {
    Closed,
    Inherited,
    Given(Vec<u8>),
}

fn input_of(stdin_mode: i64, stdin: &[u8]) -> Input {
    match stdin_mode {
        1 => Input::Inherited,
        2 => Input::Given(stdin.to_vec()),
        _ => Input::Closed,
    }
}

// ── Engines ────────────────────────────────────────────────────────────────

/// What an engine is made for: the ceilings that change what is compiled
/// (fuel, and the deadline), and whether its instances come from a pool.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Ceilings {
    fuel: bool,
    epoch: bool,
    pooled: bool,
}

impl Ceilings {
    fn of(settings: &Settings, pooled: bool) -> Ceilings {
        Ceilings { fuel: settings.fuel > 0, epoch: settings.timeout_ms > 0, pooled }
    }
}

/// The component model's async ABI is always on: a core module or a WASI 0.2
/// component ignores it, and a WASI 0.3 component cannot load without it.
fn engine_config(ceilings: Ceilings) -> Config {
    let mut config = Config::new();
    config.consume_fuel(ceilings.fuel);
    config.epoch_interruption(ceilings.epoch);
    config.wasm_component_model(true);
    config.wasm_component_model_async(true);
    config.wasm_component_model_more_async_builtins(true);
    config.concurrency_support(true);
    if ceilings.pooled {
        pool(&mut config);
    }
    config
}

/// How much of a slot's memory stays resident between runs and is reset in
/// place; above it, pages are handed back to the kernel.
const KEEP_RESIDENT: usize = 1 << 20;

/// A pool of wasmtime's default size. A 64-bit memory is not held to a slot,
/// so a guest with one does not compile for a pool.
fn pool(config: &mut Config) {
    let mut pool = wasmtime::PoolingAllocationConfig::default();
    pool.linear_memory_keep_resident(KEEP_RESIDENT);
    pool.table_keep_resident(KEEP_RESIDENT);
    pool.pagemap_scan(wasmtime::Enabled::Auto);
    config.allocation_strategy(wasmtime::InstanceAllocationStrategy::Pooling(pool));
    config.wasm_memory64(false);
}

/// How often the epoch of an engine whose runs have deadlines advances: a
/// computing guest is stopped at most this much after its deadline.
const TICK: Duration = Duration::from_millis(10);

/// Engines live as long as the process, one per setting of the ceilings.
fn shared_engine(ceilings: Ceilings) -> Result<Engine, String> {
    static ENGINES: LazyLock<Mutex<HashMap<Ceilings, Engine>>> = LazyLock::new(Default::default);
    let mut engines = held(&ENGINES);
    if let Some(engine) = engines.get(&ceilings) {
        return Ok(engine.clone());
    }
    let engine = Engine::new(&engine_config(ceilings)).map_err(|error| format!("engine setup failed: {error}"))?;
    if ceilings.epoch {
        tick(&engine);
    }
    engines.insert(ceilings, engine.clone());
    Ok(engine)
}

/// One thread that advances the engine's epoch every `TICK` for as long as
/// the engine lives.
fn tick(engine: &Engine) {
    let ticking = engine.weak();
    std::thread::spawn(move || loop {
        std::thread::sleep(TICK);
        match ticking.upgrade() {
            Some(engine) => engine.increment_epoch(),
            None => return,
        }
    });
}

fn held<T>(of: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    of.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ── Compiling ──────────────────────────────────────────────────────────────

/// What a guest is compiled to.
#[derive(Clone)]
enum Code {
    Module(Module),
    Component(Component),
}

/// Whether `bytes` is a component rather than a core module: the layer field
/// of the preamble (bytes 6 and 7) is 1 for a component.
fn is_component(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && bytes[0..4] == *b"\0asm" && bytes[6] == 1 && bytes[7] == 0
}

fn compile(engine: &Engine, bytes: &[u8]) -> Result<Code, String> {
    if is_component(bytes) {
        Component::from_binary(engine, bytes).map(Code::Component).map_err(|error| format!("not a runnable component: {error}"))
    } else {
        Module::from_binary(engine, bytes).map(Code::Module).map_err(|error| format!("not a runnable module: {error}"))
    }
}

// ── Driving a run ──────────────────────────────────────────────────────────

/// What a run's future is polled on. `Own`: a runtime of the run's own, with
/// no thread: its sockets and timers are driven while the run is polled, on
/// the thread that polls it, and between polls nothing of the run moves.
/// wasmtime-wasi's shared runtime, which `Shared` polls on, starts a worker
/// thread for each processor the first time it is entered, and wakes the
/// polling thread from one of them for each socket the guest waits on: for a
/// run that ends, that is most of what it costs to start and to wait. Runs
/// of a prepared guest, many at once, stay on the shared one.
enum Driver {
    Own(Option<tokio::runtime::Runtime>),
    Shared,
}

impl Driver {
    /// A runtime of its own, or the shared one when none can be made.
    fn own() -> Driver {
        match tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build() {
            Ok(runtime) => Driver::Own(Some(runtime)),
            Err(_) => Driver::Shared,
        }
    }

    fn block_on<F: Future>(&self, run: F) -> F::Output {
        match self {
            Driver::Own(Some(runtime)) => runtime.block_on(run),
            _ => wasmtime_wasi::runtime::in_tokio(run),
        }
    }
}

impl Drop for Driver {
    /// A task the run left behind (a read of this process's stdin a guest
    /// that ended never finished, say) is not waited for, as the shared
    /// runtime would not wait for it either.
    fn drop(&mut self) {
        if let Driver::Own(runtime) = self {
            if let Some(runtime) = runtime.take() {
                runtime.shutdown_background();
            }
        }
    }
}

/// A few kinds of guest at most are run by one process; the cache is
/// emptied before it holds more than this many.
const KEPT: usize = 32;

/// The SHA-256 of a guest's bytes, as 64 lowercase hex digits: the digest
/// its compiled code is found again by. ring's, the assembly rustls already
/// links, which uses the processor's SHA or vector instructions where it
/// has them.
pub fn digest(wasm: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, wasm).as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The guest compiled for `engine`, found again by `digest` (the SHA-256 of
/// its bytes, which src/mod.almd asks `digest` for): as this process has it,
/// as `keep` has it, or compiled now and put there.
fn compiled(ceilings: Ceilings, engine: &Engine, bytes: &[u8], digest: &str, keep: Option<&Keep>) -> Result<Code, String> {
    static CODE: LazyLock<Mutex<HashMap<(Ceilings, String), Code>>> = LazyLock::new(Default::default);
    let key = (ceilings, digest.to_string());
    if let Some(code) = held(&CODE).get(&key) {
        return Ok(code.clone());
    }
    // Compiled outside the lock: two runs that start together may both
    // compile, and the second keeps its own.
    let place = keep.and_then(|keep| kept::place(keep, engine, is_component(bytes), digest, kept::user()));
    let code = match place.as_ref().and_then(|place| place.load(engine)) {
        Some(code) => code,
        None => {
            let code = compile(engine, bytes)?;
            if let Some(place) = &place {
                place.store(&code);
            }
            code
        }
    };
    let mut cache = held(&CODE);
    if cache.len() >= KEPT {
        cache.clear();
    }
    cache.insert(key, code.clone());
    Ok(code)
}

include!("wasmhost_engine/kept.rs");
include!("wasmhost_engine/kept_load.rs");

// ── The program's side of a run ────────────────────────────────────────────

/// One question for the program, asked from the guest's side.
enum Call {
    Socket(&'static str, SocketAddr),
    Lookup(String),
    Request(Arc<Head>, Arc<Seen>),
    Sent(Arc<Head>, Arc<Seen>, Sent),
}

/// The program's answer.
enum Answer {
    Socket(SocketReply),
    Addresses(Option<Vec<IpAddr>>),
    Reply(Reply),
    Noted,
}

/// What a run sends to the thread that takes its steps: a question, with
/// where its answer goes.
enum Message {
    Ask(Call, tokio::sync::oneshot::Sender<Answer>),
    /// What a server puts to the program besides its questions (server.rs).
    Served(ServedEvent),
}

/// The guest's side of the channel to the program. Its clones share one
/// channel, which a reused instance's questions are moved to for each
/// request it serves.
#[derive(Clone)]
struct Asker(Arc<Mutex<tokio::sync::mpsc::UnboundedSender<Message>>>);

impl Asker {
    fn new(to: tokio::sync::mpsc::UnboundedSender<Message>) -> Asker {
        Asker(Arc::new(Mutex::new(to)))
    }

    /// Puts the question to the program; the answer arrives on the receiver.
    /// A question the program does not answer is refused: the sender is
    /// dropped, and every asker below takes that as a refusal.
    fn ask(&self, call: Call) -> tokio::sync::oneshot::Receiver<Answer> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = held(&self.0).send(Message::Ask(call, tx));
        rx
    }

    /// Asks what is asked from now on of the program on `to`.
    fn reroute(&self, to: tokio::sync::mpsc::UnboundedSender<Message>) {
        *held(&self.0) = to;
    }
}

/// An outgoing request as the program sees it.
struct Head {
    method: String,
    scheme: String,
    host: String,
    port: u16,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
}

/// The request's body, as far as the program has seen it.
enum Seen {
    NotRead,
    Read(Vec<u8>),
    TooLarge,
}

/// What the program decides about one outgoing request.
enum Reply {
    Refuse,
    NameNotFound,
    Fail(String),
    ReadBody(usize),
    Forward { addresses: Vec<IpAddr>, headers: Vec<(String, String)>, keep: bool, replace: Replacements },
    Answer { status: u16, headers: Vec<(String, String)>, body: Vec<u8> },
}

/// What became of a request the program sent on.
enum Sent {
    Received { address: IpAddr, status: u16, headers: Vec<(String, String)>, body: Option<Vec<u8>> },
    NotSent(String),
}

/// Addresses as the program writes them, `[` `]` around an IPv6 one
/// allowed; text that is no address is left out.
fn addresses_of(items: &[String]) -> Vec<IpAddr> {
    items.iter().filter_map(|address| address.trim_start_matches('[').trim_end_matches(']').parse().ok()).collect()
}

/// A reply as the program gives it: kind (0 refuse, 1 name not found, 2
/// fail, 3 read the body, 4 forward, 5 answer), a number (the body limit, or
/// the answer's status), a message, the addresses, the headers, keep, the
/// answer's body, and what a forward replaces in the response (cells: each
/// value, then what replaces it).
struct PolicyReply<'a> {
    kind: i64,
    number: i64,
    message: String,
    addresses: &'a [String],
    headers: Vec<(String, String)>,
    keep: bool,
    body: Vec<u8>,
    replace: &'a [u8],
}

fn reply_of(reply: PolicyReply<'_>) -> Reply {
    let PolicyReply { kind, number, message, addresses, headers, keep, body, replace } = reply;
    match kind {
        1 => Reply::NameNotFound,
        2 => Reply::Fail(message),
        3 => Reply::ReadBody(usize::try_from(number.max(0)).unwrap_or(usize::MAX)),
        4 => match Replacements::from_cells(replace) {
            Some(replace) => Reply::Forward { addresses: addresses_of(addresses), headers, keep, replace },
            None => Reply::Refuse,
        },
        5 => Reply::Answer { status: u16::try_from(number).unwrap_or(500), headers, body },
        _ => Reply::Refuse,
    }
}

// ── What a guest is given ──────────────────────────────────────────────────

struct Capture {
    out: MemoryOutputPipe,
    err: MemoryOutputPipe,
}

fn capture_of(settings: &Settings) -> Option<Capture> {
    (settings.capture > 0).then(|| Capture { out: MemoryOutputPipe::new(settings.capture), err: MemoryOutputPipe::new(settings.capture) })
}

/// The name a socket use is given to the program, as wasmtime spells it.
fn use_name(used: SocketAddrUse) -> &'static str {
    match used {
        SocketAddrUse::TcpBind => "TcpBind",
        SocketAddrUse::TcpListen => "TcpListen",
        SocketAddrUse::TcpAccept => "TcpAccept",
        SocketAddrUse::TcpConnect => "TcpConnect",
        SocketAddrUse::UdpBind => "UdpBind",
        SocketAddrUse::UdpSend => "UdpSend",
        SocketAddrUse::UdpReceive => "UdpReceive",
    }
}

/// The guest's whole view of the host, from the settings and its stdin and
/// nothing else. Sockets are opened only with `binds`, each use asked of the
/// program; name lookup only when `lookups`, each name asked of it.
fn wasi_builder(settings: &Settings, stdin: Input, capture: Option<&Capture>, binds: Option<&Arc<Binds>>, lookups: bool) -> Result<WasiCtxBuilder, String> {
    let mut wasi = WasiCtxBuilder::new();
    wasi.args(&settings.args);
    for (name, value) in &settings.env {
        wasi.env(name, value);
    }
    if !settings.workdir.is_empty() {
        wasi.initial_cwd(&settings.workdir);
    }
    match stdin {
        Input::Closed => {}
        Input::Inherited => {
            wasi.inherit_stdin();
        }
        Input::Given(bytes) => {
            wasi.stdin(MemoryInputPipe::new(bytes));
        }
    }
    match capture {
        Some(capture) => {
            wasi.stdout(capture.out.clone());
            wasi.stderr(capture.err.clone());
        }
        None => {
            wasi.inherit_stdout().inherit_stderr();
        }
    }
    for dir in &settings.dirs {
        let perms = if dir.readonly { FsPerms::ReadOnly } else { FsPerms::ReadWrite };
        wasi.preopened_dir(&dir.host, &dir.guest, perms).map_err(|error| format!("cannot open the directory {}: {error}", dir.host))?;
    }
    match binds {
        Some(binds) => {
            let binds = binds.clone();
            wasi.allow_tcp(true).allow_udp(true);
            wasi.socket_addr_check(move |addr, used| binds.check(use_name(used), addr));
        }
        None => {
            wasi.allow_tcp(false).allow_udp(false);
        }
    }
    wasi.allow_ip_name_lookup(lookups);
    Ok(wasi)
}

/// What one run of a guest is given: its view of the host and, for a
/// component, its network.
struct Given {
    wasi: WasiCtxBuilder,
    asker: Option<Asker>,
    binds: Option<Arc<Binds>>,
    lookups: Option<Asker>,
}

/// A run's view of the host and its network: `net` is the program's two
/// switches (sockets, lookups) when the run asks it questions, and the
/// guest has no network without it.
fn given(settings: &Settings, stdin: Input, capture: Option<&Capture>, net: Option<(bool, bool)>, asker: Option<Asker>) -> Result<Given, String> {
    let (sockets, lookups) = net.unwrap_or((false, false));
    let binds = asker.clone().filter(|_| sockets).map(|asker| Arc::new(Binds::new(asker)));
    let lookups = asker.clone().filter(|_| lookups);
    let wasi = wasi_builder(settings, stdin, capture, binds.as_ref(), lookups.is_some())?;
    Ok(Given { wasi, asker, binds, lookups })
}

// ── Linking ────────────────────────────────────────────────────────────────

struct ModuleCtx {
    wasi: WasiP1Ctx,
    limits: Measured,
}

struct ComponentCtx {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: Measured,
    http: WasiHttpCtx,
    outgoing: Outgoing,
    /// The guest's binds, when the program lets it have sockets.
    binds: Option<Arc<Binds>>,
    /// Who a name is asked of, when the program lets the guest look names
    /// up; without it every lookup is refused.
    lookups: Option<Asker>,
    /// The addresses each open WASI 0.2 lookup has still to hand out.
    answers: HashMap<u32, VecDeque<IpAddr>>,
}

impl WasiView for ComponentCtx {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

impl WasiHttpView for ComponentCtx {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView { ctx: &mut self.http, table: &mut self.table, hooks: &mut self.outgoing }
    }
}

include!("wasmhost_engine/binds.rs");
include!("wasmhost_engine/replace.rs");
include!("wasmhost_engine/net.rs");
include!("wasmhost_engine/frame.rs");
include!("wasmhost_engine/usage.rs");

// The HTTPS offer of Almide's `http` client, so a guest's request goes out
// with the same handshake (rustls's ring provider, X25519MLKEM768 first).
mod tls_offer {
    include!("wasmhost_engine/tls_offer.rs");
}

/// A guest linked to everything it may import, ready to be instantiated.
enum Linked {
    /// A core module: WASI preview 1, entered at `_start`.
    Module(InstancePre<ModuleCtx>),
    Component(Command),
}

/// A component's `wasi:cli/run`, through the WASI 0.3 interfaces when it
/// imports them and the 0.2 ones otherwise.
enum Command {
    P2(wasmtime_wasi::p2::bindings::CommandPre<ComponentCtx>),
    P3(wasmtime_wasi::p3::bindings::CommandPre<ComponentCtx>),
}

fn imports_p3(engine: &Engine, component: &Component) -> bool {
    component.component_type().imports(engine).any(|(name, _)| name.starts_with("wasi:") && name.contains("@0.3"))
}

/// WASI and wasi:http, with the program's lookups and binds in place of
/// wasmtime's own. A run with no network is refused each of them.
fn component_linker(engine: &Engine, p3: bool) -> Result<ComponentLinker<ComponentCtx>, String> {
    let setup = |error: Error| format!("linker setup failed: {error}");
    let mut linker: ComponentLinker<ComponentCtx> = ComponentLinker::new(engine);
    if p3 {
        wasmtime_wasi::p3::add_to_linker(&mut linker).map_err(setup)?;
        wasmtime_wasi_http::p3::add_to_linker(&mut linker).map_err(setup)?;
    } else {
        wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(setup)?;
        wasmtime_wasi_http::p2::add_only_http_to_linker_async(&mut linker).map_err(setup)?;
    }
    guard_lookups(&mut linker, p3).map_err(setup)?;
    guard_binds(&mut linker, p3).map_err(setup)?;
    Ok(linker)
}

fn link_guest(engine: &Engine, code: &Code) -> Result<Linked, String> {
    let cannot = |error: Error| format!("cannot instantiate: {error:#}");
    match code {
        Code::Module(module) => {
            let mut linker: Linker<ModuleCtx> = Linker::new(engine);
            wasmtime_wasi::p1::add_to_linker_async(&mut linker, |ctx| &mut ctx.wasi).map_err(|error| format!("linker setup failed: {error}"))?;
            linker.instantiate_pre(module).map(Linked::Module).map_err(cannot)
        }
        Code::Component(component) => {
            let p3 = imports_p3(engine, component);
            let linked = component_linker(engine, p3)?.instantiate_pre(component).map_err(cannot)?;
            let command = if p3 {
                wasmtime_wasi::p3::bindings::CommandPre::new(linked).map(Command::P3)
            } else {
                wasmtime_wasi::p2::bindings::CommandPre::new(linked).map(Command::P2)
            };
            command.map(Linked::Component).map_err(cannot)
        }
    }
}

/// Whether a module exports the entry a WASI command has.
fn has_start(linked: &Linked) -> bool {
    match linked {
        Linked::Module(pre) => pre.module().get_export("_start").is_some(),
        Linked::Component(_) => true,
    }
}

// ── A run ──────────────────────────────────────────────────────────────────

/// The deadline, kept two ways. A computing guest is stopped at its next loop
/// or call once the epoch has passed the due time; a waiting guest runs no
/// code for a trap to reach, so `hold` ends the wait itself.
#[derive(Clone, Copy)]
struct Deadline {
    due: Option<Instant>,
}

impl Deadline {
    fn arm(timeout_ms: u64) -> Deadline {
        Deadline { due: (timeout_ms > 0).then(|| Instant::now() + Duration::from_millis(timeout_ms)) }
    }

    async fn hold<T>(self, run: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        let Some(due) = self.due else { return run.await };
        match tokio::time::timeout_at(due.into(), run).await {
            Ok(ended) => ended,
            Err(_) => Err(Error::new(Trap::Interrupt)),
        }
    }
}

fn limit<T: 'static>(store: &mut Store<T>, settings: &Settings, deadline: Deadline) {
    if settings.fuel > 0 {
        let _ = store.set_fuel(settings.fuel);
    }
    if let Some(due) = deadline.due {
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(move |_| Ok(if Instant::now() >= due { UpdateDeadline::Interrupt } else { UpdateDeadline::Continue(1) }));
    }
}

fn store_limits(settings: &Settings, usage: &Arc<Usage>) -> Measured {
    let builder = StoreLimitsBuilder::new();
    let inner = if settings.memory_bytes > 0 { builder.memory_size(settings.memory_bytes).build() } else { builder.build() };
    Measured { inner, usage: usage.clone(), ceiling: settings.memory_bytes }
}

/// Why a guest's entry point was not reached.
enum NotRun {
    PoolFull,
    Because(String),
}

/// How a run that reached its entry point ended, or why it did not.
type Reached = Result<Result<(), Error>, NotRun>;

fn not_instantiated(error: Error) -> NotRun {
    if error.downcast_ref::<wasmtime::PoolConcurrencyLimitError>().is_some() {
        NotRun::PoolFull
    } else {
        NotRun::Because(format!("cannot instantiate: {error:#}"))
    }
}

/// Runs a linked guest on this thread (its future is polled here) and
/// measures it into `usage`, from its instantiation to its end.
async fn run_linked(engine: &Engine, linked: &Linked, given: Given, settings: &Settings, deadline: Deadline, usage: &Arc<Usage>) -> Reached {
    match linked {
        Linked::Module(pre) => run_module(engine, pre, given, settings, deadline, usage).await,
        Linked::Component(command) => run_component(engine, command, given, settings, deadline, usage).await,
    }
}

async fn run_module(engine: &Engine, pre: &InstancePre<ModuleCtx>, mut given: Given, settings: &Settings, deadline: Deadline, usage: &Arc<Usage>) -> Reached {
    let mut store = Store::new(engine, ModuleCtx { wasi: given.wasi.build_p1(), limits: store_limits(settings, usage) });
    store.limiter(|ctx| &mut ctx.limits);
    limit(&mut store, settings, deadline);
    usage.guest_starts();
    let instance = pre.instantiate_async(&mut store).await.map_err(not_instantiated)?;
    let start = instance
        .get_typed_func::<(), ()>(&mut store, "_start")
        .map_err(|_| NotRun::Because("the module exports no `_start`; a guest is a WASI command".to_string()))?;
    Ok(deadline.hold(start.call_async(&mut store, ())).await)
}

fn component_ctx(mut given: Given, settings: &Settings, usage: &Arc<Usage>) -> ComponentCtx {
    ComponentCtx {
        wasi: given.wasi.build(),
        table: ResourceTable::new(),
        limits: store_limits(settings, usage),
        http: WasiHttpCtx::new(),
        outgoing: Outgoing { asker: given.asker },
        binds: given.binds,
        lookups: given.lookups,
        answers: HashMap::new(),
    }
}

async fn run_component(engine: &Engine, command: &Command, given: Given, settings: &Settings, deadline: Deadline, usage: &Arc<Usage>) -> Reached {
    let mut store = Store::new(engine, component_ctx(given, settings, usage));
    store.limiter(|ctx| &mut ctx.limits);
    limit(&mut store, settings, deadline);
    usage.guest_starts();
    let ran: Result<Result<(), ()>, Error> = match command {
        Command::P3(pre) => {
            let command = pre.instantiate_async(&mut store).await.map_err(not_instantiated)?;
            let run = async {
                match store.run_concurrent(async |accessor| command.wasi_cli_run().call_run(accessor).await).await {
                    Ok(inner) => inner,
                    Err(error) => Err(error),
                }
            };
            deadline.hold(run).await
        }
        Command::P2(pre) => {
            let command = pre.instantiate_async(&mut store).await.map_err(not_instantiated)?;
            deadline.hold(command.wasi_cli_run().call_run(&mut store)).await
        }
    };
    // `run` returning its own error is the component's exit 1, not a trap.
    Ok(match ran {
        Ok(Ok(())) => Ok(()),
        Ok(Err(())) => Err(Error::new(I32Exit(1))),
        Err(error) => Err(error),
    })
}

/// A run's end as a frame, with what the guest wrote when it was kept and
/// what it used.
fn end_frame(reached: Reached, capture: Option<&Capture>, used: Used) -> Vec<u8> {
    let (out, err) = match capture {
        Some(capture) => (capture.out.contents().to_vec(), capture.err.contents().to_vec()),
        None => (Vec::new(), Vec::new()),
    };
    let (kind, number, text) = match reached {
        Err(NotRun::PoolFull) => return frame(POOL_FULL, 0, "", &[], &[]),
        Err(NotRun::Because(why)) => return not_started(why),
        Ok(Ok(())) => (EXITED, 0, String::new()),
        Ok(Err(error)) => match (error.downcast_ref::<I32Exit>(), error.downcast_ref::<Trap>()) {
            // proc_exit arrives as an error but is an ordinary exit.
            (Some(exit), _) => (EXITED, i64::from(exit.0), String::new()),
            (None, Some(Trap::Interrupt)) => (PAST_DEADLINE, 0, String::new()),
            (None, Some(Trap::OutOfFuel)) => (OUT_OF_FUEL, 0, String::new()),
            _ => (TRAPPED, 0, format!("{error:#}")),
        },
    };
    ended_frame(kind, number, &text, &out, &err, used)
}

/// Runs `wasm` to its end with no network. stdin_mode: 0 closed, 1 this
/// process's, 2 `stdin`. `compiled_dir` (empty: none) is where its compiled
/// code is kept; `compiled_readonly`, only loaded from there.
#[allow(clippy::too_many_arguments)]
pub fn run(
    wasm: &[u8],
    digest: &str,
    args: &[String],
    env_names: &[String],
    env_values: &[String],
    stdin_mode: i64,
    stdin: &[u8],
    capture: i64,
    dir_hosts: &[String],
    dir_guests: &[String],
    dir_readonly: &[bool],
    memory_bytes: i64,
    fuel: i64,
    timeout_ms: i64,
    compiled_dir: &str,
    compiled_readonly: bool,
    workdir: &str,
) -> Vec<u8> {
    let settings = settings_of(args, env_names, env_values, capture, dir_hosts, dir_guests, dir_readonly, memory_bytes, fuel, timeout_ms, compiled_dir, compiled_readonly, workdir);
    let started = (|| {
        let ceilings = Ceilings::of(&settings, false);
        let engine = shared_engine(ceilings)?;
        let linked = link_guest(&engine, &compiled(ceilings, &engine, wasm, digest, settings.keep.as_ref())?)?;
        let capture = capture_of(&settings);
        let given = given(&settings, input_of(stdin_mode, stdin), capture.as_ref(), None, None)?;
        Ok::<_, String>((engine, linked, capture, given))
    })();
    let (engine, linked, capture, given) = match started {
        Ok(started) => started,
        Err(why) => return not_started(why),
    };
    let deadline = Deadline::arm(settings.timeout_ms);
    let usage = Usage::new();
    let reached = Driver::own().block_on(run_linked(&engine, &linked, given, &settings, deadline, &usage));
    end_frame(reached, capture.as_ref(), usage.used())
}

// ── A run with a network, its questions taken one step at a time ───────────

/// A run started by `start_with`, `invoke_with` or `handle` and not yet
/// ended: the guest's future, polled by `step` on the thread that calls it
/// until the guest asks a question or ends. Dropping it stops the run.
/// Between steps nothing of the guest runs. A run of `start_with` is driven
/// on a runtime of its own (`Driver`), so nothing of it moves between steps,
/// a request sent on included; for the others, what the shared runtime's
/// threads carry for it goes on.
struct PolledRun {
    future: Pin<Box<dyn Future<Output = Vec<u8>> + Send>>,
    rx: tokio::sync::mpsc::UnboundedReceiver<Message>,
    // Kept so that `rx` is never closed while the future lives.
    _tx: tokio::sync::mpsc::UnboundedSender<Message>,
    usage: Arc<Usage>,
    // Dropped after `future`, whose sockets and timers it drives.
    driver: Driver,
    // A prepared guest's turn (`Turn`), held until the run is dropped.
    _turn: Option<Turn>,
}

/// A run the program takes the steps of.
struct Stepped {
    steps: PolledRun,
    /// The question the program was last given, waiting for its answer.
    pending: Option<(i64, tokio::sync::oneshot::Sender<Answer>)>,
}

/// What a step brought: a question, or the frame that ends the run.
enum Said {
    Asked(Call, tokio::sync::oneshot::Sender<Answer>),
    Ended(Vec<u8>),
}

/// The started runs of this process, by the handle `start_with`,
/// `invoke_with` or `handle` gave.
static STARTED_RUNS: LazyLock<Mutex<HashMap<i64, Arc<Mutex<Stepped>>>>> = LazyLock::new(Default::default);
static NEXT_RUN: AtomicI64 = AtomicI64::new(1);

fn register_run(steps: PolledRun) -> Vec<u8> {
    let handle = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    held(&STARTED_RUNS).insert(handle, Arc::new(Mutex::new(Stepped { steps, pending: None })));
    frame(STARTED, handle, "", &[], &[])
}

impl PolledRun {
    /// Polls the guest on this thread until it asks a question or ends. The
    /// CPU time of this thread while it does is the guest's.
    fn poll(&mut self) -> Said {
        let PolledRun { future, rx, usage, driver, .. } = self;
        usage.step_begins();
        let said = driver.block_on(async {
            tokio::select! {
                biased;
                asked = rx.recv() => match asked {
                    Some(Message::Ask(call, reply)) => Said::Asked(call, reply),
                    _ => Said::Ended(not_started("the run stopped without an outcome".to_string())),
                },
                ended = future.as_mut() => Said::Ended(ended),
            }
        });
        usage.step_ends();
        said
    }
}

/// Starts `wasm` as `run` does, with a network: sockets when `sockets` (each
/// use a question), name lookups when `lookups` (each name a question), and
/// outgoing wasi:http (each request a question). The frame is the run's
/// handle, for `step`, which polls the guest on the thread that calls it, as
/// for `invoke_with`: the guest runs on the program's thread, as `run`'s
/// does, and the CPU time of its steps there is the guest's; what it does on
/// the runtime's threads besides (a request sent on, say) is not counted, as
/// for `run`.
#[allow(clippy::too_many_arguments)]
pub fn start_with(
    wasm: &[u8],
    digest: &str,
    args: &[String],
    env_names: &[String],
    env_values: &[String],
    stdin_mode: i64,
    stdin: &[u8],
    capture: i64,
    dir_hosts: &[String],
    dir_guests: &[String],
    dir_readonly: &[bool],
    memory_bytes: i64,
    fuel: i64,
    timeout_ms: i64,
    compiled_dir: &str,
    compiled_readonly: bool,
    workdir: &str,
    sockets: bool,
    lookups: bool,
) -> Vec<u8> {
    let settings = settings_of(args, env_names, env_values, capture, dir_hosts, dir_guests, dir_readonly, memory_bytes, fuel, timeout_ms, compiled_dir, compiled_readonly, workdir);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let started = (|| {
        let ceilings = Ceilings::of(&settings, false);
        let engine = shared_engine(ceilings)?;
        let linked = link_guest(&engine, &compiled(ceilings, &engine, wasm, digest, settings.keep.as_ref())?)?;
        let capture = capture_of(&settings);
        let given = given(&settings, input_of(stdin_mode, stdin), capture.as_ref(), Some((sockets, lookups)), Some(Asker::new(tx.clone())))?;
        Ok::<_, String>((engine, linked, capture, given))
    })();
    let (engine, linked, capture, given) = match started {
        Ok(started) => started,
        Err(why) => return not_started(why),
    };
    let usage = Usage::polled();
    let measured = usage.clone();
    let deadline = Deadline::arm(settings.timeout_ms);
    let future = Box::pin(async move {
        let reached = run_linked(&engine, &linked, given, &settings, deadline, &measured).await;
        end_frame(reached, capture.as_ref(), measured.used())
    });
    register_run(PolledRun { future, rx, _tx: tx, usage, driver: Driver::own(), _turn: None })
}

/// Gives the run `handle` the answer to the question it last asked (none for
/// the first step; one that does not read as an answer refuses), and waits
/// for its next question or its end. Once it has ended the handle is gone.
pub fn step(handle: i64, answer: &[u8]) -> Vec<u8> {
    let found = held(&STARTED_RUNS).get(&handle).cloned();
    let Some(run) = found else { return not_started("no run is started under this handle".to_string()) };
    let mut run = held(&run);
    let run = &mut *run;
    if let Some((kind, reply)) = run.pending.take() {
        if let Ok(answered) = answer_of(kind, &mut Cells { rest: answer }) {
            let _ = reply.send(answered);
        }
    }
    let said = run.steps.poll();
    match said {
        Said::Asked(call, reply) => {
            let (kind, question) = question(&call);
            run.pending = Some((kind, reply));
            frame(ASKED, kind, "", &question, &[])
        }
        Said::Ended(ended) => {
            held(&STARTED_RUNS).remove(&handle);
            ended
        }
    }
}

// ── Prepared guests: compiled and linked once, run many times ──────────────

struct Prepared {
    engine: Engine,
    linked: Linked,
    settings: Settings,
    /// How many of this guest's runs there may be at once.
    slots: usize,
    used: AtomicUsize,
}

/// The prepared guests of this process, by the handle `prepare` gave.
static PREPARED: LazyLock<RwLock<HashMap<i64, Arc<Prepared>>>> = LazyLock::new(Default::default);
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

/// Compiles and links `wasm` for a pool, to be run under these settings by
/// `invoke`, at most `slots` at a time (0: as many as the pool holds).
#[allow(clippy::too_many_arguments)]
pub fn prepare(
    wasm: &[u8],
    digest: &str,
    args: &[String],
    env_names: &[String],
    env_values: &[String],
    capture: i64,
    dir_hosts: &[String],
    dir_guests: &[String],
    dir_readonly: &[bool],
    memory_bytes: i64,
    fuel: i64,
    timeout_ms: i64,
    compiled_dir: &str,
    compiled_readonly: bool,
    workdir: &str,
    slots: i64,
) -> Vec<u8> {
    let settings = settings_of(args, env_names, env_values, capture, dir_hosts, dir_guests, dir_readonly, memory_bytes, fuel, timeout_ms, compiled_dir, compiled_readonly, workdir);
    let ceilings = Ceilings::of(&settings, true);
    let fitted = shared_engine(ceilings).and_then(|engine| Ok((compiled(ceilings, &engine, wasm, digest, settings.keep.as_ref())?, engine)));
    let (code, engine) = match fitted {
        Ok(fitted) => fitted,
        Err(why) => {
            // A guest the ordinary engine takes is one the pool cannot hold.
            let ordinary = Ceilings::of(&settings, false);
            return match shared_engine(ordinary).and_then(|engine| compiled(ordinary, &engine, wasm, digest, settings.keep.as_ref())) {
                Ok(_) => frame(DOES_NOT_FIT, 0, &why, &[], &[]),
                Err(why) => not_started(why),
            };
        }
    };
    let linked = match link_guest(&engine, &code) {
        Ok(linked) => linked,
        Err(why) => return not_started(why),
    };
    if !has_start(&linked) {
        return not_started("the module exports no `_start`; a guest is a WASI command".to_string());
    }
    // Every directory is opened once now, so one that cannot be is refused
    // here and not at the first run.
    if let Err(why) = wasi_builder(&settings, Input::Closed, None, None, false) {
        return not_started(why);
    }
    let slots = usize::try_from(slots).ok().filter(|slots| *slots > 0).unwrap_or(usize::MAX);
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    let prepared = Arc::new(Prepared { engine, linked, settings, slots, used: AtomicUsize::new(0) });
    PREPARED.write().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(handle, prepared);
    frame(READY, handle, "", &[], &[])
}

// ── Which runs of prepared guests go on at once ─────────────────────────────
//
// One for each core: as many runs as cores keep the cores busy without more
// threads than cores competing for them. A program's server may hand each
// request to a thread of its own, and with a run on every one of them the
// runs took each other's processor time and waited for each other in the
// kernel, which holds the process's memory map while a pool slot's pages are
// opened and taken back: 32 at a time served 7 to 10% fewer requests a second
// of a 64 KiB SHA-256 guest than 8 at a time (GCE t2a, 8 cores).
//
// A run with a turn free runs on the thread that asked for it. One without
// is handed to a runner thread, which takes the next run as soon as it has
// ended one, so its processor's caches stay warm and no thread is woken
// between runs; the thread that asked waits for the answer. A run stepped by
// the program (`invoke_with`) runs on the program's thread, and waits there
// for its turn.
//
// A run with no deadline may run for as long as it likes, and every turn may
// be taken by one. So a run that has waited `STALL` while none has started or
// ended is let in besides: a run is held up by about one `STALL`, not by the
// runs before it.

const STALL: Duration = Duration::from_millis(10);

/// A whole run, given the runtime it is polled on (none: the shared one).
type Job = Box<dyn FnOnce(Option<&tokio::runtime::Runtime>) -> Vec<u8> + Send>;

/// What waits for a turn: a run, and where its frame is sent; or a thread
/// that runs a guest itself, told here when it may.
enum Queued {
    Run(Job, SyncSender<Vec<u8>>),
    Turn(SyncSender<()>),
}

struct Turns {
    running: usize,
    /// When a run last started or ended.
    moved: Instant,
    waiting: VecDeque<(u64, Queued)>,
    next: u64,
    /// The runner threads with nothing to run, the last to end first.
    idle: Vec<Sender<(Job, SyncSender<Vec<u8>>)>>,
}

impl Turns {
    fn lock() -> std::sync::MutexGuard<'static, Turns> {
        static TURNS: LazyLock<Mutex<Turns>> =
            LazyLock::new(|| Mutex::new(Turns { running: 0, moved: Instant::now(), waiting: VecDeque::new(), next: 0, idle: Vec::new() }));
        TURNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn cores() -> usize {
        static CORES: LazyLock<usize> = LazyLock::new(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
        *CORES
    }

    /// Takes a turn when one is free.
    fn take_free(&mut self) -> bool {
        let free = self.running < Turns::cores();
        if free {
            self.running += 1;
            self.moved = Instant::now();
        }
        free
    }

    fn wait(&mut self, queued: Queued) -> u64 {
        self.next += 1;
        self.waiting.push_back((self.next, queued));
        self.next
    }

    /// Lets in, besides the runs that have a turn, one that waited while no
    /// run started or ended for `STALL`; none when it has its turn already or
    /// others moved.
    fn let_in(id: u64) -> Option<Queued> {
        let mut turns = Turns::lock();
        if turns.moved.elapsed() < STALL {
            return None;
        }
        let at = turns.waiting.iter().position(|(waiting, _)| *waiting == id)?;
        turns.running += 1;
        turns.moved = Instant::now();
        turns.waiting.remove(at).map(|(_, queued)| queued)
    }

    /// A run ended: its turn goes to the one that has waited longest, or
    /// back.
    fn give_back() {
        let mut turns = Turns::lock();
        turns.moved = Instant::now();
        match turns.waiting.pop_front() {
            None => turns.running = turns.running.saturating_sub(1),
            Some((_, Queued::Turn(granted))) => {
                drop(turns);
                if granted.send(()).is_err() {
                    Turns::give_back();
                }
            }
            Some((_, Queued::Run(job, answer))) => {
                let runner = turns.idle.pop();
                drop(turns);
                run_on(runner, job, answer);
            }
        }
    }
}

/// Hands a run, with its turn, to an idle runner thread, or to a new one.
fn run_on(runner: Option<Sender<(Job, SyncSender<Vec<u8>>)>>, job: Job, answer: SyncSender<Vec<u8>>) {
    let kept = match runner {
        Some(runner) => runner.send((job, answer)).err().map(|lost| lost.0),
        None => Some((job, answer)),
    };
    let Some(first) = kept else { return };
    if std::thread::Builder::new().name("wasmhost-run".into()).spawn(move || run_queue(first)).is_err() {
        Turns::give_back();
    }
}

/// A runner thread: runs what it is handed, then what waits, one after
/// another, and is idle when nothing does.
fn run_queue(first: (Job, SyncSender<Vec<u8>>)) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build().ok();
    let (me, handed) = std::sync::mpsc::channel();
    let mut next = Some(first);
    loop {
        let (job, answer) = match next.take() {
            Some(first) => first,
            None => match handed.recv() {
                Ok(run) => run,
                Err(_) => return,
            },
        };
        let runtime = runtime.as_ref();
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(runtime))).unwrap_or_else(|_| not_started("the run was lost".to_string()));
        let mut turns = Turns::lock();
        turns.moved = Instant::now();
        let granted = match turns.waiting.pop_front() {
            Some((_, Queued::Run(job, answer))) => {
                next = Some((job, answer));
                None
            }
            Some((_, Queued::Turn(granted))) => {
                turns.idle.push(me.clone());
                Some(granted)
            }
            None => {
                turns.running = turns.running.saturating_sub(1);
                turns.idle.push(me.clone());
                None
            }
        };
        drop(turns);
        if let Some(granted) = granted {
            if granted.send(()).is_err() {
                Turns::give_back();
            }
        }
        let _ = answer.send(ran);
    }
}

/// A turn held by the thread that runs a guest; given back when dropped.
struct Turn;

impl Turn {
    /// Takes a turn, waiting for one when none is free.
    fn take() -> Turn {
        let (granted, grant) = std::sync::mpsc::sync_channel(1);
        let id = {
            let mut turns = Turns::lock();
            if turns.take_free() {
                return Turn;
            }
            turns.wait(Queued::Turn(granted))
        };
        loop {
            match grant.recv_timeout(STALL) {
                Ok(()) => return Turn,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if Turns::let_in(id).is_some() {
                        return Turn;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    if Turns::lock().take_free() {
                        return Turn;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        Turns::give_back();
    }
}

/// Polls a run with no network on a runtime this thread keeps for such runs.
/// Its one timer, the deadline, is then set and waited for here, where the
/// shared runtime's would be set in a wheel every thread shares, and its
/// thread that waits for them woken. The runtime has no file descriptor.
fn on_this_thread<F: Future>(run: F) -> F::Output {
    thread_local! {
        static RUNTIME: Option<tokio::runtime::Runtime> = tokio::runtime::Builder::new_current_thread().enable_time().build().ok();
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        return wasmtime_wasi::runtime::in_tokio(run);
    }
    RUNTIME.with(|runtime| match runtime {
        Some(runtime) => runtime.block_on(run),
        None => wasmtime_wasi::runtime::in_tokio(run),
    })
}

/// Runs `job` when its turn comes: here when one is free, else on a runner
/// thread (or here after all, when no run has moved for `STALL`).
fn run_in_turn(job: Job) -> Vec<u8> {
    if Turns::lock().take_free() {
        let _turn = Turn;
        return job(None);
    }
    let (answer, answered) = std::sync::mpsc::sync_channel(1);
    let id = Turns::lock().wait(Queued::Run(job, answer));
    loop {
        match answered.recv_timeout(STALL) {
            Ok(ran) => return ran,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if let Some(Queued::Run(job, _)) = Turns::let_in(id) {
                    let _turn = Turn;
                    return job(None);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return not_started("the run was lost".to_string()),
        }
    }
}

/// What holds a count of its runs, up to its number of slots.
trait Slotted {
    fn counted(&self) -> (&AtomicUsize, usize);
}

impl Slotted for Prepared {
    fn counted(&self) -> (&AtomicUsize, usize) {
        (&self.used, self.slots)
    }
}

/// One run's place among the instances its guest may have.
struct Slot<T: Slotted>(Arc<T>);

impl<T: Slotted> Slot<T> {
    fn take(of: Arc<T>) -> Option<Slot<T>> {
        let (used, slots) = of.counted();
        let mut now = used.load(Ordering::Relaxed);
        while now < slots {
            match used.compare_exchange_weak(now, now + 1, Ordering::SeqCst, Ordering::Relaxed) {
                Ok(_) => return Some(Slot(of)),
                Err(other) => now = other,
            }
        }
        None
    }
}

impl<T: Slotted> Drop for Slot<T> {
    fn drop(&mut self) {
        self.0.counted().0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn prepared(handle: i64) -> Option<Arc<Prepared>> {
    PREPARED.read().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&handle).cloned()
}

/// Runs the guest prepared as `handle` in a fresh instance, on this thread,
/// given `stdin` and `env` besides what it was prepared with, with no
/// network.
pub fn invoke(handle: i64, stdin: &[u8], env_names: &[String], env_values: &[String]) -> Vec<u8> {
    let Some(prepared) = prepared(handle) else { return not_started("no guest is prepared under this handle".to_string()) };
    let Some(slot) = Slot::take(prepared) else { return frame(POOL_FULL, 0, "", &[], &[]) };
    let stdin = stdin.to_vec();
    let env: Vec<(String, String)> = env_names.iter().cloned().zip(env_values.iter().cloned()).collect();
    run_in_turn(Box::new(move |runtime| {
        let Prepared { engine, linked, settings, .. } = &*slot.0;
        let capture = capture_of(settings);
        let mut given = match given(settings, Input::Given(stdin), capture.as_ref(), None, None) {
            Ok(given) => given,
            Err(why) => return not_started(why),
        };
        for (name, value) in &env {
            given.wasi.env(name, value);
        }
        let usage = Usage::new();
        let run = run_linked(engine, linked, given, settings, Deadline::arm(settings.timeout_ms), &usage);
        let reached = match runtime {
            Some(runtime) => runtime.block_on(run),
            None => on_this_thread(run),
        };
        end_frame(reached, capture.as_ref(), usage.used())
    }))
}

/// Starts the guest prepared as `handle` in a fresh instance, as `invoke`
/// runs it, with a network: sockets when `sockets` (each use a question),
/// name lookups when `lookups` (each name a question), and outgoing wasi:http
/// (each request a question). The frame is the run's handle, for `step`,
/// which polls the guest on the thread that calls it: the guest runs on the
/// program's thread, as `invoke`'s does, and its questions cross no thread.
pub fn invoke_with(handle: i64, stdin: &[u8], env_names: &[String], env_values: &[String], sockets: bool, lookups: bool) -> Vec<u8> {
    let Some(prepared) = prepared(handle) else { return not_started("no guest is prepared under this handle".to_string()) };
    let Some(slot) = Slot::take(prepared) else { return frame(POOL_FULL, 0, "", &[], &[]) };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let capture = capture_of(&slot.0.settings);
    let mut given = match given(&slot.0.settings, Input::Given(stdin.to_vec()), capture.as_ref(), Some((sockets, lookups)), Some(Asker::new(tx.clone()))) {
        Ok(given) => given,
        Err(why) => return not_started(why),
    };
    for (name, value) in env_names.iter().zip(env_values) {
        given.wasi.env(name, value);
    }
    let usage = Usage::polled();
    let measured = usage.clone();
    let turn = Turn::take();
    let deadline = Deadline::arm(slot.0.settings.timeout_ms);
    let future = Box::pin(async move {
        let Prepared { engine, linked, settings, .. } = &*slot.0;
        let reached = run_linked(engine, linked, given, settings, deadline, &measured).await;
        end_frame(reached, capture.as_ref(), measured.used())
    });
    register_run(PolledRun { future, rx, _tx: tx, usage, driver: Driver::Shared, _turn: Some(turn) })
}

include!("wasmhost_engine/handler.rs");
include!("wasmhost_engine/server.rs");
include!("wasmhost_engine/embed.rs");

/// Compiles and links the wasi:http handler component `wasm` once, to serve
/// requests under these settings by `handle`, at most `slots` at a time (0:
/// as many as the pool holds). Its instances come from the pool when it
/// compiles for one, and are allocated one by one when it does not. With
/// `reuse`, an instance of a WASI 0.3 handler whose output is not captured
/// serves one request after another; any other is made for one request.
#[allow(clippy::too_many_arguments)]
pub fn prepare_handler(
    wasm: &[u8],
    digest: &str,
    args: &[String],
    env_names: &[String],
    env_values: &[String],
    capture: i64,
    dir_hosts: &[String],
    dir_guests: &[String],
    dir_readonly: &[bool],
    memory_bytes: i64,
    fuel: i64,
    timeout_ms: i64,
    compiled_dir: &str,
    compiled_readonly: bool,
    workdir: &str,
    slots: i64,
    reuse: bool,
) -> Vec<u8> {
    let settings = settings_of(args, env_names, env_values, capture, dir_hosts, dir_guests, dir_readonly, memory_bytes, fuel, timeout_ms, compiled_dir, compiled_readonly, workdir);
    let link = |pooled: bool| {
        let ceilings = Ceilings::of(&settings, pooled);
        let engine = shared_engine(ceilings)?;
        let code = compiled(ceilings, &engine, wasm, digest, settings.keep.as_ref())?;
        Ok::<_, String>((link_handler(&engine, &code)?, engine))
    };
    let (pre, engine) = match link(true).or_else(|_| link(false)) {
        Ok(linked) => linked,
        Err(why) => return not_started(why),
    };
    // Every directory is opened once now, so one that cannot be is refused
    // here and not at the first request.
    if let Err(why) = wasi_builder(&settings, Input::Closed, None, None, false) {
        return not_started(why);
    }
    let reuse = reuse && settings.capture == 0 && matches!(pre, wasmtime_wasi_http::handler::ProxyPre::P3(_));
    let slots = usize::try_from(slots).ok().filter(|slots| *slots > 0).unwrap_or(usize::MAX);
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    let handler = Arc::new(Handler { engine, pre, settings, slots, used: AtomicUsize::new(0), reuse, idle: Mutex::default() });
    HANDLERS.write().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(handle, handler);
    frame(READY, handle, "", &[], &[])
}

/// Starts one request through the handler prepared as `handle`, in an
/// instance that waited for it or a fresh one, with a network as
/// `invoke_with` gives one. The frame is the run's handle, for `step`, which
/// polls it on the calling thread; its last step answers the response (kind
/// 10) or how the run ended without one.
#[allow(clippy::too_many_arguments)]
pub fn handle(
    handle: i64,
    method: &str,
    authority: &str,
    target: &str,
    header_names: &[String],
    header_values: &[String],
    body: &[u8],
    sockets: bool,
    lookups: bool,
) -> Vec<u8> {
    let Some(found) = handler(handle) else { return not_started("no handler is prepared under this handle, or it was stopped".to_string()) };
    let request = match served_request(method, authority, target, header_names, header_values, body) {
        Ok(request) => request,
        Err(why) => return not_started(why),
    };
    let Some(slot) = Slot::take(found) else { return frame(POOL_FULL, 0, "", &[], &[]) };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let net = (sockets, lookups);
    let (instance, capture) = match slot.0.waiting(net) {
        Some(live) => {
            live.asker.reroute(tx.clone());
            (Instance::Waited(live), None)
        }
        None => {
            let capture = capture_of(&slot.0.settings);
            let asker = Asker::new(tx.clone());
            match given(&slot.0.settings, Input::Closed, capture.as_ref(), Some(net), Some(asker.clone())) {
                Ok(given) => (Instance::Made(given, asker), capture),
                Err(why) => return not_started(why),
            }
        }
    };
    let usage = Usage::polled();
    let measured = usage.clone();
    let deadline = Deadline::arm(slot.0.settings.timeout_ms);
    let future = Box::pin(async move {
        let (served, live) = serve_one(&slot.0, instance, net, request, deadline, &measured).await;
        let used = measured.used();
        if let Some(live) = live {
            slot.0.wait(live);
        }
        served_frame(served, capture.as_ref(), used)
    });
    register_run(PolledRun { future, rx, _tx: tx, usage, driver: Driver::Shared, _turn: None })
}

/// Takes the handler prepared as `handle` away: no request starts through it
/// again, and those started end as they would have. Its number is 1 when
/// there was such a handler.
pub fn stop_handler(handle: i64) -> Vec<u8> {
    let removed = HANDLERS.write().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&handle);
    NAMES.write().unwrap_or_else(|poisoned| poisoned.into_inner()).retain(|(kind, _), named| !(*kind == NAMED_HANDLER && *named == handle));
    frame(EXITED, i64::from(removed.is_some()), "", &[], &[])
}

// ── Names, for the threads that did not prepare ────────────────────────────

const NAMED_GUEST: i64 = 0;
const NAMED_HANDLER: i64 = 1;

/// The prepared guests (kind 0) and handlers (kind 1) the program named, so
/// that a thread it did not hand them to (an http app's, which reads no
/// local of main) finds them.
static NAMES: LazyLock<RwLock<HashMap<(i64, String), i64>>> = LazyLock::new(Default::default);

/// Names the prepared guest or handler `handle` (by `kind`) `name`, in place
/// of whatever had that name. Its number is 0 when there is no such one.
pub fn name(kind: i64, name: &str, handle: i64) -> Vec<u8> {
    let found = match kind {
        NAMED_GUEST => prepared(handle).is_some(),
        _ => handler(handle).is_some(),
    };
    if found {
        NAMES.write().unwrap_or_else(|poisoned| poisoned.into_inner()).insert((kind, name.to_string()), handle);
    }
    frame(READY, i64::from(found), "", &[], &[])
}

/// The prepared guest or handler (by `kind`) named `name`: its handle, and
/// for a guest the working directory it was prepared with; 0 for none.
pub fn named(kind: i64, name: &str) -> Vec<u8> {
    let handle = NAMES.read().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&(kind, name.to_string())).copied();
    let workdir = match (kind, handle) {
        (NAMED_GUEST, Some(handle)) => prepared(handle).map(|guest| guest.settings.workdir.clone()),
        (_, Some(handle)) => handler(handle).map(|_| String::new()),
        _ => None,
    };
    match (handle, workdir) {
        (Some(handle), Some(workdir)) => frame(READY, handle, &workdir, &[], &[]),
        _ => frame(READY, 0, "", &[], &[]),
    }
}
