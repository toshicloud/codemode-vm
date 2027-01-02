//! Ordered Map and Set storage, SameValueZero lookup and eager iteration.
use super::*;
use super::index::{Keys, THRESHOLD};

// Backing arrays are private: snapshots never expose mutable slots to JS.
#[derive(Clone, Copy)]
struct Storage {
    id: Id,
    width: usize,
}

impl Storage {
    fn of(obj: Value) -> Exec<Self> {
        match obj.kind {
            Kind::Map(id) => Ok(Self { id, width: 2 }),
            Kind::Set(id) => Ok(Self { id, width: 1 }),
            _ => Err(exception("TypeError", "expected Map or Set")),
        }
    }

    fn slots(self, vm: &Vm) -> Exec<usize> {
        Ok(vm.heap.array(self.id)?.len() / self.width)
    }

    // Exact live entry count, excluding tombstoned slots.
    fn len(self, vm: &mut Vm) -> Exec<usize> {
        let slots = self.slots(vm)?;
        if slots == 0 {
            return Ok(0);
        }
        let index = vm.heap.take_index(self.id)?;
        let live = if let Some(index) = &index {
            index.live_total(slots).ok_or_else(invalid)?
        } else {
            let mut live = 0;
            for pos in 0..slots {
                let key = *vm
                    .heap
                    .array(self.id)?
                    .get(pos * self.width)
                    .ok_or_else(invalid)?;
                if key.kind != Kind::Hole {
                    live += 1;
                }
            }
            live
        };
        if let Some(index) = index {
            vm.heap.put_index(&mut vm.bytes, self.id, index)?;
        }
        Ok(live)
    }

    fn slot(self, vm: &Vm, index: usize) -> Exec<Value> {
        vm.heap
            .array(self.id)?
            .get(index)
            .copied()
            .ok_or_else(invalid)
    }

    fn items_mut(self, vm: &mut Vm) -> Exec<&mut Vec<Value>> {
        let Cell::Array(items) = vm.heap.get_mut(self.id)? else {
            return Err(invalid());
        };
        Ok(items)
    }

    fn find(self, vm: &mut Vm, key: Value) -> Exec<Option<usize>> {
        let slots = self.slots(vm)?;
        let pos = vm.find_key(self.id, Keys::Collection(self.width), slots, key)?;
        Ok(pos.map(|i| i * self.width))
    }

    fn has_holes(self, vm: &mut Vm) -> Exec<bool> {
        let slots = self.slots(vm)?;
        if slots == 0 {
            return Ok(false);
        }
        let index = vm.heap.take_index(self.id)?;
        let holes = if let Some(index) = &index {
            index.has_holes()
        } else {
            let mut found = false;
            for pos in 0..slots {
                let key = *vm
                    .heap
                    .array(self.id)?
                    .get(pos * self.width)
                    .ok_or_else(invalid)?;
                if key.kind == Kind::Hole {
                    found = true;
                    break;
                }
            }
            found
        };
        if let Some(index) = index {
            vm.heap.put_index(&mut vm.bytes, self.id, index)?;
        }
        Ok(holes)
    }

    // Pack live entries to the front in insertion order and drop the deleted
    // tail slots. Only the backing capacity stays charged, and its offsets are
    // rebuilt lazily after the index is invalidated.
    fn compact(self, vm: &mut Vm) -> Exec {
        let width = self.width;
        let len = vm.heap.array(self.id)?.len();
        if len == 0 {
            return Ok(());
        }
        let slots = len / width;
        vm.fuel.consume(slots as u64)?;
        {
            let Cell::Array(items) = vm.heap.get_mut(self.id)? else {
                return Err(invalid());
            };
            let mut write = 0;
            for read in (0..len).step_by(width) {
                let key = *items.get(read).ok_or_else(invalid)?;
                if key.kind == Kind::Hole {
                    continue;
                }
                if write != read {
                    for offset in 0..width {
                        let value = *items.get(read + offset).ok_or_else(invalid)?;
                        *items.get_mut(write + offset).ok_or_else(invalid)? = value;
                    }
                }
                write += width;
            }
            items.truncate(write);
        }
        vm.invalidate_keys(self.id)?;
        Ok(())
    }

    fn entry_label(self, vm: &Vm, index: usize) -> Exec<Label> {
        let key = self.slot(vm, index)?;
        let value = self.slot(vm, index + self.width - 1)?;
        Ok(vm.heap.label(key)?.join(vm.heap.label(value)?))
    }

    fn insert(self, vm: &mut Vm, mut key: Value, value: Value) -> Exec {
        let label = vm.heap.label(key)?.join(vm.heap.label(value)?);
        vm.heap.join_label(self.id, label)?;
        if let Some(i) = self.find(vm, key)? {
            let existing = self.items_mut(vm)?.get_mut(i).ok_or_else(invalid)?;
            *existing = existing.tagged(key.label);
            if self.width == 2 {
                *self.items_mut(vm)?.get_mut(i + 1).ok_or_else(invalid)? = value;
            }
            return Ok(());
        }
        if key.kind == Kind::Number(Num(0.)) {
            key.kind = Kind::Number(Num(0.)); // Canonicalize -0 without dropping its label.
        }
        let Cell::Array(items) = vm.heap.get_mut(self.id)? else {
            return Err(invalid());
        };
        vm.bytes.grow_vec(items, self.width)?;
        items.push(key);
        if self.width == 2 {
            items.push(value);
        }
        Ok(())
    }
}

enum View {
    Keys,
    Values,
    Entries,
}

impl Vm {
    pub(super) fn collections_get(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        if obj.kind == Kind::Native(Native::Builtin(Bi::Map)) {
            return Ok((key == "groupBy")
                .then(|| Value::new(Kind::Native(Native::Builtin(Bi::MapGroupBy)))));
        }
        let map = match obj.kind {
            Kind::Map(_) => true,
            Kind::Set(_) => false,
            _ => return Ok(None),
        };
        let name = match key {
            "size" => {
                let size = Storage::of(obj)?.len(self)?;
                return Ok(Some(
                    Value::number(size as f64).tagged(self.heap.label(obj)?),
                ));
            }
            "constructor" => {
                if map {
                    Bi::Map
                } else {
                    Bi::Set
                }
            }
            "has" => {
                if map {
                    Bi::MapHas
                } else {
                    Bi::SetHas
                }
            }
            "delete" => {
                if map {
                    Bi::MapDelete
                } else {
                    Bi::SetDelete
                }
            }
            "clear" => {
                if map {
                    Bi::MapClear
                } else {
                    Bi::SetClear
                }
            }
            "entries" => {
                if map {
                    Bi::MapEntries
                } else {
                    Bi::SetEntries
                }
            }
            "forEach" => {
                if map {
                    Bi::MapForEach
                } else {
                    Bi::SetForEach
                }
            }
            "keys" if map => Bi::MapKeys,
            "keys" | "values" => {
                if map {
                    Bi::MapValues
                } else {
                    Bi::SetValues
                }
            }
            "get" if map => Bi::MapGet,
            "set" if map => Bi::MapSet,
            "getOrInsert" if map => Bi::MapGetOrInsert,
            "getOrInsertComputed" if map => Bi::MapGetOrInsertComputed,
            "add" if !map => Bi::SetAdd,
            "union" if !map => Bi::SetUnion,
            "intersection" if !map => Bi::SetIntersection,
            "difference" if !map => Bi::SetDifference,
            "symmetricDifference" if !map => Bi::SetSymmetricDifference,
            "isSubsetOf" if !map => Bi::SetIsSubsetOf,
            "isSupersetOf" if !map => Bi::SetIsSupersetOf,
            "isDisjointFrom" if !map => Bi::SetIsDisjointFrom,
            _ => return Ok(None),
        };
        Ok(Some(Value::new(Kind::Native(Native::Builtin(name)))))
    }

    pub(super) fn collections_call(
        &mut self,
        method: Bi,
        receiver: Value,
        args: Args,
    ) -> Exec<Value> {
        let args = args.values(self)?;
        let key = args.first().copied().unwrap_or(Value::UNDEFINED);
        let value = args.get(1).copied().unwrap_or(Value::UNDEFINED);
        if matches!(method, Bi::Map | Bi::Set) {
            return self.new_collection(method == Bi::Map, key);
        }
        let data = Storage::of(receiver)?;
        if (method.family() == Family::Map) != matches!(receiver.kind, Kind::Map(_)) {
            return Err(exception("TypeError", "incompatible collection receiver"));
        }
        match method {
            Bi::MapSet | Bi::SetAdd => {
                data.insert(self, key, value)?;
                Ok(receiver)
            }
            Bi::MapGetOrInsert => {
                let label = receiver.label.join(self.heap.label(key)?);
                if let Some(existing) = self.map_entry(receiver, key)? {
                    return Ok(existing.tagged(label));
                }
                self.map_insert(receiver, key, value)?;
                Ok(value.tagged(label).tagged(self.heap.label(value)?))
            }
            Bi::MapGetOrInsertComputed => Err(invalid()),
            Bi::MapGet | Bi::MapHas | Bi::SetHas | Bi::MapDelete | Bi::SetDelete => {
                let found = data.find(self, key)?;
                let mut label = receiver.label.join(self.heap.label(key)?);
                if let Some(i) = found {
                    label = label.join(data.entry_label(self, i)?);
                    if method == Bi::MapGet {
                        return Ok(data.slot(self, i + 1)?.tagged(label));
                    }
                    if matches!(method, Bi::MapDelete | Bi::SetDelete) {
                        let slots = data.slots(self)?;
                        let pos = i / data.width;
                        if slots <= THRESHOLD || self.collection_has_for_each(data.id) {
                            // Small collections keep the dense layout, and an
                            // active forEach driver relies on shifting indices.
                            self.fuel
                                .consume((self.heap.array(data.id)?.len() - i) as u64)?;
                            self.invalidate_keys(data.id)?;
                            data.items_mut(self)?.drain(i..i + data.width);
                            self.heap.join_label(data.id, label)?;
                            self.collection_mutated(data.id, Some(pos));
                        } else {
                            // Tombstone the entry in place and update the hash
                            // index instead of discarding it and shifting the
                            // backing vector tail.
                            self.fuel.consume(1)?;
                            let live = self.remove_index_entry(
                                data.id,
                                Keys::Collection(data.width),
                                slots,
                                pos,
                            )?;
                            {
                                let items = data.items_mut(self)?;
                                let hole = Value::new(Kind::Hole);
                                for offset in 0..data.width {
                                    *items.get_mut(i + offset).ok_or_else(invalid)? = hole;
                                }
                            }
                            self.heap.join_label(data.id, label)?;
                            self.collection_mutated(data.id, Some(usize::MAX));
                            let holes = slots.saturating_sub(live);
                            if holes.saturating_mul(2) >= slots && slots > 64 {
                                data.compact(self)?;
                            }
                        }
                    }
                } else {
                    label = label.join(self.heap.label(receiver)?);
                    if method == Bi::MapGet {
                        return Ok(Value::UNDEFINED.tagged(label));
                    }
                }
                Ok(Value::new(Kind::Bool(found.is_some())).tagged(label))
            }
            Bi::MapClear | Bi::SetClear => {
                self.fuel.consume(self.heap.array(data.id)?.len() as u64)?;
                self.invalidate_keys(data.id)?;
                data.items_mut(self)?.clear();
                self.collection_mutated(data.id, None);
                Ok(Value::UNDEFINED)
            }
            Bi::MapKeys => self.collection_view(receiver, View::Keys),
            Bi::SetValues | Bi::MapValues => self.collection_view(receiver, View::Values),
            Bi::SetEntries | Bi::MapEntries => self.collection_view(receiver, View::Entries),
            Bi::SetUnion
            | Bi::SetIntersection
            | Bi::SetDifference
            | Bi::SetSymmetricDifference
            | Bi::SetIsSubsetOf
            | Bi::SetIsSupersetOf
            | Bi::SetIsDisjointFrom => self.set_operation(method, receiver, key),
            _ => Err(exception("TypeError", "invalid collection method")),
        }
    }

    /// Map lookup preserving map, key and stored entry provenance.
    pub(super) fn map_entry(&mut self, obj: Value, key: Value) -> Exec<Option<Value>> {
        if !matches!(obj.kind, Kind::Map(_)) {
            return Err(exception("TypeError", "incompatible collection receiver"));
        }
        let data = Storage::of(obj)?;
        let Some(i) = data.find(self, key)? else {
            return Ok(None);
        };
        let label = self
            .heap
            .label(obj)?
            .join(self.heap.label(key)?)
            .join(data.entry_label(self, i)?);
        Ok(Some(data.slot(self, i + 1)?.tagged(label)))
    }

    /// Insert into a Map with SameValueZero key equality and provenance joining.
    pub(super) fn map_insert(&mut self, obj: Value, key: Value, value: Value) -> Exec {
        if !matches!(obj.kind, Kind::Map(_)) {
            return Err(exception("TypeError", "incompatible collection receiver"));
        }
        Storage::of(obj)?.insert(self, key, value)
    }

    fn new_collection(&mut self, map: bool, source: Value) -> Exec<Value> {
        let id = self.alloc(Cell::Array(Vec::new()))?;
        let obj = Value::new(if map { Kind::Map(id) } else { Kind::Set(id) }).tagged(source.label);
        if !source.nullish() {
            let data = Storage::of(obj)?;
            let input = self.iterable(source)?;
            for i in 0..self.heap.array(input)?.len() {
                self.fuel.consume(1)?;
                let item = self
                    .heap
                    .array(input)?
                    .get(i)
                    .copied()
                    .ok_or_else(invalid)?;
                if map {
                    if item.nullish()
                        || item.string()
                        || matches!(item.kind, Kind::Bool(_) | Kind::Number(_) | Kind::Hole)
                    {
                        return Err(exception("TypeError", "Map entry must be an object"));
                    }
                    let key = self.get(item, Value::atom(Atom::Zero))?;
                    let value = self.get(item, Value::atom(Atom::One))?;
                    data.insert(self, key.tagged(item.label), value.tagged(item.label))?;
                } else {
                    let key = if item.kind == Kind::Hole {
                        Value::UNDEFINED
                    } else {
                        item
                    };
                    data.insert(self, key, Value::UNDEFINED)?;
                }
            }
        }
        Ok(obj)
    }

    pub(super) fn collection_items(&mut self, obj: Value) -> Exec<Id> {
        let view = if matches!(obj.kind, Kind::Map(_)) {
            View::Entries
        } else {
            View::Values
        };
        self.collection_view(obj, view)?.id().ok_or_else(invalid)
    }

    pub(super) fn collection_callback_args(
        &mut self,
        obj: Value,
        index: usize,
    ) -> Exec<Option<[Value; 3]>> {
        let data = Storage::of(obj)?;
        if index == 0 && !self.collection_has_for_each(data.id) && data.has_holes(self)? {
            data.compact(self)?;
        }
        if index >= data.slots(self)? {
            return Ok(None);
        }
        self.fuel.consume(1)?;
        let slot = index * data.width;
        let label = obj.label.join(data.entry_label(self, slot)?);
        let key = data.slot(self, slot)?.tagged(label);
        let value = data.slot(self, slot + data.width - 1)?.tagged(label);
        Ok(Some([value, key, obj]))
    }

    fn collection_view(&mut self, obj: Value, view: View) -> Exec<Value> {
        let data = Storage::of(obj)?;
        let out = self.array()?.tagged(obj.label);
        for i in (0..self.heap.array(data.id)?.len()).step_by(data.width) {
            self.fuel.consume(1)?;
            if data.slot(self, i)?.kind == Kind::Hole {
                continue;
            }
            let label = obj.label.join(data.entry_label(self, i)?);
            let key = data.slot(self, i)?.tagged(label);
            let value = data.slot(self, i + data.width - 1)?.tagged(label);
            let item = match view {
                View::Keys => key,
                View::Values => value,
                View::Entries => {
                    let pair = self.array()?;
                    self.append(pair, key)?;
                    self.append(pair, value)?;
                    pair.tagged(label)
                }
            };
            self.append(out, item)?;
        }
        Ok(out)
    }

    fn collection_has_for_each(&self, id: Id) -> bool {
        let matches = |d: &super::callbacks::Driver| {
            matches!(d.name, Bi::MapForEach | Bi::SetForEach) && d.source.id() == Some(id)
        };
        self.frames
            .iter()
            .any(|frame| frame.driver.as_deref().is_some_and(matches))
            || self.frame.driver.as_deref().is_some_and(matches)
    }

    fn set_operation(&mut self, method: Bi, receiver: Value, other: Value) -> Exec<Value> {
        let mut a = Storage::of(receiver)?;
        let mut b = Storage::of(other)?;
        let label = self.heap.label(receiver)?.join(self.heap.label(other)?);
        // Intersection visits the smaller set in its own insertion order.
        if method == Bi::SetIsSupersetOf
            || (matches!(method, Bi::SetIntersection | Bi::SetIsDisjointFrom)
                && a.len(self)? > b.len(self)?)
        {
            std::mem::swap(&mut a, &mut b);
        }
        if matches!(
            method,
            Bi::SetIsSubsetOf | Bi::SetIsSupersetOf | Bi::SetIsDisjointFrom
        ) {
            let disjoint = method == Bi::SetIsDisjointFrom;
            for i in (0..self.heap.array(a.id)?.len()).step_by(a.width) {
                self.fuel.consume(1)?;
                let key = a.slot(self, i)?;
                if key.kind == Kind::Hole {
                    continue;
                }
                if b.find(self, key)?.is_some() == disjoint {
                    return Ok(Value::new(Kind::Bool(false)).tagged(label));
                }
            }
            return Ok(Value::new(Kind::Bool(true)).tagged(label));
        }
        let out = self.array()?;
        for i in (0..self.heap.array(a.id)?.len()).step_by(a.width) {
            self.fuel.consume(1)?;
            let key = a.slot(self, i)?;
            if key.kind == Kind::Hole {
                continue;
            }
            if method == Bi::SetUnion
                || b.find(self, key)?.is_some() == (method == Bi::SetIntersection)
            {
                self.append(out, key)?;
            }
        }
        if matches!(method, Bi::SetUnion | Bi::SetSymmetricDifference) {
            for i in (0..self.heap.array(b.id)?.len()).step_by(b.width) {
                self.fuel.consume(1)?;
                let key = b.slot(self, i)?;
                if key.kind == Kind::Hole {
                    continue;
                }
                if a.find(self, key)?.is_none() {
                    self.append(out, key)?;
                }
            }
        }
        Ok(Value::new(Kind::Set(out.id().ok_or_else(invalid)?)).tagged(label))
    }
}
