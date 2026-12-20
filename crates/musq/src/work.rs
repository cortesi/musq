//! A single budget for opening, preparing, running and closing a sandbox read.

use std::{
    collections::HashMap,
    fmt::{self, Debug},
    future::{Future, pending},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{sync::watch, time::sleep_until};

use crate::{Error, InterruptHandle, Result, SandboxError, SandboxQueryOptions};

/// Bounds for one sandbox operation, shared by every file in a fleet.
/// Host callbacks charge input and output before decoding or copying.
/// The memory limits apply to host reservations, separately from SQLite.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SandboxWorkLimits {
    /// SQLite progress units, including preparation. Default is 100 million.
    pub vm_steps: u64,
    /// Cumulative bytes read by callbacks. Default is 64 MiB.
    pub input_bytes: u64,
    /// Cumulative bytes produced by callbacks. Default is 64 MiB.
    pub output_bytes: u64,
    /// Concurrent scratch reservations by callbacks. Default is 16 MiB.
    pub memory_bytes: u64,
    /// Live cache key and value bytes, plus entry charges. Default is 4 MiB.
    pub cache_bytes: u64,
    /// Backing storage for temporary tables, journals, transient indexes
    /// and sorts. Each file consumes a whole 4 KiB block for a partial page.
    /// This excludes SQLite's own page caches, statement buffers and
    /// in-memory sort runs. Default is 64 MiB.
    pub temp_bytes: u64,
}

impl SandboxWorkLimits {
    /// Default limits used by [`SandboxQueryOptions::new`].
    pub const DEFAULT: Self = Self {
        vm_steps: 100_000_000,
        input_bytes: 64 << 20,
        output_bytes: 64 << 20,
        memory_bytes: 16 << 20,
        cache_bytes: 4 << 20,
        temp_bytes: 64 << 20,
    };
}

impl Default for SandboxWorkLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The operation exhausted this resource.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkResource {
    /// SQLite preparation and execution.
    VmSteps,
    /// Cumulative host input.
    InputBytes,
    /// Cumulative host output.
    OutputBytes,
    /// Live scratch allocations.
    MemoryBytes,
    /// Live cache entries.
    CacheBytes,
    /// Private SQLite temporary storage.
    TempBytes,
}

/// One-way signal. Cancelling any clone stops every operation that uses it.
/// Use a new token for an independent operation.
#[derive(Clone, Debug)]
pub struct SandboxCancellation(watch::Sender<bool>);

impl Default for SandboxCancellation {
    fn default() -> Self {
        Self::new()
    }
}

impl SandboxCancellation {
    /// Create a signal that has not fired.
    #[must_use]
    pub fn new() -> Self {
        Self(watch::channel(false).0)
    }

    /// Wake waiting tasks and signal synchronous callbacks to stop.
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    /// Return whether a caller has requested cancellation.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    /// Wait for this signal, including cancellation before the wait.
    pub(crate) async fn cancelled(&self) {
        drop(self.0.subscribe().wait_for(|cancelled| *cancelled).await);
    }
}

/// Bytes held against the operation's memory allowance until this guard drops.
#[derive(Debug)]
#[must_use = "hold the reservation while the memory is in use"]
pub struct WorkReservation {
    /// Shared live-byte count.
    used: Arc<AtomicU64>,
    /// Bytes held by this reservation.
    bytes: u64,
}

impl Drop for WorkReservation {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// A retained value stays charged until the last reader releases it.
#[derive(Clone)]
pub struct CachedBytes(Arc<Entry>);

impl AsRef<[u8]> for CachedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0.value
    }
}

/// An immutable cached value, independent of the cache lock.
struct Entry {
    /// Payload copied after reservation.
    value: Box<[u8]>,
    /// Charge for the payload, its key and the entry.
    _reservation: WorkReservation,
}

/// Current work counters. SQLite progress includes preparation work and
/// can differ from the VM steps of a single completed statement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SandboxWorkCounters {
    /// SQLite progress units used.
    pub vm_steps: u64,
    /// Host input bytes consumed.
    pub input_bytes: u64,
    /// Host output bytes produced.
    pub output_bytes: u64,
    /// Scratch bytes currently reserved.
    pub memory_bytes: u64,
    /// Temporary storage currently reserved, in whole blocks.
    pub temp_bytes: u64,
    /// Cache bytes currently reserved.
    pub cache_bytes: u64,
}

/// The first stop reason wins. Later failures during cleanup cannot replace it.
#[derive(Clone, Copy)]
enum Stop {
    /// The caller cancelled or dropped the operation.
    Cancelled,
    /// The deadline elapsed.
    Timeout,
    /// A reservation failed.
    Exhausted(WorkResource),
}

/// Shared state for the worker, caller and trusted callbacks. A read starts
/// active and the first refusal sets `stop` permanently. No lock spans an
/// await. The cache and interrupt locks are independent. The worker owns
/// SQLite and closes it after the last command sender disappears.
struct Budget {
    /// Effective bounds.
    limits: SandboxWorkLimits,
    /// Opening the connection counts against this deadline.
    deadline: Option<Instant>,
    /// The configured timeout for diagnostics.
    timeout: Duration,
    /// Cancellation shared with the caller.
    cancellation: SandboxCancellation,
    /// Cause of the first terminal refusal.
    stop: OnceLock<Stop>,
    /// Handle of the active file. A fleet opens one file at a time.
    interrupt: Mutex<Option<InterruptHandle>>,
    /// SQLite progress callbacks.
    vm: AtomicU64,
    /// Cumulative input charge.
    input: AtomicU64,
    /// Cumulative output charge.
    output: AtomicU64,
    /// Live scratch reservations.
    memory: Arc<AtomicU64>,
    /// Shared backing storage for anonymous SQLite files.
    temp: AtomicU64,
    /// Live cache reservations.
    retained: Arc<AtomicU64>,
    /// Query-local values. Clear before changing source or statement.
    cache: Mutex<HashMap<Box<[u8]>, CachedBytes>>,
}

/// Operation context for bounded, cooperative host work. Call [`Self::check`]
/// between bounded units of synchronous work. SQLite cannot preempt a callback.
///
/// Musq automatically charges scalar argument payload bytes to input, reserves
/// the Rust argument buffer and charges returned payload bytes to output.
/// Numbers cost eight bytes and SQL NULL costs zero. Callbacks must reserve
/// additional buffers and charge additional I/O and decoding before use.
/// Keep the reservation alive as long as the allocation, including when a
/// callback captures data for a later invocation.
#[derive(Clone)]
pub struct SandboxWork(Arc<Budget>);

impl Debug for SandboxWork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SandboxWork")
            .field("counters", &self.counters())
            .finish_non_exhaustive()
    }
}

impl SandboxWork {
    /// Start the clock before validation or I/O.
    pub(crate) fn new(options: &SandboxQueryOptions) -> Self {
        Self(Arc::new(Budget {
            limits: options.work_limits,
            deadline: Instant::now().checked_add(options.timeout),
            timeout: options.timeout,
            cancellation: options.cancellation.clone().unwrap_or_default(),
            stop: OnceLock::new(),
            interrupt: Mutex::default(),
            vm: AtomicU64::default(),
            input: AtomicU64::default(),
            output: AtomicU64::default(),
            memory: Arc::default(),
            temp: AtomicU64::default(),
            retained: Arc::default(),
            cache: Mutex::default(),
        }))
    }

    /// Return the effective operation limits.
    #[must_use]
    pub fn limits(&self) -> SandboxWorkLimits {
        self.0.limits
    }

    /// Read the work counters without recording query text or data.
    #[must_use]
    pub fn counters(&self) -> SandboxWorkCounters {
        SandboxWorkCounters {
            vm_steps: self.0.vm.load(Ordering::Relaxed),
            input_bytes: self.0.input.load(Ordering::Relaxed),
            output_bytes: self.0.output.load(Ordering::Relaxed),
            memory_bytes: self.0.memory.load(Ordering::Relaxed),
            temp_bytes: self.0.temp.load(Ordering::Relaxed),
            cache_bytes: self.0.retained.load(Ordering::Relaxed),
        }
    }

    /// Return the deadline shared by all SQLite commands.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.0.deadline
    }

    /// Remaining time, or `Duration::MAX` for an unrepresentable deadline.
    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.deadline().map_or(Duration::MAX, |at| {
            at.saturating_duration_since(Instant::now())
        })
    }

    /// Return the first cancellation, timeout or work refusal.
    pub fn check(&self) -> Result<()> {
        if let Some(stop) = self.0.stop.get() {
            return Err(self.stop(*stop));
        }
        if self.0.cancellation.is_cancelled() {
            return Err(self.stop(Stop::Cancelled));
        }
        if self.remaining().is_zero() {
            return Err(self.stop(Stop::Timeout));
        }
        Ok(())
    }

    /// Keep a failure sticky even if a callback catches the returned error.
    fn stop(&self, cause: Stop) -> Error {
        match *self.0.stop.get_or_init(|| cause) {
            Stop::Cancelled => SandboxError::Cancelled,
            Stop::Timeout => return timeout_error(self.0.timeout),
            Stop::Exhausted(resource) => SandboxError::Work(resource),
        }
        .into()
    }

    /// Mark a refusal during a SQLite callback without allocating an
    /// error or waking arbitrary Rust code through a C stack frame.
    pub(crate) fn exhaust(&self, resource: WorkResource) {
        self.0.stop.get_or_init(|| Stop::Exhausted(resource));
    }

    /// An abandoned writer call must stop even when no caller remains to
    /// poll the operation future.
    pub(crate) fn interrupt(&self) {
        self.0.stop.get_or_init(|| Stop::Cancelled);
        if let Some(handle) = self
            .0
            .interrupt
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            handle.interrupt();
        }
        self.clear_cache();
    }

    /// Charge backing storage before an xWrite or xTruncate. The VFS
    /// cannot construct an error or wake user code in the SQLite callback.
    pub(crate) fn acquire_temp(&self, bytes: u64) -> bool {
        let limit = self.0.limits.temp_bytes;
        if self
            .0
            .temp
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|next| *next <= limit)
            })
            .is_err()
        {
            self.exhaust(WorkResource::TempBytes);
            return false;
        }
        true
    }

    /// Release the charge after shrinking or closing a temporary file.
    pub(crate) fn release_temp(&self, bytes: u64) {
        self.0.temp.fetch_sub(bytes, Ordering::Relaxed);
    }

    /// Refuse a failed reservation.
    pub(crate) fn fail(&self, resource: WorkResource) -> Error {
        self.stop(Stop::Exhausted(resource))
    }

    /// Charge the cumulative host input before reading or decoding it.
    pub fn charge_input(&self, bytes: u64) -> Result<()> {
        self.charge(
            &self.0.input,
            bytes,
            self.limits().input_bytes,
            WorkResource::InputBytes,
        )
    }

    /// Charge the cumulative output before producing it.
    pub fn charge_output(&self, bytes: u64) -> Result<()> {
        self.charge(
            &self.0.output,
            bytes,
            self.limits().output_bytes,
            WorkResource::OutputBytes,
        )
    }

    /// Reserve scratch memory before allocating. Drop the guard to release it.
    pub fn reserve(&self, bytes: u64) -> Result<WorkReservation> {
        self.charge(
            &self.0.memory,
            bytes,
            self.limits().memory_bytes,
            WorkResource::MemoryBytes,
        )?;
        Ok(WorkReservation {
            used: self.0.memory.clone(),
            bytes,
        })
    }

    /// Add to the one native reservation held by the growing result.
    pub(crate) fn grow(&self, reservation: &mut WorkReservation, bytes: u64) -> Result<()> {
        assert!(Arc::ptr_eq(&reservation.used, &self.0.memory));
        self.charge(
            &self.0.memory,
            bytes,
            self.limits().memory_bytes,
            WorkResource::MemoryBytes,
        )?;
        // The shared counter includes this reservation, so the checked
        // addition above also bounds the per-result sum.
        reservation.bytes += bytes;
        Ok(())
    }

    /// Add to a counter without overflow or a transient over-reservation.
    fn charge(
        &self,
        used: &AtomicU64,
        bytes: u64,
        limit: u64,
        resource: WorkResource,
    ) -> Result<()> {
        if self.try_charge(used, bytes, limit)? {
            Ok(())
        } else {
            Err(self.fail(resource))
        }
    }

    /// A failed optional charge leaves the counter and the operation intact.
    fn try_charge(&self, used: &AtomicU64, bytes: u64, limit: u64) -> Result<bool> {
        self.check()?;
        Ok(used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(bytes).filter(|v| *v <= limit)
            })
            .is_ok())
    }

    /// Reserve space for a host-owned cache entry without copying its data.
    /// Include keys, values, indexes and overhead in `bytes`. Keep the guard
    /// with the entry. A full cache returns `None`, so the callback can
    /// continue without retaining the result. Cancellation and prior work
    /// refusals still return errors.
    ///
    /// This shares the allowance of [`Self::cache`]. Use one method per entry.
    /// To retain a scratch buffer, replace its scratch guard with this guard.
    pub fn try_reserve_cache(&self, bytes: u64) -> Result<Option<WorkReservation>> {
        if !self.try_charge(&self.0.retained, bytes, self.limits().cache_bytes)? {
            return Ok(None);
        }
        Ok(Some(WorkReservation {
            used: self.0.retained.clone(),
            bytes,
        }))
    }

    /// Return an immutable cached value by a host-scoped key.
    pub fn cached(&self, key: &[u8]) -> Result<Option<CachedBytes>> {
        self.check()?;
        Ok(self
            .0
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned())
    }

    /// Cache bytes for this statement. Include the callback identity and all
    /// access parameters in the key. Reserve the new entry before replacing
    /// the old one. Charge an extra 128 bytes per entry to bound tiny keys.
    pub fn cache(&self, key: &[u8], value: &[u8]) -> Result<()> {
        let bytes = (key.len() as u64)
            .checked_add(value.len() as u64)
            .and_then(|n| n.checked_add(128))
            .ok_or_else(|| self.fail(WorkResource::CacheBytes))?;
        let reservation = self
            .try_reserve_cache(bytes)?
            .ok_or_else(|| self.fail(WorkResource::CacheBytes))?;
        let entry = CachedBytes(Arc::new(Entry {
            value: value.into(),
            _reservation: reservation,
        }));
        self.0
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.into(), entry);
        Ok(())
    }

    /// A fleet shares the counters but never shares a cache across its files.
    pub(crate) fn clear_cache(&self) {
        self.0
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Publish the worker before the first pragma.
    pub(crate) fn attach(&self, handle: InterruptHandle) -> Result<()> {
        *self
            .0
            .interrupt
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(handle);
        self.check()
    }

    /// Count even very short statements. SQLite resets the progress interval
    /// on prepare. Poll the clock less often than the instruction counter.
    pub(crate) fn progress(&self) -> bool {
        let vm = &self.0.vm;
        let current = vm.load(Ordering::Relaxed);
        if current >= self.0.limits.vm_steps {
            self.exhaust(WorkResource::VmSteps);
            return true;
        }
        // The single active SQLite worker owns this counter.
        vm.store(current + 1, Ordering::Relaxed);
        if current.is_multiple_of(256) {
            if self.0.cancellation.is_cancelled() {
                self.0.stop.get_or_init(|| Stop::Cancelled);
            } else if self.remaining().is_zero() {
                self.0.stop.get_or_init(|| Stop::Timeout);
            }
        }
        self.0.stop.get().is_some()
    }

    /// Bound async waits, including hooks that never poll SQLite. Dropping this
    /// future also stops synchronous work on the independent SQLite worker.
    pub(crate) async fn run<T>(&self, task: impl Future<Output = Result<T>>) -> Result<T> {
        self.check()?;
        let mut guard = Waiter(Some(self));
        let timeout = async {
            match self.deadline() {
                Some(at) => sleep_until(at.into()).await,
                None => pending().await,
            }
        };
        // A resource refusal stays sticky while the task closes its worker.
        // Only cancellation or the deadline can cut this wait short.
        let result = tokio::select! {
            biased;
            _ = self.0.cancellation.cancelled() => return Err(self.stop(Stop::Cancelled)),
            () = timeout => return Err(self.stop(Stop::Timeout)),
            result = task => result,
        };
        self.check()?;
        guard.0 = None;
        self.clear_cache();
        result
    }
}

/// An armed waiter stops its worker on cancellation, timeout or drop.
struct Waiter<'a>(Option<&'a SandboxWork>);

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        if let Some(work) = self.0 {
            work.interrupt();
        }
    }
}

/// Format a sandbox query timeout as a compact seconds string (for example
/// `5s` or `0.025s`).
pub fn format_timeout_seconds(timeout: Duration) -> String {
    let secs = timeout.as_secs();
    let nanos = timeout.subsec_nanos();
    if nanos == 0 {
        return format!("{secs}s");
    }
    let frac = format!("{nanos:09}");
    format!("{secs}.{}s", frac.trim_end_matches('0'))
}

/// Return the error of a query that ran out of `timeout`.
pub fn timeout_error(timeout: Duration) -> Error {
    Error::Sandbox(SandboxError::Timeout(format!(
        "query timed out after {}",
        format_timeout_seconds(timeout)
    )))
}

#[cfg(test)]
mod tests {
    use tokio::time::timeout;

    use super::*;

    #[test]
    fn reservations_release_and_cumulative_refusals_are_sticky() -> anyhow::Result<()> {
        let work = SandboxWork::new(&SandboxQueryOptions::new().work_limits(SandboxWorkLimits {
            input_bytes: u64::MAX,
            output_bytes: 2,
            memory_bytes: 3,
            cache_bytes: 130,
            ..SandboxWorkLimits::default()
        }));
        work.charge_input(u64::MAX)?;
        work.charge_output(2)?;
        let scratch = work.reserve(3)?;
        assert_eq!(work.counters().memory_bytes, 3);
        drop(scratch);
        assert_eq!(work.counters().memory_bytes, 0);
        work.cache(b"k", b"v")?;
        let cached = work.cached(b"k")?.expect("cached value");
        assert_eq!(cached.as_ref(), b"v");
        work.clear_cache();
        assert!(work.cached(b"k")?.is_none());
        assert_eq!(work.counters().cache_bytes, 130);
        drop(cached);
        assert_eq!(work.counters().cache_bytes, 0);
        for refused in [work.charge_input(1), work.charge_output(0), work.check()] {
            assert!(matches!(
                refused,
                Err(Error::Sandbox(SandboxError::Work(WorkResource::InputBytes)))
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_stalled_waiter_keeps_the_first_refusal_at_the_deadline() -> anyhow::Result<()> {
        // The deadline bounds a hook that ignores its refusal. A cooperative
        // hook gets time to release its resources and close the connection.
        let work = SandboxWork::new(&SandboxQueryOptions::new().timeout(Duration::from_millis(50)));
        let task = work.run(async {
            assert!(work.charge_output(u64::MAX).is_err());
            pending::<Result<()>>().await
        });
        let result = timeout(Duration::from_secs(1), task).await?;
        assert!(matches!(
            result,
            Err(Error::Sandbox(SandboxError::Work(
                WorkResource::OutputBytes
            )))
        ));
        Ok(())
    }

    #[test]
    fn optional_cache_reservations_share_space_and_can_miss() -> anyhow::Result<()> {
        let token = SandboxCancellation::new();
        let options = SandboxQueryOptions::new()
            .cancellation(token.clone())
            .work_limits(SandboxWorkLimits {
                cache_bytes: 134,
                ..SandboxWorkLimits::default()
            });
        let work = SandboxWork::new(&options);
        work.cache(b"k", b"v")?;
        assert!(work.try_reserve_cache(u64::MAX)?.is_none());
        let guard = work.try_reserve_cache(4)?.expect("exact fit");
        assert_eq!(work.counters().cache_bytes, 134);
        assert_eq!(work.counters().memory_bytes, 0);
        assert!(work.try_reserve_cache(1)?.is_none());
        work.check()?;
        drop(guard);
        assert_eq!(work.counters().cache_bytes, 130);
        work.clear_cache();
        assert_eq!(work.counters().cache_bytes, 0);
        token.cancel();
        assert!(matches!(
            work.try_reserve_cache(1),
            Err(Error::Sandbox(SandboxError::Cancelled))
        ));
        Ok(())
    }

    #[test]
    fn each_failed_reservation_identifies_its_own_resource() {
        let options = SandboxQueryOptions::new().work_limits(SandboxWorkLimits {
            output_bytes: 1,
            memory_bytes: 1,
            cache_bytes: 129,
            ..SandboxWorkLimits::default()
        });
        assert!(matches!(
            SandboxWork::new(&options).charge_output(2),
            Err(Error::Sandbox(SandboxError::Work(
                WorkResource::OutputBytes
            )))
        ));
        assert!(matches!(
            SandboxWork::new(&options).reserve(2),
            Err(Error::Sandbox(SandboxError::Work(
                WorkResource::MemoryBytes
            )))
        ));
        assert!(matches!(
            SandboxWork::new(&options).cache(b"k", b"v"),
            Err(Error::Sandbox(SandboxError::Work(WorkResource::CacheBytes)))
        ));
    }
}
