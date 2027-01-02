//! Executor-neutral host calls. The embedding event loop owns dispatch,
//! cancellation, timers and delivery of responses. No future is parked here.
use super::*;
use crate::{CallDisposition, CallId, EffectClass};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub(super) struct Bridge {
    // Cleanup has a separate, bounded fuel allowance so a user loop cannot
    // prevent cancellation. Reserve space for reports at registration.
    pub cleanup: FuelBudget,
    pub reserved: usize,
    pub effects: Vec<(String, EffectClass)>,
    pub effects_map: HashMap<String, EffectClass>,
    pub effects_map_bytes: usize,
    pub started: Instant,
    pub deadline: Option<Instant>,
    pub now: u64,
    pub pending: Option<StepResult>,
    pub cancelled: Vec<CallId>,
    pub call_sites: Vec<Option<diagnostics::CallSite>>,
    pub suspensions: usize,
    pub quiesce: u64,
}
impl Default for Bridge {
    fn default() -> Self {
        Self {
            cleanup: FuelBudget::new(0),
            reserved: 0,
            effects: Vec::new(),
            effects_map: HashMap::new(),
            effects_map_bytes: 0,
            started: Instant::now(),
            deadline: None,
            now: 0,
            pending: None,
            cancelled: Vec::new(),
            call_sites: Vec::new(),
            suspensions: 0,
            quiesce: 250,
        }
    }
}

impl Bridge {
    pub(super) fn begin(&mut self, bytes: &mut ByteBudget) {
        self.reset_calls();
        bytes.release(bytes.used().saturating_sub(self.effects_bytes()));
    }

    pub(super) fn reset_calls(&mut self) {
        *self = Self {
            effects: std::mem::take(&mut self.effects),
            effects_map: std::mem::take(&mut self.effects_map),
            effects_map_bytes: self.effects_map_bytes,
            quiesce: self.quiesce,
            ..Default::default()
        };
    }

    pub(super) fn effects_bytes(&self) -> usize {
        // Registrations may precede or follow load. Keep their charges here
        // rather than charging them a second time on the first step.
        self.effects_map_bytes
            + self.effects.capacity() * size_of::<(String, EffectClass)>()
            + self
                .effects
                .iter()
                .map(|(key, _)| key.capacity())
                .sum::<usize>()
    }

    fn discard_effects_map(&mut self, bytes: &mut ByteBudget) {
        self.effects_map = HashMap::new();
        bytes.release(std::mem::take(&mut self.effects_map_bytes));
    }
}

impl Vm {
    /// Declare a host-authoritative tool name, e.g. "read" or "mcp.docs.lookup".
    /// Undeclared names are never dispatched.
    pub fn register_tool(&mut self, name: &str, effect: EffectClass) -> Exec {
        if let Some((_, class)) = self.bridge.effects.iter_mut().find(|(k, _)| k == name) {
            *class = effect;
            if let Some(slot) = self.bridge.effects_map.get_mut(name) {
                *slot = effect;
            }
            return Ok(());
        }
        let key = self.bytes.copy(name)?;
        let synced = self.bridge.effects_map.len() == self.bridge.effects.len();
        if let Err(err) = self.bytes.grow_vec(&mut self.bridge.effects, 1) {
            self.bytes.release(key.capacity());
            return Err(err);
        }
        self.bridge.effects.push((key, effect));
        if synced {
            self.insert_effect_map(name, effect)?;
        }
        Ok(())
    }

    fn effects_map_cost(cap: usize) -> usize {
        cap.saturating_mul(size_of::<(String, EffectClass)>().saturating_add(1))
    }

    fn insert_effect_map(&mut self, name: &str, effect: EffectClass) -> Exec {
        let key = self.bytes.copy(name)?;
        let old_cap = self.bridge.effects_map.capacity();
        if self.bridge.effects_map.try_reserve(1).is_err() {
            self.bytes.release(key.capacity());
            return Err(VmError::OutOfMemory {
                requested: size_of::<(String, EffectClass)>(),
                used: self.bytes.used(),
                limit: self.bytes.limit(),
            });
        }
        let new_cap = self.bridge.effects_map.capacity();
        let extra = Self::effects_map_cost(new_cap.saturating_sub(old_cap));
        if extra > 0
            && let Err(err) = self.bytes.try_alloc(extra)
        {
            self.bridge.discard_effects_map(&mut self.bytes);
            self.bytes.release(key.capacity());
            return Err(err);
        }
        self.bridge.effects_map_bytes = self
            .bridge
            .effects_map_bytes
            .saturating_add(extra)
            .saturating_add(key.capacity());
        self.bridge.effects_map.insert(key, effect);
        Ok(())
    }

    pub(super) fn sync_effects_map(&mut self) -> Exec {
        if self.bridge.effects_map.len() == self.bridge.effects.len() {
            return Ok(());
        }
        self.bridge.discard_effects_map(&mut self.bytes);
        let count = self.bridge.effects.len();
        if count == 0 {
            return Ok(());
        }
        if self.bridge.effects_map.try_reserve(count).is_err() {
            return Err(VmError::OutOfMemory {
                requested: Self::effects_map_cost(count),
                used: self.bytes.used(),
                limit: self.bytes.limit(),
            });
        }
        let table_bytes = Self::effects_map_cost(self.bridge.effects_map.capacity());
        if let Err(err) = self.bytes.try_alloc(table_bytes) {
            self.bridge.effects_map = HashMap::new();
            return Err(err);
        }
        self.bridge.effects_map_bytes = table_bytes;
        for i in 0..count {
            let (name, effect) = &self.bridge.effects[i];
            let key = self.bytes.copy(name)?;
            let effect = *effect;
            self.bridge.effects_map_bytes =
                self.bridge.effects_map_bytes.saturating_add(key.capacity());
            self.bridge.effects_map.insert(key, effect);
        }
        Ok(())
    }
    /// Set the maximum time in milliseconds to wait for in-flight mutations.
    pub fn set_quiesce_ms(&mut self, ms: u64) {
        self.bridge.quiesce = ms;
        self.nursery.set_quiesce_ms(ms);
    }
    /// Milliseconds until the next drain timer. The host should call step on expiry.
    pub fn drain_timeout_ms(&self) -> Option<u64> {
        self.nursery
            .next_deadline_ms()
            .map(|d| d.saturating_sub(self.now_ms()))
    }
    fn now_ms(&self) -> u64 {
        self.bridge
            .now
            .max(u64::try_from(self.bridge.started.elapsed().as_millis()).unwrap_or(u64::MAX))
    }
    /// Advance the host clock without blocking. Time is monotonic per run.
    pub fn advance_time(&mut self, delta: Duration) {
        self.bridge.now = self
            .now_ms()
            .saturating_add(u64::try_from(delta.as_millis()).unwrap_or(u64::MAX));
    }
    fn remaining_ms(&self) -> u64 {
        self.bridge.deadline.map_or(u64::MAX, |d| {
            u64::try_from(d.saturating_duration_since(Instant::now()).as_millis())
                .unwrap_or(u64::MAX)
        })
    }
    pub(super) fn tool_path(&mut self, obj: Value, key: Value) -> Exec<Value> {
        let s = &*self.heap.text(key)?;
        if s.is_empty() || s.contains('.') {
            return Ok(Value::UNDEFINED);
        }
        if obj.kind == Kind::Native(Native::Tools) && s == "mcp" {
            return Ok(Value::new(Kind::Native(Native::Mcp)));
        }
        let server = obj.kind == Kind::Native(Native::Mcp);
        let prefix = match obj.kind {
            Kind::Native(Native::Server(i)) => &*self.heap.text(Value::new(Kind::Text(i)))?,
            _ if server => "mcp",
            _ => "",
        };
        self.fuel.consume(prefix.len() as u64)?;
        let mut name = String::new();
        self.bytes.grow_string(
            &mut name,
            prefix.len().saturating_add(s.len()).saturating_add(1),
        )?;
        if !prefix.is_empty() {
            name.push_str(prefix);
            name.push('.');
        }
        name.push_str(s);
        let id = self.alloc(Cell::Text(name))?;
        Ok(Value::new(Kind::Native(if server {
            Native::Server(id)
        } else {
            Native::Tool(id)
        })))
    }
    pub(super) fn dispatch_tool(&mut self, _chunk: &Chunk, path: Id, args: Value) -> Exec<Value> {
        let (args, label) = self.tool_args_json(args)?;
        self.sync_effects_map()?;
        let name = &*self.heap.text(Value::new(Kind::Text(path)))?;
        self.fuel.consume(1)?;
        let effect = self
            .bridge
            .effects_map
            .get(name)
            .copied()
            .ok_or_else(|| exception("ToolError", "unknown host tool"))?;
        let request = ToolCallPolicyRequest {
            tool: name,
            effect,
            args: &args,
            args_label: label,
            has_read_secret: self.has_read_secret(),
        };
        let label_ok = self
            .session
            .policy
            .is_none_or(|policy| policy(name, effect, label));
        let call_ok = self
            .session
            .call_policy
            .as_ref()
            .is_none_or(|policy| policy.allows(&request));
        if !label_ok || !call_ok {
            return Err(exception("ToolError", "tool call denied by label policy"));
        }
        let reserve = name
            .len()
            .saturating_add(size_of::<crate::DrainEntry>() + 4 * size_of::<CallId>());
        // Keep one bounded diagnostic allowance per run, separate from the
        // per-call cancellation/drain space even when the guest runs out of heap.
        let reserve = if self.bridge.reserved == 0 {
            reserve.saturating_add(diagnostics::REPORT_BYTES)
        } else {
            reserve
        };
        self.bytes.try_alloc(reserve)?;
        self.bridge.reserved = self.bridge.reserved.saturating_add(reserve);
        let call_site = self.capture_call_site()?;
        self.bytes.grow_vec(&mut self.bridge.call_sites, 1)?;
        let name = &*self.heap.text(Value::new(Kind::Text(path)))?;
        let call = self.nursery.try_register(
            name,
            args,
            label,
            effect,
            &mut self.bytes,
            &mut self.fuel,
        )?;
        let idx = call.index().ok_or_else(invalid)?;
        let site_needed = (idx + 1).saturating_sub(self.bridge.call_sites.len());
        if site_needed > 0 {
            self.bytes
                .grow_vec(&mut self.bridge.call_sites, site_needed)?;
        }
        let slot_needed = (idx + 1).saturating_sub(self.heap.tasks.call_slots.len());
        if slot_needed > 0 {
            self.bytes
                .grow_vec(&mut self.heap.tasks.call_slots, slot_needed)?;
        }
        self.bytes.grow_vec(&mut self.heap.tasks.calls, 1)?;
        let id = self.promise()?;
        let promise = self.state_mut(id)?;
        promise.host = Some(call);
        promise.has_host = true;
        let pos = self.heap.tasks.calls.len();
        self.heap.tasks.calls.push((call, id));
        if idx >= self.heap.tasks.call_slots.len() {
            self.heap.tasks.call_slots.resize(idx + 1, None);
        }
        self.heap.tasks.call_slots[idx] = NonZeroUsize::new(pos.saturating_add(1));
        if idx >= self.bridge.call_sites.len() {
            self.bridge.call_sites.resize(idx + 1, None);
        }
        self.bridge.call_sites[idx] = Some(call_site);
        Ok(Value::new(Kind::Promise(id)))
    }
    // During shutdown the executor only owes the nursery an acknowledgement.
    // Do not import data or spend ordinary VM fuel on that path.
    fn delivery(&mut self, id: CallId, ok: bool) -> Exec<Option<Id>> {
        if self.nursery.disposition(id) != Some(CallDisposition::InFlight) {
            return Err(VmError::UnknownCall(id.0));
        }
        if self.bridge.pending.is_some() {
            if !self
                .nursery
                .try_settle(id, ok, self.now_ms(), &mut self.bridge.cleanup)?
            {
                return Err(VmError::UnknownCall(id.0));
            }
            return Ok(None);
        }
        self.fuel.consume(1)?;
        let out = self
            .heap
            .tasks
            .call_promise(id)
            .ok_or(VmError::UnknownCall(id.0))?;
        self.state_of(out)?;
        Ok(Some(out))
    }
    fn accept(
        &mut self,
        id: CallId,
        out: Id,
        reply: Reply,
        #[cfg(feature = "snapshots")] event: Option<snapshot::Event>,
    ) -> Exec {
        let prepared = self.prepare_settlement(out, reply).and_then(|()| {
            #[cfg(feature = "snapshots")]
            if event.is_some() {
                self.bytes.grow_vec(&mut self.session.events, 1)?;
            }
            if !self
                .nursery
                .try_settle(id, !reply.rejected, self.now_ms(), &mut self.fuel)?
            {
                return Err(VmError::UnknownCall(id.0));
            }
            Ok(())
        });
        #[cfg(feature = "snapshots")]
        if let Err(error) = prepared {
            if let Some(e) = event {
                self.bytes.release(
                    e.data.capacity()
                        + e.error.map_or(0, |s| s.capacity())
                        + e.meter.map_or(0, |s| s.capacity())
                        + e.tool_step.map_or(0, |s| s.capacity()),
                );
            }
            return Err(error);
        }
        #[cfg(not(feature = "snapshots"))]
        prepared?;
        self.heap.tasks.take_call(id);
        self.drop_call_site(id);
        self.session.has_read_secret |= reply.value().label.is_secret();
        #[cfg(feature = "snapshots")]
        if let Some(event) = event {
            self.session.events.push(event);
        }
        self.commit_settlement(out, reply)
    }
    /// Deliver a JSON reply exactly once. Drive step again to run its reactions.
    pub fn resume(&mut self, id: CallId, result: JsonValue, label: Label) -> Exec {
        let Some(target) = self.delivery(id, true)? else {
            return Ok(());
        };
        let v = self.import_json(&result, label)?;
        #[cfg(feature = "snapshots")]
        let event = if self.record_replay() {
            Some(snapshot::Event {
                step: self.session.steps,
                call: id,
                data: self.json_text(v)?,
                error: None,
                meter: None,
                tool_step: None,
                label,
            })
        } else {
            None
        };
        self.accept(
            id,
            target,
            Reply::ok(v),
            #[cfg(feature = "snapshots")]
            event,
        )
    }

    /// Deliver a shared UTF-8 string directly as a zero-copy `Cell::Shared`
    /// arena entry without copying bytes into `serde_json::Value` or `Cell::Text`.
    /// When snapshot recording is enabled, the JSON-encoded form is appended to
    /// the replay journal (charging `ByteBudget` and `FuelBudget` accordingly).
    pub fn resume_shared_str(
        &mut self,
        id: CallId,
        text: std::sync::Arc<str>,
        label: Label,
    ) -> Exec {
        let Some(target) = self.delivery(id, true)? else {
            return Ok(());
        };
        let v = Value::new(Kind::Text(self.alloc(Cell::Shared(text))?)).tagged(label);
        #[cfg(feature = "snapshots")]
        let event = if self.record_replay() {
            Some(snapshot::Event {
                step: self.session.steps,
                call: id,
                data: self.json_text(v)?,
                error: None,
                meter: None,
                tool_step: None,
                label,
            })
        } else {
            None
        };
        self.accept(
            id,
            target,
            Reply::ok(v),
            #[cfg(feature = "snapshots")]
            event,
        )
    }

    /// Stream a JSON text reply directly into VM arena cells via
    /// `serde_json::Deserializer::from_str`, bypassing intermediate
    /// `serde_json::Value` tree allocation and drop. Enforces nesting depth,
    /// `ByteBudget`, `FuelBudget`, provenance `label`, and snapshot journaling.
    pub fn resume_json_str(&mut self, id: CallId, json: &str, label: Label) -> Exec {
        let Some(target) = self.delivery(id, true)? else {
            return Ok(());
        };
        let v = self.import_json_str(json, label)?;
        #[cfg(feature = "snapshots")]
        let event = if self.record_replay() {
            Some(snapshot::Event {
                step: self.session.steps,
                call: id,
                data: self.bytes.copy(json)?,
                error: None,
                meter: None,
                tool_step: None,
                label,
            })
        } else {
            None
        };
        self.accept(
            id,
            target,
            Reply::ok(v),
            #[cfg(feature = "snapshots")]
            event,
        )
    }

    /// Deliver an opaque immutable value without projecting the payload to JSON.
    pub fn resume_host(
        &mut self,
        id: CallId,
        object: std::sync::Arc<dyn crate::HostObject>,
    ) -> Exec {
        let Some(target) = self.delivery(id, true)? else {
            return Ok(());
        };
        let label = object.label();
        let value = Value::new(Kind::Host(self.alloc(Cell::Host(object))?)).tagged(label);
        self.accept(
            id,
            target,
            Reply::ok(value),
            #[cfg(feature = "snapshots")]
            None,
        )?;
        self.session.opaque = true;
        Ok(())
    }

    /// Reject a pending call with a catchable ToolError.
    pub fn reject(&mut self, id: CallId, kind: &str, message: &str) -> Exec {
        self.reject_with_detail_labeled(id, kind, message, None, None, Label::TRUSTED_LOCAL)
    }

    /// Reject a pending call with optional meter and step names. Without a
    /// step name, ToolError.step remains the numeric call ID.
    pub fn reject_with_detail(
        &mut self,
        id: CallId,
        kind: &str,
        message: &str,
        meter: Option<&str>,
        step: Option<&str>,
    ) -> Exec {
        self.reject_with_detail_labeled(id, kind, message, meter, step, Label::TRUSTED_LOCAL)
    }

    /// Reject a pending call with optional meter and step names and a provenance
    /// label attached to the constructed `ToolError` and its fields. Secret
    /// labels latch [`Self::has_read_secret`] even if the guest catches the error.
    pub fn reject_with_detail_labeled(
        &mut self,
        id: CallId,
        kind: &str,
        message: &str,
        meter: Option<&str>,
        step: Option<&str>,
        label: Label,
    ) -> Exec {
        let Some(target) = self.delivery(id, false)? else {
            return Ok(());
        };
        let v = self.tool_error(id, kind, message, step, label)?;
        if let Some(name) = meter {
            let value = self.text(name)?.tagged(label);
            self.set(v, Value::atom(Atom::Meter), value)?;
        }
        #[cfg(feature = "snapshots")]
        let event = if self.record_replay() {
            let mut scratch = ByteBudget::new(self.bytes.remaining());
            let data = scratch.copy(message)?;
            let error = Some(scratch.copy(kind)?);
            let meter = meter.map(|s| scratch.copy(s)).transpose()?;
            let tool_step = step.map(|s| scratch.copy(s)).transpose()?;
            self.bytes.try_alloc(scratch.used())?;
            Some(snapshot::Event {
                step: self.session.steps,
                call: id,
                data,
                error,
                meter,
                tool_step,
                label,
            })
        } else {
            None
        };
        self.accept(
            id,
            target,
            Reply::err(v),
            #[cfg(feature = "snapshots")]
            event,
        )
    }

    fn take_call_site(&mut self, id: CallId) -> Option<diagnostics::CallSite> {
        self.bridge.call_sites.get_mut(id.index()?)?.take()
    }

    fn drop_call_site(&mut self, id: CallId) {
        let _ = self.take_call_site(id);
    }

    fn tool_error(
        &mut self,
        id: CallId,
        kind: &str,
        message: &str,
        step: Option<&str>,
        label: Label,
    ) -> Exec<Value> {
        let msg = self.text(message)?.tagged(label);
        let call_site = self.take_call_site(id);
        let formatted = match (call_site, self.program.take()) {
            (Some(site), Some(program)) => {
                let res = self.format_call_site(&program.chunk, site);
                self.program = Some(program);
                Some(res?)
            }
            (_, Some(program)) => {
                self.program = Some(program);
                None
            }
            _ => None,
        };
        let v = self.make_tagged_error_with_site(
            None,
            "ToolError",
            msg,
            Some(id),
            formatted.as_deref().filter(|s| !s.is_empty()),
        );
        if let Some(site) = formatted {
            self.bytes.release(site.capacity());
        }
        let v = v?;
        let reason = self.text(kind)?.tagged(label);
        self.set(v, Value::atom(Atom::Kind), reason)?;
        let step_value = match step {
            Some(name) => self.text(name)?.tagged(label),
            None => Value::number(id.0 as f64).tagged(label),
        };
        self.set(v, Value::atom(Atom::Step), step_value)?;
        Ok(v)
    }

    pub(super) fn cancel_group(&mut self, out: Id) -> Exec {
        let mut calls = Vec::new();
        let result = self
            .unshared_calls(out, &mut calls)
            .and_then(|()| self.cancel_calls(&calls));
        self.bytes.release(calls.capacity() * size_of::<CallId>());
        result
    }

    fn cancel_calls(&mut self, calls: &[CallId]) -> Exec {
        if calls.is_empty() {
            return Ok(());
        }
        // Reserve notifications before changing the nursery, even if building
        // a rejection later exhausts the guest budget and triggers shutdown.
        self.fuel.consume(calls.len() as u64)?;
        self.bytes
            .grow_vec(&mut self.bridge.cancelled, calls.len())?;
        let wait = self.nursery.try_cancel_siblings(
            calls,
            self.now_ms(),
            self.remaining_ms(),
            &mut self.bytes,
            &mut self.fuel,
        )?;
        self.bytes
            .release(wait.draining.capacity() * size_of::<CallId>());
        self.bytes
            .release(wait.to_cancel.capacity() * size_of::<CallId>());
        self.bridge.cancelled.extend(wait.to_cancel);
        for &id in calls {
            self.fuel.consume(1)?;
            if matches!(
                self.nursery.disposition(id),
                Some(CallDisposition::Cancelled | CallDisposition::NeverDispatched)
            ) && let Some(promise) = self.heap.tasks.take_call(id)
            {
                let error = self.tool_error(
                    id,
                    "cancelled",
                    "call cancelled",
                    None,
                    Label::TRUSTED_LOCAL,
                )?;
                self.drop_call_site(id);
                self.state_mut(promise)?.observed = true;
                self.resolve(promise, Reply::err(error))?;
            }
        }
        Ok(())
    }
    pub(super) fn suspend_host(&mut self, chunk: &Chunk) -> Exec<StepResult> {
        let mut wait =
            self.nursery
                .try_poll_drain(self.now_ms(), &mut self.bytes, &mut self.fuel)?;
        // Polling can expire the last mutation. An empty dispatch batch alone
        // isn't a deadlock: the host may still owe us an in-flight reply.
        if self.bridge.cancelled.is_empty() && !self.nursery.has_active_calls(&mut self.fuel)? {
            let reason = Value::atom(Atom::Deadlock);
            return self.failure(chunk, reason);
        }
        if let Some(limit) = self.config.max_suspensions {
            let has_work = !wait.draining.is_empty()
                || !self.bridge.cancelled.is_empty()
                || self.nursery.has_queued_calls(&mut self.fuel)?;
            if has_work {
                let next = self.bridge.suspensions.saturating_add(1);
                if next > limit {
                    self.bytes
                        .release(wait.draining.capacity() * size_of::<CallId>());
                    self.bytes
                        .release(wait.to_cancel.capacity() * size_of::<CallId>());
                    return Err(VmError::Runtime(RuntimeError::new(
                        "SuspensionLimitExceeded",
                        format!("maximum host suspensions {limit} exceeded"),
                    )));
                }
                self.bridge.suspensions = next;
            }
        }
        wait.to_dispatch = self
            .nursery
            .try_take_dispatchable(&mut self.bytes, &mut self.fuel)?;
        wait.to_cancel = std::mem::take(&mut self.bridge.cancelled);
        if self.config.max_suspensions.is_none()
            && (!wait.draining.is_empty()
                || !wait.to_cancel.is_empty()
                || !wait.to_dispatch.is_empty())
        {
            self.bridge.suspensions = self.bridge.suspensions.saturating_add(1);
        }
        Ok(StepResult::Suspended(wait))
    }
    pub(super) fn shutdown(&mut self, result: StepResult) -> Exec<StepResult> {
        if !matches!(result, StepResult::Completed(_) | StepResult::Failed(_)) {
            return Ok(result);
        }
        let reserved = std::mem::take(&mut self.bridge.reserved);
        self.bytes.release(reserved);
        self.bridge.cleanup =
            FuelBudget::new((reserved as u64).saturating_mul(16).saturating_add(1000));
        self.bridge.pending = Some(result);
        let mut wait = self.nursery.try_begin_shutdown_drain(
            self.now_ms(),
            self.remaining_ms(),
            &mut self.bytes,
            &mut self.bridge.cleanup,
        )?;
        if !self.bridge.cancelled.is_empty() {
            self.bytes
                .grow_vec(&mut wait.to_cancel, self.bridge.cancelled.len())?;
            wait.to_cancel.append(&mut self.bridge.cancelled);
        }
        if !wait.to_cancel.is_empty() || !wait.draining.is_empty() {
            return Ok(StepResult::Suspended(wait));
        }
        self.finish()
    }
    pub(super) fn finish(&mut self) -> Exec<StepResult> {
        let Some(report) = self.nursery.try_finish_drain(
            self.now_ms(),
            &mut self.bytes,
            &mut self.bridge.cleanup,
        )?
        else {
            let wait = self.nursery.try_poll_drain(
                self.now_ms(),
                &mut self.bytes,
                &mut self.bridge.cleanup,
            )?;
            return Ok(StepResult::Suspended(wait));
        };
        let mut result = self.bridge.pending.take().ok_or_else(invalid)?;
        match &mut result {
            StepResult::Completed(o) => o.drain = report,
            StepResult::Failed(f) => f.drain = report,
            _ => return Err(invalid()),
        }
        Ok(result)
    }
}
