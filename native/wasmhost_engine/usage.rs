// SPDX-License-Identifier: MIT OR Apache-2.0
//
// What one run used, measured where only wasmtime can see it: the CPU time
// of the thread that ran the guest, the most linear memory the guest held at
// once, and whether the memory ceiling refused it. The same measures, by the
// same definitions, as Nautra's native/engine/usage.rs (nautrahq/nautra),
// whose audit record writes them. `include!`d into wasmhost_engine.rs, whose
// imports and types it shares.

/// One run's measures, filled in while it runs.
struct Usage {
    /// The thread's CPU time, in nanoseconds, when the guest was about to be
    /// instantiated; `u64::MAX` until then.
    cpu_at_start: AtomicU64,
    /// Whether the guest is polled by `step` on the program's thread, which
    /// answers its questions between steps: then only the steps are the
    /// guest's time.
    polled: bool,
    /// For a polled guest: the CPU time of its steps that have ended, since
    /// it started, in nanoseconds.
    cpu_of_steps: AtomicU64,
    /// For a polled guest: the thread's CPU time when this step began, or
    /// when the guest started in it.
    step_at: AtomicU64,
    /// The linear memory granted to the guest, in bytes.
    memory: AtomicUsize,
    /// Whether the ceiling refused a growth past it.
    memory_refused: AtomicBool,
}

/// What a run used, as the frame that ends it carries it.
#[derive(Clone, Copy, Default)]
struct Used {
    cpu_us: u64,
    memory_peak_bytes: usize,
    memory_limit_hit: bool,
}

impl Usage {
    fn new() -> Arc<Usage> {
        Usage::of(false)
    }

    /// For a guest polled by `step`.
    fn polled() -> Arc<Usage> {
        Usage::of(true)
    }

    fn of(polled: bool) -> Arc<Usage> {
        Arc::new(Usage {
            cpu_at_start: AtomicU64::new(u64::MAX),
            polled,
            cpu_of_steps: AtomicU64::new(0),
            step_at: AtomicU64::new(0),
            memory: AtomicUsize::new(0),
            memory_refused: AtomicBool::new(false),
        })
    }

    fn started(&self) -> bool {
        self.cpu_at_start.load(Ordering::Relaxed) != u64::MAX
    }

    /// Called on the thread that is about to instantiate and run the guest:
    /// compiling and linking are before it, and not counted.
    fn guest_starts(&self) {
        let now = thread_cpu_ns();
        self.cpu_at_start.store(now, Ordering::Relaxed);
        self.step_at.store(now, Ordering::Relaxed);
    }

    /// A step of a polled guest begins on this thread.
    fn step_begins(&self) {
        if self.started() {
            self.step_at.store(thread_cpu_ns(), Ordering::Relaxed);
        }
    }

    /// The step ends: what it took is the guest's.
    fn step_ends(&self) {
        if self.started() {
            let took = thread_cpu_ns().saturating_sub(self.step_at.load(Ordering::Relaxed));
            self.cpu_of_steps.fetch_add(took, Ordering::Relaxed);
        }
    }

    /// The measures, read on the thread that ran the guest, once it ended
    /// (for a polled guest, in its last step).
    fn used(&self) -> Used {
        let cpu_ns = if !self.started() {
            0
        } else if self.polled {
            self.cpu_of_steps.load(Ordering::Relaxed) + thread_cpu_ns().saturating_sub(self.step_at.load(Ordering::Relaxed))
        } else {
            thread_cpu_ns().saturating_sub(self.cpu_at_start.load(Ordering::Relaxed))
        };
        Used { cpu_us: cpu_ns / 1_000, memory_peak_bytes: self.memory.load(Ordering::Relaxed), memory_limit_hit: self.memory_refused.load(Ordering::Relaxed) }
    }
}

/// The store's limits, with what the guest's memories grew to counted. A
/// linear memory never shrinks while its store lives, so the sum of what was
/// granted is the most the guest held at once. Tables are not counted, nor
/// anything the host holds.
struct Measured {
    inner: StoreLimits,
    usage: Arc<Usage>,
    /// `memory_bytes`; 0 for none.
    ceiling: usize,
}

impl Measured {
    /// Counts into `usage` from now on: a reused instance's next run, which
    /// holds what the instance already grew to.
    fn count_into(&mut self, usage: &Arc<Usage>) {
        usage.memory.store(self.usage.memory.load(Ordering::Relaxed), Ordering::Relaxed);
        self.usage = usage.clone();
    }
}

impl ResourceLimiter for Measured {
    fn memory_growing(&mut self, current: usize, desired: usize, maximum: Option<usize>) -> wasmtime::Result<bool> {
        let allowed = self.inner.memory_growing(current, desired, maximum)?;
        if allowed {
            self.usage.memory.fetch_add(desired.saturating_sub(current), Ordering::Relaxed);
        } else if self.ceiling > 0 && desired > self.ceiling {
            self.usage.memory_refused.store(true, Ordering::Relaxed);
        }
        Ok(allowed)
    }

    fn table_growing(&mut self, current: usize, desired: usize, maximum: Option<usize>) -> wasmtime::Result<bool> {
        self.inner.table_growing(current, desired, maximum)
    }

    fn instances(&self) -> usize {
        self.inner.instances()
    }

    fn tables(&self) -> usize {
        self.inner.tables()
    }

    fn memories(&self) -> usize {
        self.inner.memories()
    }
}

/// The CPU time of the calling thread, in nanoseconds; 0 where it cannot be
/// read.
#[cfg(not(unix))]
fn thread_cpu_ns() -> u64 {
    0
}

#[cfg(unix)]
fn thread_cpu_ns() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
    u64::try_from(now.tv_sec).unwrap_or(0).saturating_mul(1_000_000_000).saturating_add(u64::try_from(now.tv_nsec).unwrap_or(0))
}
