//! Versioned, portable replay checkpoints. We store validated source and the
//! ordered external input journal instead of trusting arbitrary PCs, arena
//! pointers, or serialized native methods. Replay never dispatches a host call.
//! Hosts must protect snapshot confidentiality and integrity, as for source.
use super::session::{Destination, Stored};
use super::*;
use crate::{CallId, EffectClass, compile_script};
use minicbor::{Decoder, Encoder, encode::Write};

const VERSION: u8 = 3;
const MAX_SIZE: usize = 1024 * 1024;
const MAX_STEPS: u64 = 65536;

#[derive(Debug)]
pub(super) struct Event {
    pub step: u64,
    pub call: CallId,
    pub data: String,
    pub error: Option<String>,
    pub meter: Option<String>,
    pub tool_step: Option<String>,
    pub label: Label,
}

struct Buffer {
    bytes: ByteBudget,
    data: Vec<u8>,
}
impl Write for Buffer {
    type Error = VmError;
    fn write_all(&mut self, buf: &[u8]) -> Exec {
        self.bytes.grow_vec(&mut self.data, buf.len())?;
        self.data.extend_from_slice(buf);
        Ok(())
    }
}
impl std::io::Write for Buffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Write::write_all(self, buf).map_err(|_| std::io::ErrorKind::OutOfMemory)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn bad<T>(_: T) -> VmError {
    VmError::Snapshot
}

fn encode_saved(enc: &mut Encoder<Buffer>, entries: &[Stored]) -> Exec {
    enc.array(entries.len() as u64).map_err(bad)?;
    for e in entries {
        enc.array(3).and_then(|enc| enc.str(&e.key)).map_err(bad)?;
        enc.str(&e.text)
            .and_then(|enc| enc.u8(e.label.bits()))
            .map_err(bad)?;
    }
    Ok(())
}

fn count(d: &mut Decoder<'_>) -> Exec<usize> {
    let n = d.array().map_err(bad)?.ok_or(VmError::Snapshot)?;
    if n > MAX_SIZE as u64 {
        return Err(VmError::Snapshot);
    }
    Ok(n as usize)
}
fn expect(d: &mut Decoder<'_>, n: usize) -> Exec {
    if count(d)? != n {
        return Err(VmError::Snapshot);
    }
    Ok(())
}
fn label(d: &mut Decoder<'_>) -> Exec<Label> {
    match d.u8().map_err(bad)? {
        0 => Ok(Label::TRUSTED_LOCAL),
        1 => Ok(Label::UNTRUSTED_EXTERNAL),
        2 => Ok(Label::SECRET),
        3 => Ok(Label::SECRET.join(Label::UNTRUSTED_EXTERNAL)),
        _ => Err(VmError::Snapshot),
    }
}
fn read_saved(d: &mut Decoder<'_>, bytes: &mut ByteBudget) -> Exec<Vec<Stored>> {
    let mut entries = Vec::new();
    for _ in 0..count(d)? {
        expect(d, 3)?;
        let key = bytes.copy(d.str().map_err(bad)?)?;
        let text = bytes.copy(d.str().map_err(bad)?)?;
        let label = label(d)?;
        bytes.push(&mut entries, Stored { key, text, label })?;
    }
    Ok(entries)
}
const EFFECTS: [EffectClass; 6] = [
    EffectClass::PureRead,
    EffectClass::Mutating,
    EffectClass::Exec,
    EffectClass::Network,
    EffectClass::Spawn,
    EffectClass::Ask,
];

impl Vm {
    /// Snapshot an idle VM or a suspended run with portable JSON replies.
    /// Live opaque host handles and shutdown barriers cannot cross sessions.
    pub fn snapshot(&self) -> Exec<Vec<u8>> {
        let active = self.program.is_some();
        if active
            && (!self.config.record_snapshots
                || !self.session.suspended
                || self.session.opaque
                || self.bridge.pending.is_some()
                || self.session.steps > MAX_STEPS
                || self.nursery.next_deadline_ms().is_some())
        {
            return Err(VmError::Snapshot);
        }
        let mut e = Encoder::new(Buffer {
            bytes: ByteBudget::new(self.bytes.remaining().min(MAX_SIZE)),
            data: Vec::new(),
        });
        e.array(14)
            .and_then(|e| e.u8(VERSION))
            .and_then(|e| e.u64(self.config.rng_seed))
            .map_err(bad)?;
        if self.session.saved_values.is_empty() {
            encode_saved(&mut e, &self.session.saved)?;
        } else {
            // Idle checkpoints remain available without a replay journal.
            // Encode the committed tree only on an explicit snapshot request.
            e.array(self.session.saved_values.len() as u64)
                .map_err(bad)?;
            for entry in &self.session.saved_values {
                e.array(3).and_then(|e| e.str(&entry.key)).map_err(bad)?;
                let mut buf = Buffer {
                    bytes: ByteBudget::new(e.writer().bytes.remaining()),
                    data: Vec::new(),
                };
                serde_json::to_writer(&mut buf, &entry.value).map_err(bad)?;
                e.str(std::str::from_utf8(&buf.data).map_err(bad)?)
                    .and_then(|e| e.u8(entry.label.bits()))
                    .map_err(bad)?;
            }
        }
        encode_saved(&mut e, &self.session.helpers)?;
        e.array(self.bridge.effects.len() as u64).map_err(bad)?;
        for (name, class) in &self.bridge.effects {
            let code = EFFECTS
                .iter()
                .position(|v| v == class)
                .ok_or(VmError::Snapshot)?;
            e.array(2)
                .and_then(|e| e.str(name))
                .and_then(|e| e.u8(code as u8))
                .map_err(bad)?;
        }
        let source = self.program.as_ref().map_or("", |p| p.source.as_str());
        e.str(source)
            .and_then(|e| e.u64(if active { self.session.steps } else { 0 }))
            .and_then(|e| e.u64(self.bridge.quiesce))
            .and_then(|e| e.bool(self.session.policy.is_some()))
            .and_then(|e| e.bool(self.session.call_policy.is_some()))
            .and_then(|e| {
                e.bool(if active {
                    self.session.secret_at_load
                } else {
                    self.has_read_secret()
                })
            })
            .map_err(bad)?;
        // Bindings and replies reproduce any latch transitions during this run.
        let dates = if active {
            self.session.date_observations.as_slice()
        } else {
            &[]
        };
        e.array(dates.len() as u64).map_err(bad)?;
        for &date in dates {
            e.f64(date).map_err(bad)?;
        }
        if active {
            e.array(self.session.bindings.len() as u64).map_err(bad)?;
            for (destination, entry) in &self.session.bindings {
                e.array(4)
                    .and_then(|e| e.bool(*destination == Destination::Global))
                    .and_then(|e| e.str(&entry.key))
                    .and_then(|e| e.str(&entry.text))
                    .and_then(|e| e.u8(entry.label.bits()))
                    .map_err(bad)?;
            }
        } else {
            e.array(0).map_err(bad)?;
        }
        let events = if active {
            self.session.events.as_slice()
        } else {
            &[]
        };
        e.array(events.len() as u64).map_err(bad)?;
        for event in events {
            let detailed = event.meter.is_some() || event.tool_step.is_some();
            e.array(if detailed { 8 } else { 6 })
                .and_then(|e| e.u64(event.step))
                .and_then(|e| e.u64(event.call.0))
                .and_then(|e| e.str(&event.data))
                .and_then(|e| e.u8(event.label.bits()))
                .and_then(|e| e.bool(event.error.is_some()))
                .and_then(|e| e.str(event.error.as_deref().unwrap_or("")))
                .map_err(bad)?;
            if detailed {
                e.encode(event.meter.as_deref())
                    .and_then(|e| e.encode(event.tool_step.as_deref()))
                    .map_err(bad)?;
            }
        }
        Ok(e.into_writer().data)
    }

    /// Restore a trusted checkpoint without policies. For protected snapshots
    /// supply the original hooks via [`Self::restore_with_call_policy`].
    pub fn restore(input: &[u8], config: VmConfig) -> Exec<Self> {
        Self::restore_with_policy(input, config, None)
    }
    pub fn restore_with_policy(
        input: &[u8],
        config: VmConfig,
        policy: Option<LabelPolicy>,
    ) -> Exec<Self> {
        Self::restore_with_call_policy(input, config, policy, None)
    }

    /// Restore with both policy hooks. Neither hook is serialized.
    pub fn restore_with_call_policy(
        input: &[u8],
        mut config: VmConfig,
        policy: Option<LabelPolicy>,
        call_policy: Option<CallPolicy>,
    ) -> Exec<Self> {
        if input.len() > MAX_SIZE || input.len() > config.max_heap_bytes {
            return Err(VmError::Snapshot);
        }
        let mut d = Decoder::new(input);
        let version = match (count(&mut d)?, d.u8().map_err(bad)?) {
            (10, 1) => 1,
            (11, 2) => 2,
            (14, VERSION) => VERSION,
            _ => return Err(VmError::Snapshot),
        };
        config.rng_seed = d.u64().map_err(bad)?;
        let mut vm = Self::new(config);
        vm.session.saved = read_saved(&mut d, &mut vm.bytes)?;
        vm.session.helpers = read_saved(&mut d, &mut vm.bytes)?;
        let mut tools = Vec::new();
        for _ in 0..count(&mut d)? {
            expect(&mut d, 2)?;
            let name = vm.bytes.copy(d.str().map_err(bad)?)?;
            let effect = *EFFECTS
                .get(d.u8().map_err(bad)? as usize)
                .ok_or(VmError::Snapshot)?;
            vm.bytes.push(&mut tools, (name, effect))?;
        }
        vm.bridge.effects = tools;
        // Match live registrations before the first GC safepoint. Delaying
        // this charge until dispatch can change the number of replay slices.
        vm.sync_effects_map()?;
        let source = d.str().map_err(bad)?;
        let steps = d.u64().map_err(bad)?;
        if steps > MAX_STEPS || steps > vm.config.max_fuel {
            return Err(VmError::Snapshot);
        }
        vm.set_quiesce_ms(d.u64().map_err(bad)?);
        if d.bool().map_err(bad)? && policy.is_none() {
            return Err(VmError::Snapshot);
        }
        vm.set_label_policy(policy);
        vm.session.has_read_secret = vm.session.saved.iter().any(|entry| entry.label.is_secret());
        if version == VERSION {
            if d.bool().map_err(bad)? && call_policy.is_none() {
                return Err(VmError::Snapshot);
            }
            vm.session.has_read_secret |= d.bool().map_err(bad)?;
        }
        vm.set_call_policy(call_policy);
        let dates = if version == VERSION {
            count(&mut d)?
        } else {
            0
        };
        if steps == 0 {
            if dates != 0
                || version == 2
                || (version == VERSION && count(&mut d)? != 0)
                || count(&mut d)? != 0
                || !source.is_empty()
                || d.position() != input.len()
            {
                return Err(VmError::Snapshot);
            }
            return Ok(vm);
        }
        let program = compile_script(source, &vm.config.compile)?;
        vm.load(program);
        // Keep the journal intact for another snapshot after restoring. Older
        // checkpoints have no clock journal, so they cannot replay clock reads.
        for _ in 0..dates {
            vm.bytes
                .push(&mut vm.session.date_observations, d.f64().map_err(bad)?)?;
        }
        vm.session.replay_date = Some(0);
        if version >= 2 {
            for _ in 0..count(&mut d)? {
                expect(&mut d, 4)?;
                let global = d.bool().map_err(bad)?;
                let key = d.str().map_err(bad)?;
                let input = serde_json::from_str(d.str().map_err(bad)?).map_err(bad)?;
                let tag = label(&mut d)?;
                if global {
                    vm.set_global_json(key, input, tag)?;
                } else {
                    vm.set_state_entry(key, input, tag)?;
                }
            }
        }
        for _ in 0..count(&mut d)? {
            let fields = count(&mut d)?;
            if !matches!(fields, 6 | 8) {
                return Err(VmError::Snapshot);
            }
            let step = d.u64().map_err(bad)?;
            if step > steps || step < vm.session.steps || step == 0 {
                return Err(VmError::Snapshot);
            }
            vm.replay_until(step)?;
            let id = CallId(d.u64().map_err(bad)?);
            let data = d.str().map_err(bad)?;
            let tag = label(&mut d)?;
            let rejected = d.bool().map_err(bad)?;
            let kind = d.str().map_err(bad)?;
            if fields == 8 {
                if !rejected {
                    return Err(VmError::Snapshot);
                }
                let meter = d.decode().map_err(bad)?;
                let tool_step = d.decode().map_err(bad)?;
                vm.reject_with_detail_labeled(id, kind, data, meter, tool_step, tag)?;
            } else if rejected {
                vm.reject_with_detail_labeled(id, kind, data, None, None, tag)?;
            } else {
                // Use the ordinary delivery path to keep fuel, GC safepoints
                // and labels identical across multi-slice replays.
                let value = serde_json::from_str(data).map_err(bad)?;
                vm.resume(id, value, tag)?;
            }
        }
        if d.position() != input.len() {
            return Err(VmError::Snapshot);
        }
        vm.replay_until(steps)?;
        if vm.session.replay_date.take() != Some(dates)
            || !vm.session.suspended
            || vm.bridge.pending.is_some()
        {
            return Err(VmError::Snapshot);
        }
        Ok(vm)
    }
    fn replay_until(&mut self, step: u64) -> Exec {
        while self.session.steps < step {
            if !matches!(self.step()?, StepResult::Yielded | StepResult::Suspended(_)) {
                return Err(VmError::Snapshot);
            }
        }
        Ok(())
    }
}
