//! VM-local object layouts and monomorphic caches. No arena IDs survive in either table.
use super::*;
use crate::bytecode::PropSite;

pub(super) const ROOT: u32 = 1;
const MAX_SHAPES: usize = 4096;
const MAX_FIELDS: usize = 64;
const MAX_CHILDREN: usize = 64;
const MAX_KEY_BYTES: usize = 64;

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct PropIc {
    shape: u32,
    slot: u32,
}

const _: () = assert!(size_of::<PropIc>() == 8);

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

    pub(super) fn cache_field(&mut self, site: u32, id: Id, slot: usize) -> Exec {
        let Cell::Object(_, _, shape) = self.heap.get(id)? else {
            return Err(invalid());
        };
        if *shape != 0 {
            self.prop_ics[site as usize] = PropIc {
                shape: *shape,
                slot: slot as u32,
            };
        }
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
        let name = self.heap.text(key)?;
        let is_stack = name == "stack";
        let Cell::Object(fields, _, shape) = self.heap.get(id)? else {
            return Err(invalid());
        };
        let next = if !string || (entry.is_none() && fields.len() >= MAX_FIELDS) {
            0
        } else if entry.is_none() {
            self.shapes
                .transition(*shape, name, &mut self.bytes, &mut self.fuel)?
        } else {
            *shape
        };
        let Cell::Object(fields, tag, shape) = self.heap.get_mut(id)? else {
            return Err(invalid());
        };
        let slot = if let Some((i, _)) = entry {
            let (stored_key, stored_value) = fields.get_mut(i).ok_or_else(invalid)?;
            *stored_key = stored_key.tagged(key.label);
            *stored_value = value;
            i
        } else if is_stack && let Some(stack) = tag.as_mut().and_then(|tag| tag.stack.as_mut()) {
            *stack = value.tagged(key.label);
            return Ok(());
        } else {
            self.bytes.push(fields, (key, value))?;
            fields.len() - 1
        };
        *shape = next;
        self.heap.join_label(id, key.label.join(value.label))?;
        if let Some(site) = site {
            self.cache_field(site, id, slot)?;
        }
        Ok(())
    }

    #[inline]
    pub(super) fn cached_slot(&self, site: PropSite, obj: Value) -> Option<(Id, usize)> {
        let Kind::Object(id) = obj.kind else {
            return None;
        };
        let ic = self.prop_ics[site.ic as usize];
        let Cell::Object(_, _, shape) = self.heap.get(id).ok()? else {
            return None;
        };
        (ic.shape != 0 && ic.shape == *shape).then_some((id, ic.slot as usize))
    }

    #[inline]
    pub(super) fn cached_get(&self, site: PropSite, obj: Value) -> Option<Value> {
        let (id, slot) = self.cached_slot(site, obj)?;
        let Cell::Object(fields, _, _) = self.heap.get(id).ok()? else {
            return None;
        };
        let &(key, value) = fields.get(slot)?;
        Some(value.tagged(key.label).tagged(obj.label))
    }

    #[inline]
    pub(super) fn get_prop(&mut self, chunk: &Chunk, site: PropSite, obj: Value) -> Exec<Value> {
        if let Some(value) = self.cached_get(site, obj) {
            self.fuel.consume(1)?;
            return Ok(value);
        } else if matches!(
            obj.kind,
            Kind::Array(_) | Kind::Text(_) | Kind::Static(_) | Kind::Map(_) | Kind::Set(_)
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
        if let Some(slot) = self.cached_slot(site, obj) {
            self.fuel.consume(1)?;
            return self.write_slot(slot, value);
        }
        self.set_prop_miss(chunk, site, obj, value)
    }

    #[inline]
    pub(super) fn write_slot(&mut self, (id, slot): (Id, usize), value: Value) -> Exec {
        let Cell::Object(fields, _, _) = self.heap.get_mut(id)? else {
            return Err(invalid());
        };
        fields.get_mut(slot).ok_or_else(invalid)?.1 = value;
        self.heap.join_label(id, value.label)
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
        let Cell::Object(_, _, shape) = vm.heap.get(obj.id().unwrap()).unwrap() else {
            panic!("expected object")
        };
        *shape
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
        let chunk = Chunk {
            prop_sites: 2,
            pool: vec![Constant::Text("x".into())],
            ..Default::default()
        };
        vm.resize_prop_ics(&chunk)?;
        let read = PropSite { key: 0, ic: 0 };
        let write = PropSite { key: 0, ic: 1 };
        vm.get_prop(&chunk, read, a)?;
        vm.set_prop(&chunk, write, a, Value::number(5.))?;
        assert!(vm.prop_ics.iter().all(|ic| ic.shape == shape(&vm, a)));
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
