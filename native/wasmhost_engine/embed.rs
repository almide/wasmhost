// SPDX-License-Identifier: MIT OR Apache-2.0
//
// A core module whose imports a program's own native code provides (W3 of
// nautrahq/nautra ADR-0006): the program's Rust names the store's data, a
// type of its own, and registers its host functions on the module's linker;
// wasmhost makes the engine, the store, the fuel and the deadline, runs the
// module's `_start`, and measures the CPU time of its run.
// `include!`d into wasmhost_engine.rs, whose imports and types it shares.
// The store's data and its limiter are the program's; wasmhost holds no
// judgment here either: the module, its imports and its ceilings are handed
// in already decided.
//
// Almide builds a program and its packages' native code into one crate, each
// top-level file of a package's native/ a module of the crate root, so a
// program's Rust reaches this as `crate::wasmhost_engine::embed`.

/// What a program's native code calls to run a module of its own.
#[allow(dead_code)]
pub mod embed {
    use super::*;

    /// What an engine is made for. `fuel` and `epoch` are the ceilings that
    /// change what is compiled, as for every engine of wasmhost's; `inline`
    /// inlines calls between functions where Cranelift finds it pays, and
    /// leaves out the address map and the unwind tables, for code that is
    /// run and not debugged.
    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
    pub struct Options {
        pub fuel: bool,
        pub epoch: bool,
        pub inline: bool,
    }

    /// The configuration of an engine for `options`: wasmhost's own (the
    /// component model's async ABI on, no pool), with tail calls. A program
    /// that precompiles a module for the engine `engine` makes starts from
    /// this, changed as it changes it there.
    pub fn config(options: Options) -> Config {
        let mut config = engine_config(super::Ceilings { fuel: options.fuel, epoch: options.epoch, pooled: false });
        config.wasm_tail_call(true);
        if options.inline {
            config.generate_address_map(false);
            config.native_unwind_info(false);
            config.compiler_inlining(wasmtime::Inlining::Yes);
        }
        config
    }

    /// The engine for `options`, made once for the process under `name` (the
    /// program's name for its own changes, `tune`, to `config(options)`) and
    /// kept: a module compiled for it, or loaded from code precompiled for
    /// it, is kept by the program as long as it likes. An engine whose runs
    /// have deadlines has its epoch advanced every 10 ms, as wasmhost's own.
    pub fn engine(name: &'static str, options: Options, tune: impl FnOnce(&mut Config)) -> Result<Engine, String> {
        static ENGINES: LazyLock<Mutex<HashMap<(&'static str, Options), Engine>>> = LazyLock::new(Default::default);
        let mut engines = held(&ENGINES);
        if let Some(engine) = engines.get(&(name, options)) {
            return Ok(engine.clone());
        }
        let mut config = config(options);
        tune(&mut config);
        let engine = Engine::new(&config).map_err(|error| format!("engine setup failed: {error}"))?;
        if options.epoch {
            tick(&engine);
        }
        engines.insert((name, options), engine.clone());
        Ok(engine)
    }

    /// A run's ceilings, 0 for none: the fuel and the deadline. The memory
    /// ceiling is the store's limiter, which the program's data holds.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Limits {
        pub fuel: u64,
        pub timeout_ms: u64,
    }

    /// How a run ended, and the CPU time of the thread that ran it from its
    /// instantiation to its end, in microseconds. `ended` is the module's
    /// `_start` returning (`Ok(Ok(()))`) or what stopped it (`Ok(Err(_))`: an
    /// exit, a trap, the deadline as `Trap::Interrupt`, fuel as
    /// `Trap::OutOfFuel`), or why it never started (`Err`: it could not be
    /// instantiated, or exports no `_start`).
    pub struct Ran {
        pub ended: Result<Result<(), Error>, String>,
        pub cpu_us: u64,
    }

    /// Runs `module`, compiled for `engine`, to its end on this thread, on
    /// wasmtime-wasi's runtime: a store of `data`, limited by the limiter
    /// `limiter` finds in it, linked by `link` with the program's host
    /// functions, under `limits`. `started` is called once the module is
    /// instantiated, before `_start` runs.
    pub fn run<T: Send + 'static>(
        engine: &Engine,
        module: &Module,
        limits: Limits,
        data: T,
        limiter: fn(&mut T) -> &mut dyn ResourceLimiter,
        link: impl FnOnce(&mut Linker<T>) -> Result<(), Error>,
        started: impl FnOnce(&wasmtime::Instance, &mut Store<T>),
    ) -> Ran {
        let usage = Usage::new();
        let mut store = Store::new(engine, data);
        store.limiter(move |data| limiter(data));
        let deadline = Deadline::arm(limits.timeout_ms);
        if limits.fuel > 0 {
            let _ = store.set_fuel(limits.fuel);
        }
        if let Some(due) = deadline.due {
            store.set_epoch_deadline(1);
            store.epoch_deadline_callback(move |_| Ok(if Instant::now() >= due { UpdateDeadline::Interrupt } else { UpdateDeadline::Continue(1) }));
        }
        let mut linker: Linker<T> = Linker::new(engine);
        let ended = match link(&mut linker) {
            Err(error) => Err(format!("linker setup failed: {error}")),
            Ok(()) => Driver::Shared.block_on(async {
                usage.guest_starts();
                let instance = linker.instantiate_async(&mut store, module).await.map_err(|error| format!("cannot instantiate: {error}"))?;
                started(&instance, &mut store);
                let start = instance.get_typed_func::<(), ()>(&mut store, "_start").map_err(|_| "the module exports no `_start`; a guest is a WASI command".to_string())?;
                Ok(deadline.hold(start.call_async(&mut store, ())).await)
            }),
        };
        Ran { ended, cpu_us: usage.used().cpu_us }
    }
}
