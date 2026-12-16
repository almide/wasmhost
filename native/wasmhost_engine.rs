// SPDX-License-Identifier: MIT OR Apache-2.0
//
// The wasmtime calls behind wasmhost. Everything that decides is Almide
// (src/mod.almd): what a guest is given, whether the settings are valid, the
// digest a compiled guest is found again by, and what an ending means. This
// file only sets up wasmtime from settings already decided, runs the guest,
// and says how it ended.
//
// Adapted from crates/almide-rt-core/src/wasmhost_core.rs and
// wasmhost_prepared_core.rs of almide/almide at 678184cf97 (the branch
// archive/wasmhost-in-stdlib), without the network, the served component and
// the code kept on disk.
//
// Each call answers one frame of cells (each an i64 LE length and that many
// bytes): kind, number, text, stdout, stderr. src/mod.almd reads it.
// kind: 0 exited (number: its code), 1 past its deadline, 2 out of fuel,
// 3 trapped (text: what the trap says), 4 not run because every instance a
// prepared guest may have is in use, 5 could not start (text: why),
// 6 prepared (number: its handle), 7 does not fit a pool (text: why).

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use wasmtime::component::{Component, Linker as ComponentLinker, ResourceTable};
use wasmtime::{Config, Engine, Error, InstancePre, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, Trap, UpdateDeadline};
use wasmtime_wasi::p1::WasiP1Ctx;
use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};
use wasmtime_wasi::{FsPerms, I32Exit, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

const EXITED: i64 = 0;
const PAST_DEADLINE: i64 = 1;
const OUT_OF_FUEL: i64 = 2;
const TRAPPED: i64 = 3;
const POOL_FULL: i64 = 4;
const NOT_STARTED: i64 = 5;
const READY: i64 = 6;
const DOES_NOT_FIT: i64 = 7;

fn frame(kind: i64, number: i64, text: &str, out: &[u8], err: &[u8]) -> Vec<u8> {
    let mut f = Vec::new();
    for cell in [&kind.to_le_bytes()[..], &number.to_le_bytes()[..], text.as_bytes(), out, err] {
        f.extend_from_slice(&(cell.len() as i64).to_le_bytes());
        f.extend_from_slice(cell);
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
    }
}

enum Input {
    Closed,
    Inherited,
    Given(Vec<u8>),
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
    let mut engines = ENGINES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(engine) = engines.get(&ceilings) {
        return Ok(engine.clone());
    }
    let engine = Engine::new(&engine_config(ceilings)).map_err(|error| format!("engine setup failed: {error}"))?;
    if ceilings.epoch {
        let ticking = engine.weak();
        std::thread::spawn(move || loop {
            std::thread::sleep(TICK);
            match ticking.upgrade() {
                Some(engine) => engine.increment_epoch(),
                None => return,
            }
        });
    }
    engines.insert(ceilings, engine.clone());
    Ok(engine)
}

// ── Compiling ──────────────────────────────────────────────────────────────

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

/// A few kinds of guest at most are run by one process; the cache is
/// emptied before it holds more than this many.
const KEPT: usize = 32;

/// The guest compiled for `engine`, found again by `digest` (the SHA-256 of
/// its bytes, which src/mod.almd computes).
fn compiled(ceilings: Ceilings, engine: &Engine, bytes: &[u8], digest: &str) -> Result<Code, String> {
    static CODE: LazyLock<Mutex<HashMap<(Ceilings, String), Code>>> = LazyLock::new(Default::default);
    let key = (ceilings, digest.to_string());
    if let Some(code) = CODE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&key) {
        return Ok(code.clone());
    }
    let code = compile(engine, bytes)?;
    let mut cache = CODE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.len() >= KEPT {
        cache.clear();
    }
    cache.insert(key, code.clone());
    Ok(code)
}

// ── Linking ────────────────────────────────────────────────────────────────

struct ModuleCtx {
    wasi: WasiP1Ctx,
    limits: StoreLimits,
}

struct ComponentCtx {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
}

impl WasiView for ComponentCtx {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

/// A guest linked to WASI, ready to be instantiated. Nothing else is linked:
/// a guest that imports anything more (wasi:http, say) does not instantiate.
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

fn link_guest(engine: &Engine, code: &Code) -> Result<Linked, String> {
    let setup = |error: Error| format!("linker setup failed: {error}");
    let cannot = |error: Error| format!("cannot instantiate: {error:#}");
    match code {
        Code::Module(module) => {
            let mut linker: Linker<ModuleCtx> = Linker::new(engine);
            wasmtime_wasi::p1::add_to_linker_async(&mut linker, |ctx| &mut ctx.wasi).map_err(setup)?;
            linker.instantiate_pre(module).map(Linked::Module).map_err(cannot)
        }
        Code::Component(component) => {
            let p3 = imports_p3(engine, component);
            let mut linker: ComponentLinker<ComponentCtx> = ComponentLinker::new(engine);
            if p3 {
                wasmtime_wasi::p3::add_to_linker(&mut linker).map_err(setup)?;
            } else {
                wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(setup)?;
            }
            let linked = linker.instantiate_pre(component).map_err(cannot)?;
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

// ── What a guest is given ──────────────────────────────────────────────────

struct Capture {
    out: MemoryOutputPipe,
    err: MemoryOutputPipe,
}

fn capture_of(settings: &Settings) -> Option<Capture> {
    (settings.capture > 0).then(|| Capture { out: MemoryOutputPipe::new(settings.capture), err: MemoryOutputPipe::new(settings.capture) })
}

/// The guest's whole view of the host, from the settings and its stdin and
/// nothing else: no socket and no name lookup.
fn wasi_builder(settings: &Settings, stdin: Input, capture: Option<&Capture>) -> Result<WasiCtxBuilder, String> {
    let mut wasi = WasiCtxBuilder::new();
    wasi.args(&settings.args);
    for (name, value) in &settings.env {
        wasi.env(name, value);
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
    wasi.allow_tcp(false).allow_udp(false).allow_ip_name_lookup(false);
    Ok(wasi)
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

    async fn hold<T>(self, run: impl std::future::Future<Output = Result<T, Error>>) -> Result<T, Error> {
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

fn store_limits(settings: &Settings) -> StoreLimits {
    let builder = StoreLimitsBuilder::new();
    if settings.memory_bytes > 0 { builder.memory_size(settings.memory_bytes).build() } else { builder.build() }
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

async fn run_linked(engine: &Engine, linked: &Linked, wasi: WasiCtxBuilder, settings: &Settings, deadline: Deadline) -> Reached {
    match linked {
        Linked::Module(pre) => run_module(engine, pre, wasi, settings, deadline).await,
        Linked::Component(command) => run_component(engine, command, wasi, settings, deadline).await,
    }
}

async fn run_module(engine: &Engine, pre: &InstancePre<ModuleCtx>, mut wasi: WasiCtxBuilder, settings: &Settings, deadline: Deadline) -> Reached {
    let mut store = Store::new(engine, ModuleCtx { wasi: wasi.build_p1(), limits: store_limits(settings) });
    store.limiter(|ctx| &mut ctx.limits);
    limit(&mut store, settings, deadline);
    let instance = pre.instantiate_async(&mut store).await.map_err(not_instantiated)?;
    let start = instance
        .get_typed_func::<(), ()>(&mut store, "_start")
        .map_err(|_| NotRun::Because("the module exports no `_start`; a guest is a WASI command".to_string()))?;
    Ok(deadline.hold(start.call_async(&mut store, ())).await)
}

async fn run_component(engine: &Engine, command: &Command, mut wasi: WasiCtxBuilder, settings: &Settings, deadline: Deadline) -> Reached {
    let ctx = ComponentCtx { wasi: wasi.build(), table: ResourceTable::new(), limits: store_limits(settings) };
    let mut store = Store::new(engine, ctx);
    store.limiter(|ctx| &mut ctx.limits);
    limit(&mut store, settings, deadline);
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

/// A run's end as a frame, with what the guest wrote when it was kept.
fn end_frame(reached: Reached, capture: Option<&Capture>) -> Vec<u8> {
    let (out, err) = match capture {
        Some(capture) => (capture.out.contents().to_vec(), capture.err.contents().to_vec()),
        None => (Vec::new(), Vec::new()),
    };
    let (kind, number, text) = match reached {
        Err(NotRun::PoolFull) => (POOL_FULL, 0, String::new()),
        Err(NotRun::Because(why)) => (NOT_STARTED, 0, why),
        Ok(Ok(())) => (EXITED, 0, String::new()),
        Ok(Err(error)) => match (error.downcast_ref::<I32Exit>(), error.downcast_ref::<Trap>()) {
            // proc_exit arrives as an error but is an ordinary exit.
            (Some(exit), _) => (EXITED, i64::from(exit.0), String::new()),
            (None, Some(Trap::Interrupt)) => (PAST_DEADLINE, 0, String::new()),
            (None, Some(Trap::OutOfFuel)) => (OUT_OF_FUEL, 0, String::new()),
            _ => (TRAPPED, 0, format!("{error:#}")),
        },
    };
    frame(kind, number, &text, &out, &err)
}

fn input_of(stdin_mode: i64, stdin: &[u8]) -> Input {
    match stdin_mode {
        1 => Input::Inherited,
        2 => Input::Given(stdin.to_vec()),
        _ => Input::Closed,
    }
}

/// Runs `wasm` to its end. stdin_mode: 0 closed, 1 this process's, 2 `stdin`.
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
) -> Vec<u8> {
    let settings = settings_of(args, env_names, env_values, capture, dir_hosts, dir_guests, dir_readonly, memory_bytes, fuel, timeout_ms);
    let started = (|| {
        let ceilings = Ceilings::of(&settings, false);
        let engine = shared_engine(ceilings)?;
        let linked = link_guest(&engine, &compiled(ceilings, &engine, wasm, digest)?)?;
        let capture = capture_of(&settings);
        let wasi = wasi_builder(&settings, input_of(stdin_mode, stdin), capture.as_ref())?;
        Ok::<_, String>((engine, linked, capture, wasi))
    })();
    let (engine, linked, capture, wasi) = match started {
        Ok(started) => started,
        Err(why) => return not_started(why),
    };
    let deadline = Deadline::arm(settings.timeout_ms);
    let reached = wasmtime_wasi::runtime::in_tokio(run_linked(&engine, &linked, wasi, &settings, deadline));
    end_frame(reached, capture.as_ref())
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
    slots: i64,
) -> Vec<u8> {
    let settings = settings_of(args, env_names, env_values, capture, dir_hosts, dir_guests, dir_readonly, memory_bytes, fuel, timeout_ms);
    let ceilings = Ceilings::of(&settings, true);
    let fitted = shared_engine(ceilings).and_then(|engine| Ok((compiled(ceilings, &engine, wasm, digest)?, engine)));
    let (code, engine) = match fitted {
        Ok(fitted) => fitted,
        Err(why) => {
            // A guest the ordinary engine takes is one the pool cannot hold.
            let ordinary = Ceilings::of(&settings, false);
            return match shared_engine(ordinary).and_then(|engine| compiled(ordinary, &engine, wasm, digest)) {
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
    if let Err(why) = wasi_builder(&settings, Input::Closed, None) {
        return not_started(why);
    }
    let slots = usize::try_from(slots).ok().filter(|slots| *slots > 0).unwrap_or(usize::MAX);
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    let prepared = Arc::new(Prepared { engine, linked, settings, slots, used: AtomicUsize::new(0) });
    PREPARED.write().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(handle, prepared);
    frame(READY, handle, "", &[], &[])
}

/// One run's place among the instances its guest may have.
struct Slot(Arc<Prepared>);

impl Slot {
    fn take(prepared: Arc<Prepared>) -> Option<Slot> {
        let mut now = prepared.used.load(Ordering::Relaxed);
        while now < prepared.slots {
            match prepared.used.compare_exchange_weak(now, now + 1, Ordering::SeqCst, Ordering::Relaxed) {
                Ok(_) => return Some(Slot(prepared)),
                Err(other) => now = other,
            }
        }
        None
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Runs the guest prepared as `handle` in a fresh instance, on this thread,
/// given `stdin` and `env` besides what it was prepared with.
pub fn invoke(handle: i64, stdin: &[u8], env_names: &[String], env_values: &[String]) -> Vec<u8> {
    let found = PREPARED.read().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&handle).cloned();
    let Some(prepared) = found else { return not_started("no guest is prepared under this handle".to_string()) };
    let Some(slot) = Slot::take(prepared) else { return frame(POOL_FULL, 0, "", &[], &[]) };
    let Prepared { engine, linked, settings, .. } = &*slot.0;
    let capture = capture_of(settings);
    let mut wasi = match wasi_builder(settings, Input::Given(stdin.to_vec()), capture.as_ref()) {
        Ok(wasi) => wasi,
        Err(why) => return not_started(why),
    };
    for (name, value) in env_names.iter().zip(env_values) {
        wasi.env(name, value);
    }
    let reached = wasmtime_wasi::runtime::in_tokio(run_linked(engine, linked, wasi, settings, Deadline::arm(settings.timeout_ms)));
    end_frame(reached, capture.as_ref())
}
