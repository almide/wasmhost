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
        Arc::new(Usage { cpu_at_start: AtomicU64::new(u64::MAX), memory: AtomicUsize::new(0), memory_refused: AtomicBool::new(false) })
    }

    /// Called on the thread that is about to instantiate and run the guest:
    /// compiling and linking are before it, and not counted.
    fn guest_starts(&self) {
        self.cpu_at_start.store(thread_cpu_ns(), Ordering::Relaxed);
    }

    /// The measures, read on the thread that ran the guest, once it ended.
    fn used(&self) -> Used {
        let start = self.cpu_at_start.load(Ordering::Relaxed);
        let cpu_ns = if start == u64::MAX { 0 } else { thread_cpu_ns().saturating_sub(start) };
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
