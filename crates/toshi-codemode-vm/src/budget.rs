//! Daemon-safe heap byte and instruction fuel accounting.

use crate::error::VmError;
use std::time::{Duration, Instant};

/// Default maximum heap bytes allowed per VM instance (64 MiB).
pub const DEFAULT_MAX_HEAP_BYTES: usize = 64 * 1024 * 1024;

/// Default instruction fuel budget per run.
pub const DEFAULT_MAX_FUEL: u64 = 50_000_000;

/// Strict byte budget guarding dynamic allocations inside a VM instance.
#[derive(Debug, Clone)]
pub struct ByteBudget {
    limit: usize,
    used: usize,
}

impl ByteBudget {
    /// Creates a new byte budget with the given hard ceiling.
    #[must_use]
    pub const fn new(limit: usize) -> Self {
        Self { limit, used: 0 }
    }

    /// Maximum bytes permitted by this budget.
    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }

    /// Currently accounted live bytes.
    #[must_use]
    pub const fn used(&self) -> usize {
        self.used
    }

    /// Remaining bytes before [`VmError::OutOfMemory`].
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.used)
    }

    /// Charges `bytes` against the budget, failing closed if the ceiling would be exceeded.
    pub fn try_alloc(&mut self, bytes: usize) -> Result<(), VmError> {
        let next = self.used.checked_add(bytes).ok_or(VmError::OutOfMemory {
            requested: bytes,
            used: self.used,
            limit: self.limit,
        })?;
        if next > self.limit {
            return Err(VmError::OutOfMemory {
                requested: bytes,
                used: self.used,
                limit: self.limit,
            });
        }
        self.used = next;
        Ok(())
    }

    /// Releases previously charged bytes (e.g., after garbage collection or buffer drop).
    pub fn release(&mut self, bytes: usize) {
        self.used = self.used.saturating_sub(bytes);
    }

    /// Fallibly reserves `additional` elements in `vec`, enforcing both [`ByteBudget`] and allocator limits.
    pub fn try_reserve_vec<T>(
        &mut self,
        vec: &mut Vec<T>,
        additional: usize,
    ) -> Result<(), VmError> {
        let bytes =
            additional
                .checked_mul(std::mem::size_of::<T>())
                .ok_or(VmError::OutOfMemory {
                    requested: usize::MAX,
                    used: self.used,
                    limit: self.limit,
                })?;
        self.try_alloc(bytes)?;
        if vec.try_reserve_exact(additional).is_err() {
            self.release(bytes);
            return Err(VmError::OutOfMemory {
                requested: bytes,
                used: self.used,
                limit: self.limit,
            });
        }
        Ok(())
    }

    /// Fallibly reserves `additional` bytes in `string`, enforcing both [`ByteBudget`] and allocator limits.
    pub fn try_reserve_string(
        &mut self,
        string: &mut String,
        additional: usize,
    ) -> Result<(), VmError> {
        self.try_alloc(additional)?;
        if string.try_reserve_exact(additional).is_err() {
            self.release(additional);
            return Err(VmError::OutOfMemory {
                requested: additional,
                used: self.used,
                limit: self.limit,
            });
        }
        Ok(())
    }

    // Host reservations charge each request. Internal buffers instead own
    // their capacity until GC or drop, and only pay for capacity increases.
    fn growth(
        &mut self,
        len: usize,
        cap: usize,
        additional: usize,
        width: usize,
    ) -> Result<(usize, usize), VmError> {
        let overflow = VmError::OutOfMemory {
            requested: usize::MAX,
            used: self.used,
            limit: self.limit,
        };
        let needed = len
            .checked_add(additional)
            .ok_or_else(|| overflow.clone())?;
        if needed <= cap {
            return Ok((0, 0));
        }
        let doubled = cap.saturating_mul(2);
        let target = if (doubled - cap).saturating_mul(width) <= self.remaining() {
            needed.max(doubled)
        } else {
            needed
        };
        let bytes = (target - cap).checked_mul(width).ok_or(overflow)?;
        self.try_alloc(bytes)?;
        Ok((target - len, bytes))
    }
    fn allocation_failed(&mut self, bytes: usize) -> VmError {
        self.release(bytes);
        VmError::OutOfMemory {
            requested: bytes,
            used: self.used,
            limit: self.limit,
        }
    }
    pub(crate) fn grow_vec<T>(
        &mut self,
        vec: &mut Vec<T>,
        additional: usize,
    ) -> Result<(), VmError> {
        let (extra, bytes) = self.growth(vec.len(), vec.capacity(), additional, size_of::<T>())?;
        vec.try_reserve_exact(extra)
            .map_err(|_| self.allocation_failed(bytes))
    }
    pub(crate) fn grow_string(
        &mut self,
        string: &mut String,
        additional: usize,
    ) -> Result<(), VmError> {
        let (extra, bytes) = self.growth(string.len(), string.capacity(), additional, 1)?;
        string
            .try_reserve_exact(extra)
            .map_err(|_| self.allocation_failed(bytes))
    }
    #[inline(always)]
    pub(crate) fn push<T>(&mut self, values: &mut Vec<T>, value: T) -> Result<(), VmError> {
        if values.len() < values.capacity() {
            values.push(value);
            return Ok(());
        }
        self.grow_and_push(values, value)
    }

    #[cold]
    fn grow_and_push<T>(&mut self, values: &mut Vec<T>, value: T) -> Result<(), VmError> {
        self.grow_vec(values, 1)?;
        values.push(value);
        Ok(())
    }
    pub(crate) fn copy(&mut self, text: &str) -> Result<String, VmError> {
        let mut result = String::new();
        self.try_reserve_string(&mut result, text.len())?;
        result.push_str(text);
        Ok(result)
    }
}

impl Default for ByteBudget {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_HEAP_BYTES)
    }
}

/// Deterministic instruction and builtin-work fuel budget.
#[derive(Debug, Clone)]
pub struct FuelBudget {
    limit: u64,
    consumed: u64,
    deadline: Option<Instant>,
    next_check: u64,
    cpu_budget: Option<Duration>,
    active: Duration,
    started: Option<Instant>,
}

impl FuelBudget {
    /// Creates a new fuel budget with the given ceiling.
    #[must_use]
    pub const fn new(limit: u64) -> Self {
        Self {
            limit,
            consumed: 0,
            deadline: None,
            next_check: u64::MAX,
            cpu_budget: None,
            active: Duration::ZERO,
            started: None,
        }
    }

    pub(crate) fn set_deadline(&mut self, deadline: Option<std::time::Instant>) {
        self.deadline = deadline;
        self.next_check = 0;
    }

    /// Limit time spent driving execution, excluding time between steps.
    pub fn set_cpu_budget(&mut self, budget: Option<Duration>) {
        self.cpu_budget = budget;
        self.next_check = 0;
    }

    pub(crate) fn begin_slice(&mut self) {
        self.started = self.cpu_budget.map(|_| Instant::now());
    }

    pub(crate) fn end_slice(&mut self) {
        if let Some(started) = self.started.take() {
            self.active = self.active.saturating_add(started.elapsed());
        }
    }

    pub(crate) fn check_time(&mut self) -> Result<(), VmError> {
        if self.deadline.is_none() && self.started.is_none() {
            self.next_check = u64::MAX;
            return Ok(());
        }
        let now = Instant::now();
        if self.deadline.is_some_and(|t| now >= t)
            || self
                .started
                .zip(self.cpu_budget)
                .is_some_and(|(start, limit)| {
                    self.active.saturating_add(now.duration_since(start)) >= limit
                })
        {
            return Err(VmError::DeadlineExceeded);
        }
        self.next_check = self.consumed.saturating_add(2048);
        Ok(())
    }

    /// Total fuel ceiling.
    #[must_use]
    pub const fn limit(&self) -> u64 {
        self.limit
    }

    /// Total fuel consumed so far.
    #[must_use]
    pub const fn consumed(&self) -> u64 {
        self.consumed
    }

    /// Remaining fuel units.
    #[must_use]
    pub const fn remaining(&self) -> u64 {
        self.limit.saturating_sub(self.consumed)
    }

    // Leave the instruction that triggers a time check to consume(1): the
    // clock must be checked *before* that instruction, even on exhaustion.
    #[inline]
    pub(crate) fn dispatch_budget(&self, slice_left: u64) -> u64 {
        slice_left.min(self.remaining()).min(
            self.next_check
                .saturating_sub(self.consumed)
                .saturating_sub(1),
        )
    }

    /// Consumes `cost` fuel units, returning [`VmError::FuelExhausted`] when depleted.
    pub fn consume(&mut self, cost: u64) -> Result<(), VmError> {
        if self.consumed.saturating_add(cost) >= self.next_check {
            self.check_time()?;
        }
        let next = self
            .consumed
            .checked_add(cost)
            .ok_or(VmError::FuelExhausted {
                consumed: self.consumed,
                limit: self.limit,
            })?;
        if next > self.limit {
            self.consumed = self.limit;
            return Err(VmError::FuelExhausted {
                consumed: self.limit,
                limit: self.limit,
            });
        }
        self.consumed = next;
        Ok(())
    }

    /// Consumes fuel proportional to a linear bulk byte scan (1 fuel per 16 bytes, rounded up).
    pub fn consume_bytes(&mut self, bytes: usize) -> Result<(), VmError> {
        self.consume((bytes as u64).div_ceil(16))
    }
}

impl Default for FuelBudget {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_FUEL)
    }
}
