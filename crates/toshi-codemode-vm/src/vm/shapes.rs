//! VM-local object layouts and polymorphic caches. No arena IDs survive in either table.
use super::*;
use crate::bytecode::PropSite;

pub(super) const ROOT: u32 = 1;
const MAX_SHAPES: usize = 4096;
const MAX_FIELDS: usize = 64;
const MAX_CHILDREN: usize = 64;
const MAX_KEY_BYTES: usize = 64;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Field {
    shape: u32,
    slot: u32,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Append {
    from: u32,
    to: u32,
    slot: u32,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct PropIc {
    fields: [Field; 4],
    append: Append,
    megamorphic: bool,
}

const _: () = assert!(size_of::<PropIc>() == 48);

impl PropIc {
    #[inline]
    fn slot(&self, shape: u32) -> Option<usize> {
        if shape == 0 || self.megamorphic {
            return None;
        }
        self.fields
            .iter()
            .find(|f| f.shape == shape)
            .map(|f| f.slot as usize)
    }

    pub(super) fn record(&mut self, shape: u32, slot: usize, parent: Option<u32>) {
        if shape == 0 || self.megamorphic {
            return;
        }
        let slot = slot as u32;
        let Some(field) = self
            .fields
            .iter_mut()
            .find(|f| f.shape == 0 || f.shape == shape)
        else {
            self.megamorphic = true;
            self.append = Append::default();
            return;
        };
        *field = Field { shape, slot };
        if let Some(from) = parent {
            self.append = Append {
                from,
                to: shape,
                slot,
            };
        }
    }
}

pub(super) enum WriteHit {
    Existing(Id, usize),
    Append(Id, u32),
}

// An append-only trie. Sibling lists are short (usually one child), bounded,
// and have deterministic lookup cost independent of the VM's hash seed.
#[derive(Debug)]
struct Transition {
    key: String,
    sibling: u32,
    child: u32,
}

#[derive(Debug, Default)]
pub(super) struct ShapeTable {
    first: u32,
    edges: Vec<Transition>,
}

impl ShapeTable {
    pub(super) fn bytes(&self) -> usize {
        self.edges.capacity() * size_of::<Transition>()
            + self
                .edges
                .iter()
                .map(|edge| edge.key.capacity())
                .sum::<usize>()
    }

    fn transition(
        &mut self,
        parent: u32,
        key: &str,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Exec<u32> {
        if parent == 0 || key.len() > MAX_KEY_BYTES {
            return Ok(0);
        }
        let first = if parent == ROOT {
            self.first
        } else {
            self.edges[parent as usize - 2].child
        };
        let mut id = first;
        let mut count = 0;
        while id != 0 {
            let edge = &self.edges[id as usize - 2];
            fuel.consume(1 + key.len().min(edge.key.len()) as u64)?;
            if edge.key == key {
                return Ok(id);
            }
            id = edge.sibling;
            count += 1;
        }
        if count >= MAX_CHILDREN || self.edges.len() >= MAX_SHAPES {
            return Ok(0);
        }
        let id = self.edges.len() as u32 + 2;
        let key = bytes.copy(key)?;
        bytes.push(
            &mut self.edges,
            Transition {
                key,
                sibling: first,
                child: 0,
            },
        )?;
        if parent == ROOT {
            self.first = id;
        } else {
            self.edges[parent as usize - 2].child = id;
        }
        Ok(id)
    }
}

impl Vm {
    pub(super) fn resize_prop_ics(&mut self, chunk: &Chunk) -> Exec {
        let len = chunk.prop_sites as usize;
        let added = len.checked_sub(self.prop_ics.len()).ok_or_else(invalid)?;
        self.fuel.consume(added as u64)?;
        self.bytes.grow_vec(&mut self.prop_ics, added)?;
        self.prop_ics.resize(len, PropIc::default());
        Ok(())
    }

    pub(super) fn set_object(
        &mut self,
        id: Id,
        key: Value,
        value: Value,
        string: bool,
        site: Option<u32>,
    ) -> Exec {
        let entry = self.property(id, key)?;
        let name = &*self.heap.text(key)?;
        let is_stack = name == "stack";
        let Cell::Object(fields, shape) = self.heap.get(id)? else {
            return Err(invalid());
        };
        let parent = *shape;
        let next = if fields.tag().is_some()
            || !string
            || parent == 0
            || (entry.is_none() && fields.len() >= MAX_FIELDS)
        {
            0
        } else if entry.is_none() {
            self.shapes
                .transition(parent, name, &mut self.bytes, &mut self.fuel)?
        } else {
            parent
        };
        let Cell::Object(fields, shape) = self.heap.get_mut(id)? else {
            return Err(invalid());
        };
        let slot = if let Some((i, _)) = entry {
            fields.write(&mut self.bytes, i, key.label, value)?;
            i
        } else if is_stack && let Some(stack) = fields.tag_mut().and_then(|tag| tag.stack.as_mut())
        {
            *stack = value.tagged(key.label);
            return Ok(());
        } else {
            fields.push(&mut self.bytes, key, value)?;
            fields.len() - 1
        };
        *shape = next;
        self.heap.join_label(id, key.label.join(value.label))?;
        if let Some(site) = site {
            // Only a successful absent-key lookup can certify an append.
            self.prop_ics[site as usize].record(next, slot, entry.is_none().then_some(parent));
        }
        Ok(())
    }

    #[inline]
    pub(super) fn cached_write(
        &self,
        site: PropSite,
        obj: Value,
        can_grow: bool,
    ) -> Option<WriteHit> {
        let Kind::Object(id) = obj.kind else {
            return None;
        };
        self.write_slot(site, id, can_grow)
    }

    #[inline]
    fn write_slot(&self, site: PropSite, id: Id, can_grow: bool) -> Option<WriteHit> {
        let Cell::Object(fields, shape) = self.heap.get(id).ok()? else {
            return None;
        };
        let ic = &self.prop_ics[site.ic as usize];
        if let Some(slot) = ic.slot(*shape) {
            return Some(WriteHit::Existing(id, slot));
        }
        let append = ic.append;
        if *shape != 0
            && *shape == append.from
            && fields.len() == append.slot as usize
            && (can_grow || fields.can_append())
            && !self.heap.has_index(id)
        {
            return Some(WriteHit::Append(id, append.to));
        }
        None
    }

    #[inline]
    pub(super) fn write_raw(
        &mut self,
        site: PropSite,
        obj: RawValue,
        value: RawValue,
    ) -> Option<()> {
        // The batch is trusted: no aggregate change or label allocation.
        let id = obj.object()?;
        let hit = self.write_slot(site, id, false)?;
        let Cell::Object(fields, shape) = self.heap.get_mut(id).ok()? else {
            return None;
        };
        match hit {
            WriteHit::Existing(_, slot) => fields.overwrite_raw(slot, value)?,
            WriteHit::Append(_, to) => {
                let key = *self.text_constants.get(site.key as usize)?;
                if key == RawValue::HOLE {
                    return None;
                }
                fields.append_raw(key, value);
                *shape = to;
            }
        }
        Some(())
    }

    #[inline]
    fn cached_field(&self, site: PropSite, id: Id) -> Option<(RawValue, Label)> {
        let Cell::Object(fields, shape) = self.heap.get(id).ok()? else {
            return None;
        };
        fields.read(self.prop_ics[site.ic as usize].slot(*shape)?)
    }

    #[inline]
    pub(super) fn cached_raw(&self, site: PropSite, obj: RawValue) -> Option<RawValue> {
        let (raw, label) = self.cached_field(site, obj.object()?)?;
        (label == Label::TRUSTED_LOCAL).then_some(raw)
    }

    #[inline]
    pub(super) fn cached_get(&self, site: PropSite, obj: Value) -> Option<Value> {
        let Kind::Object(id) = obj.kind else {
            return None;
        };
        let (raw, label) = self.cached_field(site, id)?;
        Some(Value {
            kind: raw.kind(),
            label: label.join(obj.label),
        })
    }

    #[inline]
    pub(super) fn get_prop(&mut self, chunk: &Chunk, site: PropSite, obj: Value) -> Exec<Value> {
        if let Some(value) = self.cached_get(site, obj) {
            self.fuel.consume(1)?;
            return Ok(value);
        } else if matches!(
            obj.kind,
            Kind::Array(_)
                | Kind::Static(_)
                | Kind::Inline(_)
                | Kind::Text(_)
                | Kind::Map(_)
                | Kind::Set(_)
        ) {
            let name = site.name(chunk)?;
            if name.len() <= 32
                && let Some(v) = self.builtin_named(obj, name)?
            {
                self.fuel.consume(name.len() as u64)?;
                return Ok(v.tagged(obj.label));
            }
        }
        self.get_prop_miss(chunk, site, obj)
    }

    #[cold]
    fn get_prop_miss(&mut self, chunk: &Chunk, site: PropSite, obj: Value) -> Exec<Value> {
        let key = self.prop_key(chunk, site)?;
        self.get_at(obj, key, Some(site.ic))
    }

    pub(super) fn prop_key(&mut self, chunk: &Chunk, site: PropSite) -> Exec<Value> {
        self.intern_text(site.key as usize, site.name(chunk)?)
    }

    #[inline]
    pub(super) fn set_prop(
        &mut self,
        chunk: &Chunk,
        site: PropSite,
        obj: Value,
        value: Value,
    ) -> Exec {
        if let Some(hit) = self.cached_write(site, obj, true) {
            self.fuel.consume(1)?;
            return self.write_hit(chunk, site, hit, value);
        }
        self.set_prop_miss(chunk, site, obj, value)
    }

    #[inline]
    pub(super) fn write_hit(
        &mut self,
        chunk: &Chunk,
        site: PropSite,
        hit: WriteHit,
        value: Value,
    ) -> Exec {
        match hit {
            WriteHit::Existing(id, slot) => {
                let Cell::Object(fields, _) = self.heap.get_mut(id)? else {
                    return Err(invalid());
                };
                fields.write(&mut self.bytes, slot, Label::TRUSTED_LOCAL, value)?;
                self.heap.join_label(id, value.label)
            }
            WriteHit::Append(id, to) => {
                let key = self.prop_key(chunk, site)?;
                let Cell::Object(fields, shape) = self.heap.get_mut(id)? else {
                    return Err(invalid());
                };
                fields.push(&mut self.bytes, key, value)?;
                *shape = to;
                self.heap.join_label(id, key.label.join(value.label))
            }
        }
    }

    #[cold]
    fn set_prop_miss(&mut self, chunk: &Chunk, site: PropSite, obj: Value, value: Value) -> Exec {
        let key = self.prop_key(chunk, site)?;
        self.set_at(obj, key, value, Some(site.ic))
    }
}

impl PropSite {
    fn name(self, chunk: &Chunk) -> Exec<&str> {
        match chunk.pool.get(self.key as usize) {
            Some(Constant::Text(name)) => Ok(name),
            _ => Err(invalid()),
        }
    }
}

// These tests check actual cache hits as well as observable JS behavior.
#[cfg(test)]
mod tests {
    use super::*;

    fn shape(vm: &Vm, obj: Value) -> u32 {
        let Cell::Object(_, shape) = vm.heap.get(obj.id().unwrap()).unwrap() else {
            panic!("expected object")
        };
        *shape
    }

    fn drive(vm: &mut Vm) -> Exec<StepResult> {
        loop {
            let step = vm.step()?;
            if !matches!(step, StepResult::Yielded) {
                return Ok(step);
            }
        }
    }

    fn sites(vm: &mut Vm) -> Exec<(Chunk, PropSite, PropSite)> {
        let chunk = Chunk {
            prop_sites: 2,
            pool: vec![Constant::Text("x".into())],
            ..Default::default()
        };
        vm.resize_prop_ics(&chunk)?;
        Ok((
            chunk,
            PropSite { key: 0, ic: 0 },
            PropSite { key: 0, ic: 1 },
        ))
    }

    #[test]
    fn four_layouts_hit_then_fifth_disables_reads_writes_and_appends() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let (chunk, read, write) = sites(&mut vm)?;
        let mut rows = Vec::new();
        for n in 0..5 {
            let row = vm.object()?;
            for i in 0..n {
                let key = vm.text(&format!("k{i}"))?;
                vm.set(row, key, Value::UNDEFINED)?;
            }
            vm.set_prop(&chunk, write, row, Value::number(n as f64))?;
            vm.get_prop(&chunk, read, row)?;
            rows.push(row);
            if n == 3 {
                let fuel = vm.fuel.consumed();
                for (i, &obj) in rows.iter().enumerate() {
                    let v = Value::number(i as f64 + 10.);
                    vm.set_prop(&chunk, write, obj, v)?;
                    assert_eq!(vm.get_prop(&chunk, read, obj)?.kind, v.kind);
                }
                assert_eq!(vm.fuel.consumed() - fuel, 8);
            }
        }
        let frozen = vm.prop_ics.clone();
        assert!(frozen.iter().all(|ic| ic.megamorphic));
        rows.push(vm.object()?);
        for row in rows {
            assert!(vm.cached_get(read, row).is_none());
            assert!(vm.cached_write(write, row, true).is_none());
            vm.set_prop(&chunk, write, row, Value::number(42.))?;
            assert_eq!(
                vm.get_prop(&chunk, read, row)?.kind,
                Value::number(42.).kind
            );
        }
        assert_eq!(vm.prop_ics, frozen);
        Ok(())
    }

    #[test]
    fn append_hits_preserve_stack_results_and_provenance() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let (chunk, read, write) = sites(&mut vm)?;
        for op in [Op::SetProp(write), Op::DefineProp(write)] {
            let a = vm.object()?;
            let b = vm.object()?;
            let prefix = vm.text("prefix")?;
            vm.set(a, prefix, Value::UNDEFINED)?;
            vm.set(b, prefix.tagged(Label::SECRET), Value::UNDEFINED)?;
            vm.push(a)?;
            vm.push(Value::number(1.))?;
            vm.execute(&chunk, op)?;
            vm.pop()?;
            vm.get_prop(&chunk, read, a)?;
            assert!(matches!(
                vm.cached_write(write, b, true),
                Some(WriteHit::Append(..))
            ));
            let v = Value::number(2.).tagged(Label::UNTRUSTED_EXTERNAL);
            vm.push(b)?;
            vm.push(v)?;
            let fuel = vm.fuel.consumed();
            vm.execute(&chunk, op)?;
            let expected = if matches!(op, Op::SetProp(_)) { v } else { b };
            assert_eq!(vm.pop()?.kind, expected.kind);
            assert_eq!(shape(&vm, a), shape(&vm, b));
            let hit = vm.get_prop(&chunk, read, b)?;
            assert_eq!(vm.fuel.consumed() - fuel, 2);
            assert_eq!(hit.kind, v.kind);
            assert_eq!(hit.label, v.label);
            let both = Label::SECRET.join(v.label);
            assert_eq!(vm.heap.label(b)?, both);
            assert_eq!(
                vm.cached_get(read, b.tagged(Label::SECRET)).unwrap().label,
                both
            );
            assert_eq!(vm.heap.label(a)?, Label::TRUSTED_LOCAL);
        }
        Ok(())
    }

    #[test]
    fn deleted_and_tagged_objects_bypass_both_caches() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let (chunk, read, write) = sites(&mut vm)?;
        let row = vm.object()?;
        let key = vm.prop_key(&chunk, read)?;
        vm.set_prop(&chunk, write, row, Value::number(1.))?;
        vm.get_prop(&chunk, read, row)?;
        vm.delete_prop(row, key)?;
        let frozen = vm.prop_ics.clone();
        for obj in [row, vm.make_error(None, "Error", key)?] {
            assert_eq!(shape(&vm, obj), 0);
            assert!(vm.cached_write(write, obj, true).is_none());
            vm.set_prop(&chunk, write, obj, Value::number(3.))?;
            assert_eq!(shape(&vm, obj), 0);
            assert!(vm.cached_write(write, obj, true).is_none());
            assert!(vm.cached_get(read, obj).is_none());
            assert_eq!(vm.get_prop(&chunk, read, obj)?.kind, Value::number(3.).kind);
        }
        assert_eq!(vm.prop_ics, frozen);
        Ok(())
    }

    #[test]
    fn repeated_literals_overwrite_duplicate_keys_without_appending() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let program = crate::compile_script(
            r#"
            let result;
            for (let i=0; i<4; i++) {
                const x = {a:1, a:2}, y = {a:1, b:2, a:3};
                const z = {"__proto__":7, ...x, ["a"]:i, "b":4, sum(){return this.a+this.b}};
                result = [x.a, Object.keys(x), y.a, Object.keys(y), z.__proto__, z.sum()];
            }
            return result;
        "#,
            &Default::default(),
        )?;
        let code = &program.chunk.code;
        assert_eq!(
            code.iter()
                .filter_map(|op| match op {
                    Op::ObjectCap(n) => Some(*n),
                    Op::Object => Some(0),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [1, 2, 0]
        );
        assert_eq!(
            code.iter()
                .filter(|op| matches!(op, Op::DefineProp(_)))
                .count(),
            8
        );
        assert_eq!(code.iter().filter(|op| matches!(op, Op::Define)).count(), 1);
        vm.load(program);
        let StepResult::Completed(out) = drive(&mut vm)? else {
            panic!()
        };
        assert_eq!(
            out.value,
            serde_json::json!([2, ["a"], 3, ["a", "b"], 7, 7])
        );
        Ok(())
    }

    #[test]
    fn indexed_append_agrees_with_static_and_dynamic_reads() -> Exec {
        let fields = (0..29)
            .map(|i| format!("k{i}:{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let mut vm = Vm::new(VmConfig::default());
        vm.load(crate::compile_script(
            &format!(
                r#"
            const results=[];
            for (let i=0; i<3; i++) {{
                const obj = {{{fields}}};
                // Force the index to exist even on a fully cached literal.
                const first = obj["k"+0];
                obj.k29 = i;
                results.push([first, obj.k29, obj["k"+29], Object.keys(obj).length]);
            }}
            return results;
        "#
            ),
            &Default::default(),
        )?);
        let StepResult::Completed(out) = drive(&mut vm)? else {
            panic!()
        };
        assert_eq!(
            out.value,
            serde_json::json!([[0, 0, 0, 30], [0, 1, 1, 30], [0, 2, 2, 30]])
        );
        Ok(())
    }

    #[cfg(feature = "snapshots")]
    #[test]
    fn replay_rebuilds_polymorphic_and_append_caches_at_the_same_fuel() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        vm.register_tool("read", crate::EffectClass::PureRead)?;
        vm.load(crate::compile_script(
            r#"
            let sum=0;
            for (let i=0; i<400; i++) {
                const row = i%2 ? {x:i} : {a:0, x:i};
                row.y = i; row.x += row.y;
                sum += row.x;
                if (i===199) sum += await tools.read();
            }
            return sum;
        "#,
            &Default::default(),
        )?);
        let StepResult::Suspended(wait) = drive(&mut vm)? else {
            panic!()
        };
        let mut restored = Vm::restore(&vm.snapshot()?, VmConfig::default())?;
        assert_eq!(vm.fuel.consumed(), restored.fuel.consumed());
        assert_eq!(vm.prop_ics, restored.prop_ics);
        let finish = |vm: &mut Vm| -> Exec<Outcome> {
            vm.resume(wait.to_dispatch[0].id, serde_json::json!(1), Label::SECRET)?;
            let StepResult::Completed(out) = drive(vm)? else {
                panic!()
            };
            Ok(out)
        };
        let a = finish(&mut vm)?;
        let b = finish(&mut restored)?;
        assert_eq!(a.value, 159601);
        assert_eq!(a.value, b.value);
        assert_eq!(a.label, b.label);
        assert_eq!(a.fuel_consumed, b.fuel_consumed);
        Ok(())
    }

    #[test]
    fn shapes_share_slots_without_sharing_labels() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let a = vm.object()?;
        let b = vm.object()?;
        let key = vm.text("x")?;
        assert_eq!(shape(&vm, a), ROOT);
        vm.set(a, key, Value::number(1.))?;
        vm.set(b, key.tagged(Label::SECRET), Value::number(2.))?;
        assert_eq!(shape(&vm, a), shape(&vm, b));
        assert!(shape(&vm, a) > ROOT);
        let (chunk, read, write) = sites(&mut vm)?;
        vm.get_prop(&chunk, read, a)?;
        vm.set_prop(&chunk, write, a, Value::number(5.))?;
        assert!(
            vm.prop_ics
                .iter()
                .all(|ic| ic.slot(shape(&vm, a)) == Some(0))
        );
        let fuel = vm.fuel.consumed();
        let value = Value::number(8.).tagged(Label::UNTRUSTED_EXTERNAL);
        vm.set_prop(&chunk, write, b, value)?;
        let hit = vm.get_prop(&chunk, read, b)?;
        assert_eq!(vm.fuel.consumed() - fuel, 2);
        assert_eq!(hit.kind, value.kind);
        assert_eq!(hit.label, Label::SECRET.join(value.label));
        assert!(vm.heap.label(b)?.is_untrusted());
        assert_eq!(
            vm.get_prop(&chunk, read, a.tagged(Label::SECRET))?.label,
            Label::SECRET
        );
        vm.delete_prop(b, key)?;
        vm.set(b, key, value)?;
        assert_eq!(shape(&vm, b), 0);
        let err = vm.make_error(None, "Error", key)?;
        assert_eq!(shape(&vm, err), 0);
        vm.load(crate::compile_script("return 0", &Default::default())?);
        assert!(vm.prop_ics.is_empty() && vm.shapes.edges.is_empty());
        Ok(())
    }

    #[test]
    fn transitions_are_bounded_and_never_reuse_ids() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let mut first = 0;
        for i in 0..=MAX_CHILDREN {
            let obj = vm.object()?;
            let key = vm.text(&i.to_string())?;
            vm.set(obj, key, Value::UNDEFINED)?;
            if i == 0 {
                first = shape(&vm, obj);
            }
            assert_eq!(shape(&vm, obj) == 0, i == MAX_CHILDREN);
        }
        let obj = vm.object()?;
        let key = vm.text("0")?;
        vm.set(obj, key, Value::UNDEFINED)?;
        assert_eq!(shape(&vm, obj), first);
        vm.set(obj, Value::number(1.), Value::UNDEFINED)?;
        assert_eq!(shape(&vm, obj), 0);
        Ok(())
    }
}
