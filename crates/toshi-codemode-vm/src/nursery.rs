//! VM-native structured concurrency (`CallNursery`) for host tool calls.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::error::VmError;
use crate::host::Label;

/// Monotonic identifier for a host tool call issued by a VM run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CallId(pub u64);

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
        matches!(self, Self::Mutating | Self::Exec | Self::Network | Self::Spawn)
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
        self.entries
            .iter()
            .any(|e| e.effect.needs_mutation_drain() && !e.awaited)
    }
}

#[derive(Debug, Clone)]
struct NurserySlot {
    call: PendingCall,
    disposition: CallDisposition,
    awaited: bool,
}

/// Tracks every host call owned by a single VM run and enforces structured cancellation/drain.
#[derive(Debug, Default)]
pub struct CallNursery {
    next_id: u64,
    slots: IndexMap<CallId, NurserySlot>,
}

impl CallNursery {
    /// Creates an empty nursery.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a new host call in `Queued` state.
    pub fn register(
        &mut self,
        tool: impl Into<String>,
        args: JsonValue,
        args_label: Label,
        effect: EffectClass,
    ) -> CallId {
        self.next_id += 1;
        let id = CallId(self.next_id);
        let call = PendingCall {
            id,
            tool: tool.into(),
            args,
            args_label,
            effect,
        };
        self.slots.insert(
            id,
            NurserySlot {
                call,
                disposition: CallDisposition::Queued,
                awaited: false,
            },
        );
        id
    }

    /// Marks a call as explicitly awaited by user script code.
    pub fn mark_awaited(&mut self, id: CallId) -> Result<(), VmError> {
        let slot = self.slots.get_mut(&id).ok_or(VmError::UnknownCall(id.0))?;
        slot.awaited = true;
        Ok(())
    }

    /// Transitions all `Queued` calls to `InFlight` and returns them for host dispatch.
    pub fn take_dispatchable(&mut self) -> Vec<PendingCall> {
        let mut out = Vec::new();
        for slot in self.slots.values_mut() {
            if slot.disposition == CallDisposition::Queued {
                slot.disposition = CallDisposition::InFlight;
                out.push(slot.call.clone());
            }
        }
        out
    }

    /// Records definitive settlement from the host for an in-flight call.
    /// Does not clobber an already terminal disposition.
    pub fn settle(&mut self, id: CallId, ok: bool) -> Result<(), VmError> {
        let slot = self.slots.get_mut(&id).ok_or(VmError::UnknownCall(id.0))?;
        if matches!(slot.disposition, CallDisposition::InFlight | CallDisposition::Queued) {
            slot.disposition = if ok {
                CallDisposition::Completed
            } else {
                CallDisposition::Failed
            };
        }
        Ok(())
    }

    /// Triggers sibling abort / shutdown barrier:
    /// - `Queued` -> `NeverDispatched`
    /// - `InFlight` `PureRead`/`Ask` -> `Cancelled` (added to `WaitSet::to_cancel`)
    /// - `InFlight` `Mutating`/`Exec`/`Network`/`Spawn` -> returned in `WaitSet::draining` for bounded quiesce
    pub fn begin_shutdown_drain(&mut self) -> WaitSet {
        let mut wait = WaitSet::default();
        for slot in self.slots.values_mut() {
            match slot.disposition {
                CallDisposition::Queued => {
                    slot.disposition = CallDisposition::NeverDispatched;
                }
                CallDisposition::InFlight if slot.call.effect.cancel_immediately() => {
                    slot.disposition = CallDisposition::Cancelled;
                    wait.to_cancel.push(slot.call.id);
                }
                CallDisposition::InFlight => {
                    wait.draining.push(slot.call.id);
                }
                _ => {}
            }
        }
        wait
    }

    /// Finalizes any remaining in-flight calls after the quiesce deadline expires as `OutcomeUnknown`
    /// and returns the complete [`DrainReport`].
    pub fn finish_drain(&mut self) -> DrainReport {
        let mut entries = Vec::with_capacity(self.slots.len());
        for slot in self.slots.values_mut() {
            match slot.disposition {
                CallDisposition::Queued => slot.disposition = CallDisposition::NeverDispatched,
                CallDisposition::InFlight if slot.call.effect.cancel_immediately() => {
                    slot.disposition = CallDisposition::Cancelled;
                }
                CallDisposition::InFlight => {
                    slot.disposition = CallDisposition::OutcomeUnknown;
                }
                _ => {}
            }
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
