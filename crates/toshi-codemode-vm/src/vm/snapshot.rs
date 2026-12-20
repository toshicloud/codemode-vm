//! Versioned, portable replay checkpoints. We store validated source and the
//! ordered external input journal instead of trusting arbitrary PCs, arena
//! pointers, or serialized native methods. Replay never dispatches a host call.
//! Hosts must protect snapshot confidentiality and integrity, as for source.
use super::session::Stored;
use super::*;
use crate::{CallId, EffectClass, compile_script};
use minicbor::{Decoder, Encoder, encode::Write};

const VERSION: u8 = 1;
const MAX_SIZE: usize = 1024 * 1024;
const MAX_STEPS: u64 = 65536;

#[derive(Debug)]
pub(super) struct Event {
    pub step: u64,
    pub call: CallId,
    pub data: String,
    pub error: Option<String>,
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
    pub(super) fn journal(
        &mut self,
        call: CallId,
        data: String,
        error: Option<String>,
        label: Label,
    ) -> Exec {
        self.bytes.push(
            &mut self.session.events,
            Event {
                step: self.session.steps,
                call,
                data,
                error,
                label,
            },
        )
    }

    /// Snapshot an idle VM or a suspended run with portable JSON replies.
    /// Live opaque host handles and shutdown barriers cannot cross sessions.
    pub fn snapshot(&self) -> Exec<Vec<u8>> {
        let active = self.program.is_some();
        if active
            && (!self.session.suspended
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
        e.array(10)
            .and_then(|e| e.u8(VERSION))
            .and_then(|e| e.u64(self.config.rng_seed))
            .map_err(bad)?;
        encode_saved(&mut e, &self.session.saved)?;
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
            .map_err(bad)?;
        let events = if active {
            self.session.events.as_slice()
        } else {
            &[]
        };
        e.array(events.len() as u64).map_err(bad)?;
        for event in events {
            e.array(6)
                .and_then(|e| e.u64(event.step))
                .and_then(|e| e.u64(event.call.0))
                .and_then(|e| e.str(&event.data))
                .and_then(|e| e.u8(event.label.bits()))
                .and_then(|e| e.bool(event.error.is_some()))
                .and_then(|e| e.str(event.error.as_deref().unwrap_or("")))
                .map_err(bad)?;
        }
        Ok(e.into_writer().data)
    }

    /// Restore a trusted checkpoint. For runs using a policy, supply it via
    /// restore_with_policy. Neither policies nor host code are serialized.
    pub fn restore(input: &[u8], config: VmConfig) -> Exec<Self> {
        Self::restore_with_policy(input, config, None)
    }
    pub fn restore_with_policy(
        input: &[u8],
        mut config: VmConfig,
        policy: Option<LabelPolicy>,
    ) -> Exec<Self> {
        if input.len() > MAX_SIZE || input.len() > config.max_heap_bytes {
            return Err(VmError::Snapshot);
        }
        let mut d = Decoder::new(input);
        expect(&mut d, 10)?;
        if d.u8().map_err(bad)? != VERSION {
            return Err(VmError::Snapshot);
        }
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
        let len = count(&mut d)?;
        if steps == 0 {
            if len != 0 || !source.is_empty() || d.position() != input.len() {
                return Err(VmError::Snapshot);
            }
            return Ok(vm);
        }
        let program = compile_script(source, &vm.config.compile)?;
        vm.load(program);
        for _ in 0..len {
            expect(&mut d, 6)?;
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
            if rejected {
                vm.reject(id, kind, data)?;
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
        if !vm.session.suspended || vm.bridge.pending.is_some() {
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
