//! Executor-neutral host calls. The embedding event loop owns dispatch,
//! cancellation, timers and delivery of responses. No future is parked here.
use super::*;
use crate::{CallDisposition, CallId, EffectClass};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub(super) struct Bridge {
    // Cleanup has a separate, bounded fuel allowance so a user loop cannot
    // prevent cancellation. Reserve space for reports at registration.
    pub cleanup: FuelBudget,
    pub reserved: usize,
    pub effects: Vec<(String, EffectClass)>,
    pub started: Instant,
    pub deadline: Option<Instant>,
    pub now: u64,
    pub pending: Option<StepResult>,
    pub cancelled: Vec<CallId>,
    pub quiesce: u64,
}
impl Default for Bridge {
    fn default() -> Self {
        Self {
            cleanup: FuelBudget::new(0),
            reserved: 0,
            effects: Vec::new(),
            started: Instant::now(),
            deadline: None,
            now: 0,
            pending: None,
            cancelled: Vec::new(),
            quiesce: 250,
        }
    }
}

impl Vm {
    /// Declare a host-authoritative tool name, e.g. "read" or "mcp.docs.lookup".
    /// Undeclared names are never dispatched.
    pub fn register_tool(&mut self, name: &str, effect: EffectClass) -> Exec {
        if let Some((_, class)) = self.bridge.effects.iter_mut().find(|(k, _)| k == name) {
            *class = effect;
            return Ok(());
        }
        let key = self.bytes.copy(name)?;
        self.bytes.push(&mut self.bridge.effects, (key, effect))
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
        let s = self.heap.text(key)?;
        if s.is_empty() || s.contains('.') {
            return Ok(Value::UNDEFINED);
        }
        if obj.kind == Kind::Native(Native::Tools) && s == "mcp" {
            return Ok(Value::new(Kind::Native(Native::Mcp)));
        }
        let server = obj.kind == Kind::Native(Native::Mcp);
        let prefix = match obj.kind {
            Kind::Native(Native::Server(i)) => self.heap.text(Value::new(Kind::Text(i)))?,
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
    pub(super) fn dispatch_tool(&mut self, path: Id, args: Value) -> Exec<Value> {
        let (args, label) = self.tool_args_json(args)?;
        let name = self.heap.text(Value::new(Kind::Text(path)))?;
        let mut found = None;
        for (tool, class) in &self.bridge.effects {
            self.fuel.consume(1 + name.len().min(tool.len()) as u64)?;
            if tool == name {
                found = Some(*class);
                break;
            }
        }
        let effect = found.ok_or_else(|| exception("ToolError", "unknown host tool"))?;
        if let Some(policy) = self.session.policy
            && !policy(name, effect, label)
        {
            return Err(exception("ToolError", "tool call denied by label policy"));
        }
        let reserve = name
            .len()
            .saturating_add(size_of::<crate::DrainEntry>() + 4 * size_of::<CallId>());
        self.bytes.try_alloc(reserve)?;
        self.bridge.reserved = self.bridge.reserved.saturating_add(reserve);
        let call = self.nursery.try_register(
            name,
            args,
            label,
            effect,
            &mut self.bytes,
            &mut self.fuel,
        )?;
        let id = self.promise()?;
        self.state_mut(id)?.host = Some(call);
        self.bytes.push(&mut self.heap.tasks.calls, (call, id))?;
        Ok(Value::new(Kind::Promise(id)))
    }
    pub(super) fn accept(&mut self, id: CallId, ok: bool) -> Exec<Option<Id>> {
        if self.nursery.disposition(id) != Some(CallDisposition::InFlight) {
            return Err(VmError::UnknownCall(id.0));
        }
        let now = self.now_ms();
        let fuel = if self.bridge.pending.is_some() {
            &mut self.bridge.cleanup
        } else {
            &mut self.fuel
        };
        if !self.nursery.try_settle(id, ok, now, fuel)? {
            return Err(VmError::UnknownCall(id.0));
        }
        if self.bridge.pending.is_some() {
            return Ok(None);
        }
        self.fuel.consume(self.heap.tasks.calls.len() as u64)?;
        let pos = self
            .heap
            .tasks
            .calls
            .iter()
            .position(|&(c, _)| c == id)
            .ok_or(VmError::UnknownCall(id.0))?;
        Ok(Some(self.heap.tasks.calls.swap_remove(pos).1))
    }
    /// Deliver a JSON reply exactly once. Drive step again to run its reactions.
    pub fn resume(&mut self, id: CallId, result: JsonValue, label: Label) -> Exec {
        if let Some(out) = self.accept(id, true)? {
            let v = self.import_json(&result, label)?;
            let data = self.json_text(v)?;
            // Delivery can occur between steps. Keep the journal scoped to the current run.
            self.journal(id, data, None, label)?;
            self.resolve(out, Reply::ok(v))?;
        }
        Ok(())
    }
    /// Deliver an opaque immutable value without projecting the payload to JSON.
    pub fn resume_host(
        &mut self,
        id: CallId,
        object: std::sync::Arc<dyn crate::HostObject>,
    ) -> Exec {
        if let Some(out) = self.accept(id, true)? {
            let label = object.label();
            let value = Value::new(Kind::Host(self.alloc(Cell::Host(object))?)).tagged(label);
            self.session.opaque = true;
            self.resolve(out, Reply::ok(value))?;
        }
        Ok(())
    }
    /// Reject a pending call with a catchable ToolError.
    pub fn reject(&mut self, id: CallId, kind: &str, message: &str) -> Exec {
        if let Some(out) = self.accept(id, false)? {
            let data = self.bytes.copy(message)?;
            let reason = self.bytes.copy(kind)?;
            self.journal(id, data, Some(reason), Label::TRUSTED_LOCAL)?;
            let msg = self.text(message)?;
            let v = self.make_error("ToolError", msg)?;
            let kind = self.text(kind)?;
            self.set(v, Value::new(Kind::Static("kind")), kind)?;
            self.set(
                v,
                Value::new(Kind::Static("step")),
                Value::number(id.0 as f64),
            )?;
            self.resolve(out, Reply::err(v))?;
        }
        Ok(())
    }

    pub(super) fn cancel_group(&mut self, id: Id) -> Exec {
        let mut calls = Vec::new();
        self.visit_calls(id, |vm, call| vm.bytes.push(&mut calls, call))?;
        let wait = self.nursery.try_cancel_siblings(
            &calls,
            self.now_ms(),
            self.remaining_ms(),
            &mut self.bytes,
            &mut self.fuel,
        )?;
        self.bytes.release(calls.capacity() * size_of::<CallId>());
        self.bytes
            .release(wait.draining.capacity() * size_of::<CallId>());
        self.bytes
            .grow_vec(&mut self.bridge.cancelled, wait.to_cancel.len())?;
        self.bytes
            .release(wait.to_cancel.capacity() * size_of::<CallId>());
        self.bridge.cancelled.extend(wait.to_cancel);
        Ok(())
    }
    pub(super) fn suspend_host(&mut self) -> Exec<StepResult> {
        let mut wait =
            self.nursery
                .try_poll_drain(self.now_ms(), &mut self.bytes, &mut self.fuel)?;
        wait.to_dispatch = self
            .nursery
            .try_take_dispatchable(&mut self.bytes, &mut self.fuel)?;
        wait.to_cancel = std::mem::take(&mut self.bridge.cancelled);
        Ok(StepResult::Suspended(wait))
    }
    pub(super) fn shutdown(&mut self, result: StepResult) -> Exec<StepResult> {
        if !matches!(result, StepResult::Completed(_) | StepResult::Failed(_)) {
            return Ok(result);
        }
        self.bytes.release(self.bridge.reserved);
        self.bridge.cleanup = FuelBudget::new(
            (self.bridge.reserved as u64)
                .saturating_mul(16)
                .saturating_add(1000),
        );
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
