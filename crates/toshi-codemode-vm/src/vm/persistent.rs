//! Persistent cells share a realm and append bytecode so old closure indices stay valid.
use super::*;

#[derive(Debug, Default)]
pub(super) struct Persistence {
    pub active: bool,
    pub poisoned: bool,
    // Only parked between cells. While stepping, Vm::program owns the same program.
    pub base: Option<Program>,
}

/// A user-defined global, described without serializing its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistentVar {
    pub name: String,
    pub summary: String,
    pub label: Label,
}

fn storage<T>(v: &Vec<T>) -> usize {
    v.capacity() * size_of::<T>()
}

fn program_bytes(program: &Program) -> usize {
    let chunk = &program.chunk;
    size_of::<crate::compiler::ProgramInner>()
        + 2 * size_of::<usize>() // Arc counters
        + program.source.capacity()
        + program.options.known_tools.as_ref().map_or(0, |names| {
            storage(names) + names.iter().map(String::capacity).sum::<usize>()
        })
        + storage(&chunk.code)
        + storage(&chunk.locations)
        + storage(&chunk.functions)
        + storage(&chunk.pool)
        + chunk.pool.iter().map(|k| match k {
            Constant::Text(s) => s.capacity(),
            Constant::Number(_) => 0,
        }).sum::<usize>()
}

impl Vm {
    /// Bytes currently charged to the VM's heap budget.
    #[must_use]
    pub const fn heap_bytes_used(&self) -> usize {
        self.bytes.used()
    }

    /// Maximum bytes chargeable to the VM's heap budget.
    #[must_use]
    pub const fn heap_bytes_limit(&self) -> usize {
        self.bytes.limit()
    }

    /// Load a cell, retaining live globals, state, closures and tool registrations
    /// from preceding cells. Lexical declarations are local to each cell.
    ///
    /// Drive [`Self::step`] to completion or JS failure before loading the next
    /// cell. A resource failure requires a fresh [`Self::load`]. Linked code
    /// counts against the heap limit until that reset.
    pub fn load_persistent(&mut self, program: Program) -> Result<(), VmError> {
        if self.persistent.poisoned {
            return Err(VmError::Runtime(RuntimeError::new(
                "Error",
                "VM requires load after a fatal execution error",
            )));
        }
        if self.program.is_some() || self.bridge.pending.is_some() || !self.nursery.is_idle() {
            return Err(VmError::Runtime(RuntimeError::new(
                "Error",
                "cannot load a cell while another run is active",
            )));
        }
        let result = if let Some(base) = self.persistent.base.take() {
            self.link_cell(base, program)
        } else {
            let cost = program_bytes(&program);
            self.load(program);
            self.persistent.active = true;
            // Suspended replay from a single source cannot recreate a live realm.
            self.session.opaque = true;
            self.bytes.try_alloc(cost)
        };
        if result.is_err() {
            self.persistent.poisoned = true;
            self.program = None;
        }
        result
    }

    pub(super) fn reset_turn(&mut self) {
        self.match_cache.clear(&mut self.bytes);
        self.nursery = CallNursery::new();
        self.nursery.set_quiesce_ms(self.bridge.quiesce);
        self.frame = Frame::default();
        self.console = Vec::new();
        self.console_bytes = 0;
        self.fuel = FuelBudget::new(self.config.max_fuel);
        self.fuel.set_cpu_budget(self.config.cpu_budget);
    }

    fn link_cell(&mut self, mut base: Program, program: Program) -> Exec {
        self.reset_turn();
        self.bridge.reset_calls();
        self.heap.reset_tasks();
        self.stack.clear();
        self.frames.clear();
        self.handlers.clear();
        self.method_keys.clear();

        // Forget replay events and pending commits, but never rehydrate over
        // live objects (including host updates made between cells).
        let session = &mut self.session;
        let roots = (session.global_this, session.state, session.registry);
        session.begin();
        (session.global_this, session.state, session.registry) = roots;
        session.prepared = true;
        session.opaque = true;

        self.collect()?;
        // A shared compilation may shrink to its length on copy-on-write.
        base.chunk_mut();
        self.reconcile_bytes(&base)?;
        let chunk = base.chunk_mut();
        self.frame.pc = chunk.link(program.into_chunk(), &mut self.bytes)?;
        self.resize_prop_ics(chunk)?;
        let added = chunk.pool.len() - self.text_constants.len();
        self.bytes.grow_vec(&mut self.text_constants, added)?;
        self.text_constants.resize(chunk.pool.len(), RawValue::HOLE);
        self.program = Some(base);
        Ok(())
    }

    fn reconcile_bytes(&mut self, base: &Program) -> Exec {
        // A turn also charges data moved out to the host (wait sets, results,
        // reports). Reconcile against surviving allocations, not just dropped
        // vectors, so those charges cannot accumulate or erase live charges.
        let retained = self.heap.retained_bytes()
            + self.shapes.bytes()
            + self.bridge.effects_bytes()
            + program_bytes(base)
            + storage(&self.text_constants)
            + storage(&self.prop_ics)
            + storage(&self.method_keys)
            + storage(&self.frames)
            + storage(&self.handlers)
            + self.stack.bytes();
        self.bytes
            .release(self.bytes.used().saturating_sub(retained));
        self.bytes
            .try_alloc(retained.saturating_sub(self.bytes.used()))?;
        self.prepare_storage(false)
    }

    /// Describe up to 64 own user globals in insertion order, without running JS.
    #[must_use]
    pub fn persistent_vars(&self) -> Vec<PersistentVar> {
        let Some(id) = self.session.global_this.and_then(Value::id) else {
            return Vec::new();
        };
        let Ok(Cell::Object(fields, _)) = self.heap.get(id) else {
            return Vec::new();
        };
        fields
            .iter()
            .filter_map(|(key, value)| {
                let name = self.heap.borrow_text(&key).ok()?;
                if matches!(name, "args" | "eval" | "$__f")
                    || name.starts_with("__toshi_")
                    || Atom::lookup(name).is_some_and(|k| properties::GLOBAL_NAMES.contains(&k))
                {
                    return None;
                }
                Some(PersistentVar {
                    name: name.to_owned(),
                    summary: self.value_summary(value).ok()?,
                    label: key.label.join(self.heap.label(value).ok()?),
                })
            })
            .take(64)
            .collect()
    }

    fn value_summary(&self, value: Value) -> Exec<String> {
        Ok(match value.kind {
            Kind::Undefined | Kind::Hole | Kind::Uninitialized => "undefined".into(),
            Kind::Null => "null".into(),
            Kind::Bool(_) => "Boolean".into(),
            Kind::Number(_) => "Number".into(),
            Kind::Static(_) | Kind::Inline(_) | Kind::Text(_) => {
                format!("String({})", self.summary_units(value)?)
            }
            Kind::Array(id) => format!("Array({})", self.heap.array(id)?.len()),
            Kind::Object(id) => {
                let Cell::Object(fields, _) = self.heap.get(id)? else {
                    return Err(invalid());
                };
                format!("Object({})", fields.len())
            }
            Kind::Map(id) | Kind::Set(id) => {
                let (name, width) = if matches!(value.kind, Kind::Map(_)) {
                    ("Map", 2)
                } else {
                    ("Set", 1)
                };
                let n = self
                    .heap
                    .array(id)?
                    .raw()
                    .iter()
                    .step_by(width)
                    .filter(|&&key| key != RawValue::HOLE)
                    .count();
                format!("{name}({n})")
            }
            Kind::Uint8Array(id) => format!("Uint8Array({} B)", self.typed_array_bytes(id)?.len()),
            Kind::Function(_) | Kind::Native(_) => "Function".into(),
            Kind::Promise(_) => "Promise".into(),
            Kind::RegExp(_) => "RegExp".into(),
            Kind::Date(_) => "Date".into(),
            Kind::Url(_) => "URL".into(),
            Kind::UrlSearchParams(_) => "URLSearchParams".into(),
            Kind::Iterator(_) => "Iterator".into(),
            Kind::Host(id) => {
                let Cell::Host(host) = self.heap.get(id)? else {
                    return Err(invalid());
                };
                let name = host.type_name();
                match host.as_text() {
                    Some(text) => format!("{name}({} B)", text.len()),
                    None => format!("{name}()"),
                }
            }
        })
    }

    // Ropes have bounded depth. Count JS code units without flattening them.
    fn summary_units(&self, value: Value) -> Exec<usize> {
        if let Kind::Text(id) = value.kind
            && let Cell::Rope {
                left,
                right,
                ascii,
                byte_len,
                ..
            } = self.heap.get(id)?
        {
            if *ascii {
                return Ok(*byte_len as usize);
            }
            return Ok(self.summary_units(Value::new(Kind::Text(*left)))?
                + self.summary_units(Value::new(right.kind()))?);
        }
        Ok(utf16_len(&self.heap.text(value)?))
    }
}
