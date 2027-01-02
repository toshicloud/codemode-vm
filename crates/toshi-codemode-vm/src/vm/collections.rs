//! Ordered Map and Set storage, SameValueZero lookup and eager iteration.
use super::*;
use super::index::Keys;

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

    fn len(self, vm: &Vm) -> Exec<usize> {
        Ok(vm.heap.array(self.id)?.len() / self.width)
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
        let pos = vm.find_key(self.id, Keys::Collection(self.width), self.len(vm)?, key)?;
        Ok(pos.map(|i| i * self.width))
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
        if key.kind == Kind::Number(0.) {
            key.kind = Kind::Number(0.); // Canonicalize -0 without dropping its label.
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
    pub(super) fn collections_get(&self, obj: Value, key: &str) -> Exec<Option<Value>> {
        if obj.kind == Kind::Native(Native::Builtin("Map")) {
            return Ok((key == "groupBy")
                .then(|| Value::new(Kind::Native(Native::Builtin("Map.groupBy")))));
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
                    "Map"
                } else {
                    "Set"
                }
            }
            "has" => {
                if map {
                    "Map.has"
                } else {
                    "Set.has"
                }
            }
            "delete" => {
                if map {
                    "Map.delete"
                } else {
                    "Set.delete"
                }
            }
            "clear" => {
                if map {
                    "Map.clear"
                } else {
                    "Set.clear"
                }
            }
            "entries" => {
                if map {
                    "Map.entries"
                } else {
                    "Set.entries"
                }
            }
            "forEach" => {
                if map {
                    "Map.forEach"
                } else {
                    "Set.forEach"
                }
            }
            "keys" if map => "Map.keys",
            "keys" | "values" => {
                if map {
                    "Map.values"
                } else {
                    "Set.values"
                }
            }
            "get" if map => "Map.get",
            "set" if map => "Map.set",
            "getOrInsert" if map => "Map.getOrInsert",
            "getOrInsertComputed" if map => "Map.getOrInsertComputed",
            "add" if !map => "Set.add",
            "union" if !map => "Set.union",
            "intersection" if !map => "Set.intersection",
            "difference" if !map => "Set.difference",
            "symmetricDifference" if !map => "Set.symmetricDifference",
            "isSubsetOf" if !map => "Set.isSubsetOf",
            "isSupersetOf" if !map => "Set.isSupersetOf",
            "isDisjointFrom" if !map => "Set.isDisjointFrom",
            _ => return Ok(None),
        };
        Ok(Some(Value::new(Kind::Native(Native::Builtin(name)))))
    }

    pub(super) fn collections_call(
        &mut self,
        method: &'static str,
        receiver: Value,
        args: Id,
    ) -> Exec<Value> {
        let args = self.heap.array(args)?;
        let key = args.first().copied().unwrap_or(Value::UNDEFINED);
        let value = args.get(1).copied().unwrap_or(Value::UNDEFINED);
        if matches!(method, "Map" | "Set") {
            return self.new_collection(method == "Map", key);
        }
        let data = Storage::of(receiver)?;
        if method.starts_with("Map.") != matches!(receiver.kind, Kind::Map(_)) {
            return Err(exception("TypeError", "incompatible collection receiver"));
        }
        match method {
            "Map.set" | "Set.add" => {
                data.insert(self, key, value)?;
                Ok(receiver)
            }
            "Map.getOrInsert" => {
                let label = receiver.label.join(self.heap.label(key)?);
                if let Some(existing) = self.map_entry(receiver, key)? {
                    return Ok(existing.tagged(label));
                }
                self.map_insert(receiver, key, value)?;
                Ok(value.tagged(label).tagged(self.heap.label(value)?))
            }
            "Map.getOrInsertComputed" => Err(invalid()),
            "Map.get" | "Map.has" | "Set.has" | "Map.delete" | "Set.delete" => {
                let found = data.find(self, key)?;
                let mut label = receiver.label.join(self.heap.label(key)?);
                if let Some(i) = found {
                    label = label.join(data.entry_label(self, i)?);
                    if method == "Map.get" {
                        return Ok(data.slot(self, i + 1)?.tagged(label));
                    }
                    if matches!(method, "Map.delete" | "Set.delete") {
                        self.fuel
                            .consume((self.heap.array(data.id)?.len() - i) as u64)?;
                        self.invalidate_keys(data.id)?;
                        data.items_mut(self)?.drain(i..i + data.width);
                        self.heap.join_label(data.id, label)?;
                        self.collection_mutated(data.id, Some(i / data.width));
                    }
                } else {
                    label = label.join(self.heap.label(receiver)?);
                    if method == "Map.get" {
                        return Ok(Value::UNDEFINED.tagged(label));
                    }
                }
                Ok(Value::new(Kind::Bool(found.is_some())).tagged(label))
            }
            "Map.clear" | "Set.clear" => {
                self.fuel.consume(self.heap.array(data.id)?.len() as u64)?;
                self.invalidate_keys(data.id)?;
                data.items_mut(self)?.clear();
                self.collection_mutated(data.id, None);
                Ok(Value::UNDEFINED)
            }
            "Map.keys" => self.collection_view(receiver, View::Keys),
            "Set.values" | "Map.values" => self.collection_view(receiver, View::Values),
            "Set.entries" | "Map.entries" => self.collection_view(receiver, View::Entries),
            "Set.union"
            | "Set.intersection"
            | "Set.difference"
            | "Set.symmetricDifference"
            | "Set.isSubsetOf"
            | "Set.isSupersetOf"
            | "Set.isDisjointFrom" => self.set_operation(method, receiver, key),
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
                    let key = self.get(item, Value::new(Kind::Static("0")))?;
                    let value = self.get(item, Value::new(Kind::Static("1")))?;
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
    ) -> Exec<Option<Value>> {
        let data = Storage::of(obj)?;
        if index >= data.len(self)? {
            return Ok(None);
        }
        self.fuel.consume(1)?;
        let slot = index * data.width;
        let label = obj.label.join(data.entry_label(self, slot)?);
        let key = data.slot(self, slot)?.tagged(label);
        let value = data.slot(self, slot + data.width - 1)?.tagged(label);
        let args = self.array()?;
        self.append(args, value)?;
        self.append(args, key)?;
        self.append(args, obj)?;
        Ok(Some(args))
    }

    fn collection_view(&mut self, obj: Value, view: View) -> Exec<Value> {
        let data = Storage::of(obj)?;
        let out = self.array()?.tagged(obj.label);
        for i in (0..self.heap.array(data.id)?.len()).step_by(data.width) {
            self.fuel.consume(1)?;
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

    fn set_operation(&mut self, method: &str, receiver: Value, other: Value) -> Exec<Value> {
        let mut a = Storage::of(receiver)?;
        let mut b = Storage::of(other)?;
        let label = self.heap.label(receiver)?.join(self.heap.label(other)?);
        // Intersection visits the smaller set in its own insertion order.
        if method == "Set.isSupersetOf"
            || (matches!(method, "Set.intersection" | "Set.isDisjointFrom")
                && a.len(self)? > b.len(self)?)
        {
            std::mem::swap(&mut a, &mut b);
        }
        if matches!(
            method,
            "Set.isSubsetOf" | "Set.isSupersetOf" | "Set.isDisjointFrom"
        ) {
            let disjoint = method == "Set.isDisjointFrom";
            for i in (0..self.heap.array(a.id)?.len()).step_by(a.width) {
                self.fuel.consume(1)?;
                if b.find(self, a.slot(self, i)?)?.is_some() == disjoint {
                    return Ok(Value::new(Kind::Bool(false)).tagged(label));
                }
            }
            return Ok(Value::new(Kind::Bool(true)).tagged(label));
        }
        let out = self.array()?;
        for i in (0..self.heap.array(a.id)?.len()).step_by(a.width) {
            self.fuel.consume(1)?;
            let key = a.slot(self, i)?;
            if method == "Set.union"
                || b.find(self, key)?.is_some() == (method == "Set.intersection")
            {
                self.append(out, key)?;
            }
        }
        if matches!(method, "Set.union" | "Set.symmetricDifference") {
            for i in (0..self.heap.array(b.id)?.len()).step_by(b.width) {
                self.fuel.consume(1)?;
                let key = b.slot(self, i)?;
                if a.find(self, key)?.is_none() {
                    self.append(out, key)?;
                }
            }
        }
        Ok(Value::new(Kind::Set(out.id().ok_or_else(invalid)?)).tagged(label))
    }
}
