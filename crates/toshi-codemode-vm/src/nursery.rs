//! VM-native structured concurrency (`CallNursery`) for host tool calls.

use std::num::NonZeroUsize;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::budget::{ByteBudget, FuelBudget};
use crate::error::VmError;
use crate::host::Label;

#[cfg(test)]
mod tests;

/// Monotonic identifier for a host tool call issued by a VM run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CallId(pub u64);

impl CallId {
    pub(crate) fn index(self) -> Option<usize> {
        usize::try_from(self.0.checked_sub(1)?).ok()
    }
}

/// Authoritative effect classification supplied by the host for each tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EffectClass {
    /// Side-effect-free read/search/stat; safe to cancel immediately on sibling failure.
    PureRead,
    /// Local filesystem/state mutation (`edit`, `write`, `patch`, `delete`, `move`).
    Mutating,
    /// Shell or subprocess execution.
    Exec,
    /// Outbound network or remote MCP invocation.
    Network,
    /// Subagent or background task creation.
    Spawn,
    /// Interactive human confirmation / prompt.
    Ask,
}

impl EffectClass {
    /// Whether this effect can be aborted immediately without risking an unreported local mutation.
    #[must_use]
    pub const fn cancel_immediately(self) -> bool {
        matches!(self, Self::PureRead | Self::Ask)
    }

    /// Whether this effect should enter the bounded quiesce/drain barrier on failure or exit.
    #[must_use]
    pub const fn needs_mutation_drain(self) -> bool {
        matches!(
            self,
            Self::Mutating | Self::Exec | Self::Network | Self::Spawn
        )
    }
}

/// Lifecycle state of a registered host call inside [`CallNursery`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallDisposition {
    /// Registered in VM but never dispatched to the host.
    Queued,
    /// Dispatched to the host and currently in flight.
    InFlight,
    /// Aborted before the host ever started executing it.
    NeverDispatched,
    /// Host confirmed completion before script termination.
    Completed,
    /// Host returned an error before script termination.
    Failed,
    /// Cancelled before completion (no mutation committed).
    Cancelled,
    /// Active mutating call did not settle within the bounded quiesce window.
    OutcomeUnknown,
}

/// Pending host invocation handed to the embedding executor in [`WaitSet`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingCall {
    pub id: CallId,
    pub tool: String,
    pub args: JsonValue,
    pub args_label: Label,
    pub effect: EffectClass,
}

/// Set of host calls the VM is currently suspended on.
#[derive(Debug, Clone, Default)]
pub struct WaitSet {
    /// Newly queued calls ready for the host to dispatch.
    pub to_dispatch: Vec<PendingCall>,
    /// In-flight calls the VM is requesting the host to cancel immediately.
    pub to_cancel: Vec<CallId>,
    /// In-flight mutating calls currently inside the bounded quiesce barrier.
    pub draining: Vec<CallId>,
}

/// Single entry in a [`DrainReport`] emitted when a run finishes or fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainEntry {
    pub id: CallId,
    pub tool: String,
    pub effect: EffectClass,
    pub disposition: CallDisposition,
    pub awaited: bool,
}

/// Structured receipt of every host call registered during a run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainReport {
    pub entries: Vec<DrainEntry>,
}

impl DrainReport {
    /// Returns true if any mutating/exec/network/spawn call settled with `Completed`.
    #[must_use]
    pub fn has_completed_mutations(&self) -> bool {
        self.entries
            .iter()
            .any(|e| e.effect.needs_mutation_drain() && e.disposition == CallDisposition::Completed)
    }

    /// Returns true if any call finished with `OutcomeUnknown`.
    #[must_use]
    pub fn has_unknown_outcomes(&self) -> bool {
        self.entries
            .iter()
            .any(|e| e.disposition == CallDisposition::OutcomeUnknown)
    }

    /// Returns true if any mutating call was spawned without being awaited before script exit.
    #[must_use]
    pub fn has_unawaited_mutations(&self) -> bool {
        self.unawaited_mutations().next().is_some()
    }

    /// Unawaited side effects in registration order, including settled calls.
    pub fn unawaited_mutations(&self) -> impl Iterator<Item = &DrainEntry> {
        self.entries
            .iter()
            .filter(|e| e.effect.needs_mutation_drain() && !e.awaited)
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Links {
    prev: Option<NonZeroUsize>,
    next: Option<NonZeroUsize>,
}

#[derive(Debug, Default, Clone, Copy)]
struct SlotList {
    head: Option<NonZeroUsize>,
    tail: Option<NonZeroUsize>,
    len: usize,
}

#[derive(Debug, Clone)]
struct NurserySlot {
    call: PendingCall,
    disposition: CallDisposition,
    awaited: bool,
    deadline_ms: Option<u64>,
    // Scratch membership for a single sibling cancellation request.
    selected: bool,
    // Intrusive link in CallNursery::{queued, in_flight} (mutually exclusive).
    active: Links,
    // Intrusive link in CallNursery::draining (present iff deadline_ms.is_some()).
    drain: Links,
}

fn active_links(slot: &mut NurserySlot) -> &mut Links {
    &mut slot.active
}

fn drain_links(slot: &mut NurserySlot) -> &mut Links {
    &mut slot.drain
}

fn list_push_back(
    slots: &mut [NurserySlot],
    list: &mut SlotList,
    idx: usize,
    links: fn(&mut NurserySlot) -> &mut Links,
) {
    let Some(tok) = NonZeroUsize::new(idx.saturating_add(1)) else {
        return;
    };
    let tail = list.tail;
    let node = links(&mut slots[idx]);
    node.prev = tail;
    node.next = None;
    if let Some(tail_tok) = tail {
        links(&mut slots[tail_tok.get() - 1]).next = Some(tok);
    } else {
        list.head = Some(tok);
    }
    list.tail = Some(tok);
    list.len += 1;
}

fn list_remove(
    slots: &mut [NurserySlot],
    list: &mut SlotList,
    idx: usize,
    links: fn(&mut NurserySlot) -> &mut Links,
) {
    let (prev, next) = {
        let node = links(&mut slots[idx]);
        let pair = (node.prev, node.next);
        node.prev = None;
        node.next = None;
        pair
    };
    if let Some(prev_tok) = prev {
        links(&mut slots[prev_tok.get() - 1]).next = next;
    } else {
        list.head = next;
    }
    if let Some(next_tok) = next {
        links(&mut slots[next_tok.get() - 1]).prev = prev;
    } else {
        list.tail = prev;
    }
    list.len -= 1;
}

/// Tracks every host call owned by a single VM run and enforces structured cancellation/drain.
#[derive(Debug, Default)]
pub struct CallNursery {
    // IDs are consecutive, one-based and never removed during a run.
    slots: Vec<NurserySlot>,
    // Active intrusive FIFO lists avoid scanning historical settled calls.
    queued: SlotList,
    in_flight: SlotList,
    draining: SlotList,
    quiesce_ms: Option<u64>,
}

impl CallNursery {
    /// Creates an empty nursery.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn slot_index(&self, id: CallId) -> Result<usize, VmError> {
        let idx = id.index().ok_or(VmError::UnknownCall(id.0))?;
        if idx >= self.slots.len() {
            return Err(VmError::UnknownCall(id.0));
        }
        Ok(idx)
    }

    fn transition_to_terminal(&mut self, idx: usize, disposition: CallDisposition) {
        match self.slots[idx].disposition {
            CallDisposition::Queued => {
                list_remove(&mut self.slots, &mut self.queued, idx, active_links);
            }
            CallDisposition::InFlight => {
                list_remove(&mut self.slots, &mut self.in_flight, idx, active_links);
                if self.slots[idx].deadline_ms.take().is_some() {
                    list_remove(&mut self.slots, &mut self.draining, idx, drain_links);
                }
            }
            _ => return,
        }
        self.slots[idx].disposition = disposition;
    }

    fn set_deadline(&mut self, idx: usize, deadline: u64) {
        let prev = self.slots[idx].deadline_ms;
        self.slots[idx].deadline_ms = Some(prev.unwrap_or(deadline).min(deadline));
        if prev.is_none() {
            list_push_back(&mut self.slots, &mut self.draining, idx, drain_links);
        }
    }

    fn expire_slot(&mut self, idx: usize, now_ms: u64) {
        if self.slots[idx]
            .deadline_ms
            .is_some_and(|deadline| now_ms >= deadline)
        {
            self.transition_to_terminal(idx, CallDisposition::OutcomeUnknown);
        }
    }

    fn clear_selected(&mut self, ids: &[CallId]) {
        for &id in ids {
            if let Some(idx) = id.index()
                && let Some(slot) = self.slots.get_mut(idx)
            {
                slot.selected = false;
            }
        }
    }

    /// Registers an owned, already byte-budgeted argument payload. Dispatch moves
    /// that payload rather than recursively cloning JSON supplied by the script.
    pub fn try_register(
        &mut self,
        tool: &str,
        args: JsonValue,
        args_label: Label,
        effect: EffectClass,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<CallId, VmError> {
        fuel.consume(1 + tool.len() as u64)?;
        let mut budget = bytes.clone();
        let name = budget.copy(tool)?;
        budget.grow_vec(&mut self.slots, 1)?;
        *bytes = budget;
        Ok(self.register(name, args, args_label, effect))
    }

    /// Build the complete dispatch batch before changing any call state.
    pub fn try_take_dispatchable(
        &mut self,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<Vec<PendingCall>, VmError> {
        fuel.consume(1 + 2 * self.queued.len as u64)?;
        let mut budget = bytes.clone();
        let mut batch = Vec::new();
        budget.try_reserve_vec(&mut batch, self.queued.len)?;
        let mut cur = self.queued.head;
        while let Some(tok) = cur {
            let slot = &self.slots[tok.get() - 1];
            cur = slot.active.next;
            let call = &slot.call;
            fuel.consume(1 + call.tool.len() as u64)?;
            batch.push(PendingCall {
                id: call.id,
                tool: budget.copy(&call.tool)?,
                args: JsonValue::Null,
                args_label: call.args_label,
                effect: call.effect,
            });
        }
        for call in &mut batch {
            let Some(tok) = self.queued.head else {
                break;
            };
            let idx = tok.get() - 1;
            list_remove(&mut self.slots, &mut self.queued, idx, active_links);
            list_push_back(&mut self.slots, &mut self.in_flight, idx, active_links);
            call.args = self.slots[idx].call.args.take();
            self.slots[idx].disposition = CallDisposition::InFlight;
        }
        *bytes = budget;
        Ok(batch)
    }

    /// Current receipt state, including calls cancelled by a sibling.
    #[must_use]
    pub fn disposition(&self, id: CallId) -> Option<CallDisposition> {
        self.slots.get(id.index()?).map(|slot| slot.disposition)
    }

    pub(crate) fn has_queued_calls(&self, fuel: &mut FuelBudget) -> Result<bool, VmError> {
        fuel.consume(1)?;
        Ok(self.queued.len > 0)
    }

    pub(crate) fn has_active_calls(&self, fuel: &mut FuelBudget) -> Result<bool, VmError> {
        fuel.consume(1)?;
        Ok(!self.is_idle())
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.queued.len == 0 && self.in_flight.len == 0
    }

    fn slot_mut(&mut self, id: CallId) -> Result<&mut NurserySlot, VmError> {
        id.index()
            .and_then(|i| self.slots.get_mut(i))
            .ok_or(VmError::UnknownCall(id.0))
    }

    /// Accept a host result only once and strictly before its deadline, even
    /// when the executor has not polled the barrier yet.
    pub fn try_settle(
        &mut self,
        id: CallId,
        ok: bool,
        now_ms: u64,
        fuel: &mut FuelBudget,
    ) -> Result<bool, VmError> {
        fuel.consume(1)?;
        let idx = self.slot_index(id)?;
        self.expire_slot(idx, now_ms);
        if self.slots[idx].disposition != CallDisposition::InFlight {
            return Ok(false);
        }
        self.transition_to_terminal(
            idx,
            if ok {
                CallDisposition::Completed
            } else {
                CallDisposition::Failed
            },
        );
        Ok(true)
    }

    /// Configure future quiesce windows (default 250 ms). All timestamps
    /// supplied by the executor must use the same monotonic millisecond clock.
    pub fn set_quiesce_ms(&mut self, window_ms: u64) {
        self.quiesce_ms = Some(window_ms);
    }

    /// Earliest wake-up for the executor, or none if no mutations are draining.
    #[must_use]
    pub fn next_deadline_ms(&self) -> Option<u64> {
        let mut earliest: Option<u64> = None;
        let mut cur = self.draining.head;
        while let Some(tok) = cur {
            let slot = &self.slots[tok.get() - 1];
            cur = slot.drain.next;
            if let Some(deadline) = slot.deadline_ms {
                earliest = Some(earliest.map_or(deadline, |best| best.min(deadline)));
            }
        }
        earliest
    }

    fn quiesce_deadline(&self, now_ms: u64, remaining_ms: u64) -> u64 {
        now_ms.saturating_add(remaining_ms.min(self.quiesce_ms.unwrap_or(250)))
    }

    /// Abort only the supplied siblings. Repeated IDs are harmless; an unknown
    /// ID rejects the entire request. Existing deadlines can only shorten.
    pub fn try_cancel_siblings(
        &mut self,
        ids: &[CallId],
        now_ms: u64,
        remaining_ms: u64,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<WaitSet, VmError> {
        fuel.consume(1 + 2 * ids.len() as u64)?;
        for &id in ids {
            self.slot_index(id)?;
        }
        let deadline = self.quiesce_deadline(now_ms, remaining_ms);
        // Stage notifications first: a failed reservation must not lose a
        // cancellation that the executor has not yet received.
        let mut budget = bytes.clone();
        let mut wait = WaitSet::default();
        let stage = (|| {
            for &id in ids {
                let idx = self.slot_index(id)?;
                let slot = &mut self.slots[idx];
                if slot.selected {
                    continue;
                }
                slot.selected = true;
                if slot.disposition == CallDisposition::InFlight {
                    if slot.call.effect.cancel_immediately() {
                        budget.push(&mut wait.to_cancel, slot.call.id)?;
                    } else if slot.deadline_ms.unwrap_or(deadline).min(deadline) > now_ms {
                        budget.push(&mut wait.draining, slot.call.id)?;
                    }
                }
            }
            Ok(())
        })();
        if let Err(err) = stage {
            self.clear_selected(ids);
            return Err(err);
        }
        for &id in ids {
            let Some(idx) = id.index() else {
                continue;
            };
            if !self.slots[idx].selected {
                continue;
            }
            self.slots[idx].selected = false;
            match self.slots[idx].disposition {
                CallDisposition::Queued => {
                    self.transition_to_terminal(idx, CallDisposition::NeverDispatched);
                }
                CallDisposition::InFlight if self.slots[idx].call.effect.cancel_immediately() => {
                    self.transition_to_terminal(idx, CallDisposition::Cancelled);
                }
                CallDisposition::InFlight => {
                    self.set_deadline(idx, deadline);
                    self.expire_slot(idx, now_ms);
                }
                _ => {}
            }
        }
        *bytes = budget;
        Ok(wait)
    }

    /// Begin shutdown, capping quiescence by the remaining run time.
    pub fn try_begin_shutdown_drain(
        &mut self,
        now_ms: u64,
        remaining_ms: u64,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<WaitSet, VmError> {
        fuel.consume(1 + 2 * (self.queued.len + self.in_flight.len) as u64)?;
        let deadline = self.quiesce_deadline(now_ms, remaining_ms);
        let mut budget = bytes.clone();
        let mut wait = WaitSet::default();
        let mut cur = self.in_flight.head;
        while let Some(tok) = cur {
            let slot = &self.slots[tok.get() - 1];
            cur = slot.active.next;
            if slot.call.effect.cancel_immediately() {
                budget.push(&mut wait.to_cancel, slot.call.id)?;
            } else if slot.deadline_ms.unwrap_or(deadline).min(deadline) > now_ms {
                budget.push(&mut wait.draining, slot.call.id)?;
            }
        }
        while let Some(tok) = self.queued.head {
            self.transition_to_terminal(tok.get() - 1, CallDisposition::NeverDispatched);
        }
        let mut cur = self.in_flight.head;
        while let Some(tok) = cur {
            let idx = tok.get() - 1;
            cur = self.slots[idx].active.next;
            if self.slots[idx].call.effect.cancel_immediately() {
                self.transition_to_terminal(idx, CallDisposition::Cancelled);
            } else {
                self.set_deadline(idx, deadline);
                self.expire_slot(idx, now_ms);
            }
        }
        *bytes = budget;
        Ok(wait)
    }

    /// Advance existing barriers without cancelling unrelated calls.
    pub fn try_poll_drain(
        &mut self,
        now_ms: u64,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<WaitSet, VmError> {
        fuel.consume(1 + 2 * self.draining.len as u64)?;
        let mut budget = bytes.clone();
        let mut wait = WaitSet::default();
        let mut cur = self.draining.head;
        while let Some(tok) = cur {
            let slot = &self.slots[tok.get() - 1];
            cur = slot.drain.next;
            if slot.disposition == CallDisposition::InFlight
                && !slot.call.effect.cancel_immediately()
                && slot.deadline_ms.is_some_and(|deadline| deadline > now_ms)
            {
                budget.push(&mut wait.draining, slot.call.id)?;
            }
        }
        let mut cur = self.draining.head;
        while let Some(tok) = cur {
            let idx = tok.get() - 1;
            cur = self.slots[idx].drain.next;
            self.expire_slot(idx, now_ms);
        }
        *bytes = budget;
        Ok(wait)
    }

    /// After shutdown begins, return a complete report once no calls are
    /// outstanding. Never force a mutation to unknown before its deadline.
    pub fn try_finish_drain(
        &mut self,
        now_ms: u64,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<Option<DrainReport>, VmError> {
        fuel.consume(1 + self.draining.len as u64)?;
        let mut cur = self.draining.head;
        while let Some(tok) = cur {
            let idx = tok.get() - 1;
            cur = self.slots[idx].drain.next;
            self.expire_slot(idx, now_ms);
        }
        if self.queued.len > 0 || self.in_flight.len > 0 {
            return Ok(None);
        }
        let mut budget = bytes.clone();
        let mut entries = Vec::new();
        budget.try_reserve_vec(&mut entries, self.slots.len())?;
        for slot in &self.slots {
            fuel.consume(1 + slot.call.tool.len() as u64)?;
            entries.push(DrainEntry {
                id: slot.call.id,
                tool: budget.copy(&slot.call.tool)?,
                effect: slot.call.effect,
                disposition: slot.disposition,
                awaited: slot.awaited,
            });
        }
        *bytes = budget;
        Ok(Some(DrainReport { entries }))
    }

    /// Registers a new host call in `Queued` state.
    pub fn register(
        &mut self,
        tool: impl Into<String>,
        args: JsonValue,
        args_label: Label,
        effect: EffectClass,
    ) -> CallId {
        let idx = self.slots.len();
        let id = CallId(idx as u64 + 1);
        let call = PendingCall {
            id,
            tool: tool.into(),
            args,
            args_label,
            effect,
        };
        self.slots.push(NurserySlot {
            call,
            disposition: CallDisposition::Queued,
            awaited: false,
            deadline_ms: None,
            selected: false,
            active: Links::default(),
            drain: Links::default(),
        });
        list_push_back(&mut self.slots, &mut self.queued, idx, active_links);
        id
    }

    /// Marks a call as explicitly awaited by user script code.
    pub fn mark_awaited(&mut self, id: CallId) -> Result<(), VmError> {
        let slot = self.slot_mut(id)?;
        slot.awaited = true;
        Ok(())
    }

    /// Transitions all `Queued` calls to `InFlight` and returns them for host dispatch.
    pub fn take_dispatchable(&mut self) -> Vec<PendingCall> {
        let mut out = Vec::with_capacity(self.queued.len);
        while let Some(tok) = self.queued.head {
            let idx = tok.get() - 1;
            list_remove(&mut self.slots, &mut self.queued, idx, active_links);
            list_push_back(&mut self.slots, &mut self.in_flight, idx, active_links);
            let slot = &mut self.slots[idx];
            slot.disposition = CallDisposition::InFlight;
            out.push(slot.call.clone());
        }
        out
    }

    /// Records definitive settlement from the host for an in-flight call.
    /// Does not clobber an already terminal disposition.
    pub fn settle(&mut self, id: CallId, ok: bool) -> Result<(), VmError> {
        let idx = self.slot_index(id)?;
        if matches!(
            self.slots[idx].disposition,
            CallDisposition::InFlight | CallDisposition::Queued
        ) {
            self.transition_to_terminal(
                idx,
                if ok {
                    CallDisposition::Completed
                } else {
                    CallDisposition::Failed
                },
            );
        }
        Ok(())
    }

    /// Triggers sibling abort / shutdown barrier:
    /// - `Queued` -> `NeverDispatched`
    /// - `InFlight` `PureRead`/`Ask` -> `Cancelled` (added to `WaitSet::to_cancel`)
    /// - `InFlight` `Mutating`/`Exec`/`Network`/`Spawn` -> returned in `WaitSet::draining` for bounded quiesce
    pub fn begin_shutdown_drain(&mut self) -> WaitSet {
        let mut wait = WaitSet::default();
        while let Some(tok) = self.queued.head {
            self.transition_to_terminal(tok.get() - 1, CallDisposition::NeverDispatched);
        }
        let mut cur = self.in_flight.head;
        while let Some(tok) = cur {
            let idx = tok.get() - 1;
            cur = self.slots[idx].active.next;
            let id = self.slots[idx].call.id;
            if self.slots[idx].call.effect.cancel_immediately() {
                self.transition_to_terminal(idx, CallDisposition::Cancelled);
                wait.to_cancel.push(id);
            } else {
                wait.draining.push(id);
            }
        }
        wait
    }

    /// Finalizes any remaining in-flight calls after the quiesce deadline expires as `OutcomeUnknown`
    /// and returns the complete [`DrainReport`].
    pub fn finish_drain(&mut self) -> DrainReport {
        while let Some(tok) = self.queued.head {
            self.transition_to_terminal(tok.get() - 1, CallDisposition::NeverDispatched);
        }
        while let Some(tok) = self.in_flight.head {
            let idx = tok.get() - 1;
            let next = if self.slots[idx].call.effect.cancel_immediately() {
                CallDisposition::Cancelled
            } else {
                CallDisposition::OutcomeUnknown
            };
            self.transition_to_terminal(idx, next);
        }
        let mut entries = Vec::with_capacity(self.slots.len());
        for slot in &self.slots {
            entries.push(DrainEntry {
                id: slot.call.id,
                tool: slot.call.tool.clone(),
                effect: slot.call.effect,
                disposition: slot.disposition,
                awaited: slot.awaited,
            });
        }
        DrainReport { entries }
    }
}
