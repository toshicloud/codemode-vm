//! Frozen intrinsic namespaces. No global or prototype table is writable by JS.
use super::*;

pub(super) fn prototype_methods(name: ProtoId) -> &'static [(Atom, Bi)] {
    match name {
        ProtoId::Object => &[
            (Atom::HasOwnProperty, Bi::ObjectHasOwnProperty),
            (Atom::ToString, Bi::ObjectToString),
        ],
        ProtoId::Array => &[(Atom::ToString, Bi::ArrayToString)],
        ProtoId::String => &[
            (Atom::Concat, Bi::StringConcat),
            (Atom::LocaleCompare, Bi::StringLocaleCompare),
            (Atom::IsWellFormed, Bi::StringIsWellFormed),
            (Atom::ToWellFormed, Bi::StringToWellFormed),
        ],
        ProtoId::Number => &[(Atom::ToLocaleString, Bi::NumberToLocaleString)],
        ProtoId::Map => &[
            (Atom::GetOrInsert, Bi::MapGetOrInsert),
            (Atom::GetOrInsertComputed, Bi::MapGetOrInsertComputed),
        ],
        ProtoId::Uint8Array => &[
            (Atom::ToBase64, Bi::Uint8ArrayToBase64),
            (Atom::ToHex, Bi::Uint8ArrayToHex),
        ],
    }
}

/// Fixed calls keep [receiver, callee, ...args] immediately below the locals.
/// Spread calls already own an arena array. Synthetic frames own neither.
#[derive(Debug, Clone, Copy)]
pub(super) enum Args {
    Empty,
    Stack(u32),
    Heap(Id),
}

impl Args {
    pub(super) fn values_at(self, vm: &Vm, end: usize) -> Exec<&[Value]> {
        match self {
            Self::Stack(len) => {
                let start = end.checked_sub(len as usize).ok_or_else(invalid)?;
                vm.stack.get(start..end).ok_or_else(invalid)
            }
            Self::Heap(id) => vm.heap.array(id),
            Self::Empty => Ok(&[]),
        }
    }

    // Synchronous native calls keep their arguments at the stack top.
    pub(super) fn values(self, vm: &Vm) -> Exec<&[Value]> {
        self.values_at(vm, vm.stack.len())
    }

    pub(super) fn first(self, vm: &Vm) -> Exec<Value> {
        Ok(self
            .values(vm)?
            .first()
            .copied()
            .unwrap_or(Value::UNDEFINED))
    }

    // Function.call and Promise.try both consume the first argument and
    // forward the rest. Reuse the call prefix, including for zero arguments.
    pub(super) fn forward(
        self,
        vm: &mut Vm,
        base: usize,
        receiver: Value,
        callee: Value,
    ) -> Exec<u32> {
        let count = self.values(vm)?.len().saturating_sub(1);
        vm.fuel.consume(count as u64)?;
        match self {
            Self::Stack(n) => {
                vm.stack[base] = receiver;
                vm.stack[base + 1] = callee;
                if n != 0 {
                    vm.stack.remove(base + 2);
                }
            }
            Self::Heap(id) => {
                vm.bytes.grow_vec(&mut vm.stack, count + 2)?;
                vm.stack.extend_from_slice(&[receiver, callee]);
                if count != 0 {
                    vm.stack.extend_from_slice(&vm.heap.array(id)?[1..]);
                }
            }
            Self::Empty => return Err(invalid()),
        }
        u32::try_from(count).map_err(|_| invalid())
    }

    pub(super) fn append_to(self, vm: &mut Vm, arr: Value, end: usize, skip: usize) -> Exec {
        if let Self::Heap(id) = self {
            return vm.extend(arr, id, skip);
        }
        let len = self.values_at(vm, end)?.len();
        vm.fuel.consume(len.saturating_sub(skip) as u64)?;
        for i in skip..len {
            let item = vm.stack[end - len + i];
            vm.append(arr, item)?;
        }
        Ok(())
    }

    pub(super) fn materialize(self, vm: &mut Vm, end: usize, skip: usize) -> Exec<Value> {
        let arr = vm.array()?;
        self.append_to(vm, arr, end, skip)?;
        Ok(arr)
    }

    pub(super) fn into_array(self, vm: &mut Vm) -> Exec<Value> {
        match self {
            Self::Heap(id) => Ok(Value::new(Kind::Array(id))),
            _ => self.materialize(vm, vm.stack.len(), 0),
        }
    }
}

impl Vm {
    pub(super) fn builtin_get(&mut self, obj: Value, key: Value) -> Exec<Option<Value>> {
        let name = self.heap.text(key)?;
        // All intrinsic names are short ASCII. Keep the key off the heap while
        // property access can allocate (e.g. RegExp source, flags).
        let mut buf = [0u8; 32];
        let Some(dest) = buf.get_mut(..name.len()) else {
            return Ok(None);
        };
        dest.copy_from_slice(name.as_bytes());
        let key = std::str::from_utf8(dest).map_err(|_| invalid())?;
        self.builtin_named(obj, key)
    }

    pub(super) fn builtin_named(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        if key == "prototype" {
            let name = match obj.kind {
                Kind::Native(Native::Builtin(Bi::Object)) => ProtoId::Object,
                Kind::Native(Native::Array) => ProtoId::Array,
                Kind::Native(Native::String) => ProtoId::String,
                Kind::Native(Native::Number) => ProtoId::Number,
                Kind::Native(Native::Builtin(Bi::Map)) => ProtoId::Map,
                Kind::Native(Native::Builtin(Bi::Uint8Array)) => ProtoId::Uint8Array,
                _ => return Ok(None),
            };
            return Ok(Some(Value::new(Kind::Native(Native::Prototype(name)))));
        }
        match obj.kind {
            Kind::Native(Native::Prototype(name)) => Ok(prototype_methods(name)
                .iter()
                .find(|(property, _)| property.as_str() == key)
                .map(|&(_, method)| Value::new(Kind::Native(Native::Builtin(method))))),
            Kind::Array(id) => {
                if let Cell::Match(m) = self.heap.get(id)? {
                    let (meta1, meta2, groups) = (&m.index, &m.input, &m.groups);
                    if meta2.kind == Kind::Hole {
                        if key == "raw" {
                            return Ok(Some(*meta1));
                        }
                    } else {
                        match key {
                            "index" => return Ok(Some(*meta1)),
                            "input" => return Ok(Some(*meta2)),
                            "groups" => return Ok(Some(*groups)),
                            _ => {}
                        }
                    }
                }
                let method = match key {
                    "push" => return Ok(Some(Value::new(Kind::Native(Native::Push)))),
                    "map" => Bi::ArrayMap,
                    "filter" => Bi::ArrayFilter,
                    "find" => Bi::ArrayFind,
                    "findIndex" => Bi::ArrayFindIndex,
                    "findLast" => Bi::ArrayFindLast,
                    "findLastIndex" => Bi::ArrayFindLastIndex,
                    "reduce" => Bi::ArrayReduce,
                    "reduceRight" => Bi::ArrayReduceRight,
                    "flatMap" => Bi::ArrayFlatMap,
                    "forEach" => Bi::ArrayForEach,
                    "every" => Bi::ArrayEvery,
                    "some" => Bi::ArraySome,
                    _ => return self.arrays_get(obj, key),
                };
                Ok(Some(Value::new(Kind::Native(Native::Builtin(method)))))
            }
            Kind::Native(Native::Array) => self.arrays_get(obj, key),
            Kind::Native(Native::Builtin(Bi::Map)) | Kind::Map(_) | Kind::Set(_) => {
                self.collections_get(obj, key)
            }
            Kind::Native(Native::Builtin(Bi::RegExp)) => self.matching_get(obj, key),
            Kind::Native(Native::Error(_)) => Ok((key == "isError")
                .then(|| Value::new(Kind::Native(Native::Builtin(Bi::ErrorIsError))))),
            Kind::Date(_) | Kind::Native(Native::Builtin(Bi::Date)) => self.date_get(obj, key),
            Kind::Url(_)
            | Kind::UrlSearchParams(_)
            | Kind::Native(Native::Builtin(Bi::Url | Bi::UrlSearchParams)) => {
                self.url_get(obj, key)
            }
            Kind::Native(Native::Builtin(Bi::Uint8Array)) | Kind::Uint8Array(_) => {
                self.typed_array_get(obj, key)
            }
            Kind::RegExp(_) => self.matching_get(obj, key),
            Kind::Native(Native::Builtin(Bi::Iterator)) | Kind::Iterator(_) => {
                self.iterators_get(obj, key)
            }
            Kind::Native(Native::String) => self.strings_get(obj, key),
            Kind::Text(_) | Kind::Static(_) => {
                if let Some(v) = self.strings_get(obj, key)? {
                    Ok(Some(v))
                } else {
                    self.matching_get(obj, key)
                }
            }
            Kind::Bool(_) => {
                let method = match key {
                    "toString" => Bi::BooleanToString,
                    "valueOf" => Bi::BooleanValueOf,
                    _ => return Ok(None),
                };
                Ok(Some(Value::new(Kind::Native(Native::Builtin(method)))))
            }
            Kind::Native(Native::Builtin(Bi::Json)) => self.json_get(obj, key),
            Kind::Number(_)
            | Kind::Native(Native::Number | Native::Builtin(Bi::Math | Bi::Object | Bi::Reflect)) => {
                self.numeric_get(obj, key)
            }
            _ => Ok(None),
        }
    }

    pub(super) fn exception_value(
        &mut self,
        chunk: &Chunk,
        kind: &'static str,
        message: Cow<'static, str>,
        label: Label,
    ) -> Exec<Value> {
        let msg = match message {
            Cow::Borrowed(s) => self.text(s)?.tagged(label),
            Cow::Owned(s) => {
                self.fuel.consume(s.len() as u64)?;
                self.bytes.try_alloc(s.capacity())?;
                Value::new(Kind::Text(self.alloc(Cell::Text(s))?)).tagged(label)
            }
        };
        self.make_error(Some(chunk), kind, msg)
            .map(|v| v.tagged(label))
    }

    pub(super) fn invoke_native(
        &mut self,
        chunk: &Chunk,
        n: Native,
        receiver: Value,
        args: Args,
        construct: bool,
        base: usize,
    ) -> Exec {
        let result = match n {
            Native::Define => self.define(chunk, args)?,
            #[cfg(feature = "indirect-eval")]
            Native::Eval => {
                if !self.config.allow_eval {
                    return Err(exception("ReferenceError", "eval is not defined"));
                }
                let v = args.first(self)?;
                if v.string() {
                    self.stack.truncate(base);
                    self.session.eval = Some(v);
                    return Ok(());
                }
                v
            }
            Native::PromiseMethod(PromiseMethod::Try) => {
                if receiver.kind != Kind::Native(Native::Promise) {
                    return Err(exception(
                        "TypeError",
                        "Promise.try requires Promise constructor receiver",
                    ));
                }
                return self.promise_try(chunk, args, base);
            }
            Native::PromiseMethod(
                method @ (PromiseMethod::All
                | PromiseMethod::AllSettled
                | PromiseMethod::Race
                | PromiseMethod::Any),
            ) if matches!(args.first(self)?.kind, Kind::Iterator(_)) => {
                let iter = args.first(self)?;
                self.stack.truncate(base);
                return self.start_iter_promise_aggregate(method, iter);
            }
            Native::Builtin(Bi::Date) if !construct => self.date_call_as_function()?,
            Native::Builtin(name) => {
                if !construct
                    && matches!(
                        name,
                        Bi::Map
                            | Bi::Set
                            | Bi::Url
                            | Bi::UrlSearchParams
                            | Bi::Uint8Array
                            | Bi::TextEncoder
                            | Bi::TextDecoder
                    )
                {
                    return Err(exception("TypeError", "constructor requires new"));
                }
                if self.start_callback(name, receiver, args)? {
                    // The driver now owns the inputs it needs.
                    self.stack.truncate(base);
                    self.frame.base = base;
                    return Ok(());
                }
                self.builtin_call(name, receiver, args)?
            }
            _ => self.native(chunk, n, receiver, args)?,
        };
        self.stack.truncate(base);
        self.push(result)
    }
    fn builtin_call(&mut self, method: Bi, receiver: Value, args: Args) -> Exec<Value> {
        match method.family() {
            Family::Encoding => self.encoding_call(method, receiver, args),
            Family::Host => self.host_call(method, receiver, args),
            Family::Json => self.json_call(method, receiver, args),
            Family::Math | Family::Number | Family::Object => {
                self.numeric_call(method, receiver, args)
            }
            Family::Boolean => {
                if !matches!(receiver.kind, Kind::Bool(_)) {
                    return Err(exception("TypeError", "expected boolean"));
                }
                match method {
                    Bi::BooleanToString => self.stringify(receiver),
                    Bi::BooleanValueOf => Ok(receiver),
                    _ => Err(invalid()),
                }
            }
            Family::Array => self.arrays_call(method, receiver, args),
            Family::Iterator => self.iterators_call(method, receiver, args),
            Family::Map | Family::Set => self.collections_call(method, receiver, args),
            Family::Date => self.date_call(method, receiver, args),
            Family::Url => self.url_call(method, receiver, args),
            Family::Uint8Array => self.typed_array_call(method, receiver, args),
            Family::Error => match method {
                Bi::ErrorToString => self.error_string(receiver),
                Bi::ErrorIsError => self.error_is_error(args),
                _ => Err(invalid()),
            },
            Family::StructuredClone => self.structured_clone_call(args),
            Family::RegExp => self.matching_call(method, receiver, args),
            Family::String => self.strings_call(method, receiver, args),
            Family::Function => Err(exception("TypeError", "not a function")),
        }
    }
    pub(super) fn match_metadata(
        &mut self,
        array: Value,
        index: Value,
        input: Value,
        groups: Value,
    ) -> Exec {
        let cell = self.heap.get_mut(array.id().ok_or_else(invalid)?)?;
        let Cell::Array(items) = cell else {
            return Err(invalid());
        };
        use crate::arena::MatchData;
        self.bytes.try_alloc(size_of::<MatchData>())?;
        *cell = Cell::Match(Box::new(MatchData {
            items: std::mem::take(items),
            index,
            input,
            groups,
        }));
        Ok(())
    }
    pub(super) fn template_raw(&mut self, array: Value, raw: Value) -> Exec {
        self.match_metadata(array, raw, Value::new(Kind::Hole), Value::UNDEFINED)
    }

    fn structured_clone_call(&mut self, args: Args) -> Exec<Value> {
        let root = args.first(self)?;
        let mut memo = Vec::new();
        let mut work = Vec::new();
        let result = self.clone_graph(root, &mut memo, &mut work);
        self.bytes
            .release(memo.capacity() * size_of::<(Kind, Value)>());
        self.bytes
            .release(work.capacity() * size_of::<CloneFrame>());
        result
    }

    fn clone_graph(
        &mut self,
        root: Value,
        memo: &mut Vec<(Kind, Value)>,
        work: &mut Vec<CloneFrame>,
    ) -> Exec<Value> {
        let result = self.clone_value(root, memo, work)?;
        // Register each empty container before visiting its children so that
        // repeated references and cycles always point to the same copy.
        while let Some(frame) = work.last_mut() {
            self.fuel.consume(1)?;
            let CloneFrame {
                source,
                dest,
                index,
            } = *frame;
            frame.index += 1;
            match self.heap.get(source)? {
                Cell::Array(items) => {
                    let Some(&v) = items.get(index) else {
                        work.pop();
                        continue;
                    };
                    let value = self.clone_value(v, memo, work)?;
                    let Cell::Array(items) = self.heap.get_mut(dest)? else {
                        return Err(invalid());
                    };
                    self.bytes.push(items, value)?;
                }
                Cell::Object(fields, _, _) => {
                    let Some(&(k, v)) = fields.get(index) else {
                        work.pop();
                        continue;
                    };
                    let key = self.clone_text(k)?;
                    let value = self.clone_value(v, memo, work)?;
                    let Cell::Object(fields, _, _) = self.heap.get_mut(dest)? else {
                        return Err(invalid());
                    };
                    self.bytes.push(fields, (key, value))?;
                }
                _ => return Err(invalid()),
            }
        }
        Ok(result)
    }

    fn clone_text(&mut self, v: Value) -> Exec<Value> {
        if matches!(v.kind, Kind::Static(_)) {
            return Ok(v);
        }
        let s = self.heap.text(v)?;
        self.fuel.consume(s.len() as u64)?;
        let copy = self.bytes.copy(s)?;
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(copy))?)).tagged(v.label))
    }

    fn clone_value(
        &mut self,
        v: Value,
        memo: &mut Vec<(Kind, Value)>,
        work: &mut Vec<CloneFrame>,
    ) -> Exec<Value> {
        self.fuel.consume(1)?;
        match v.kind {
            Kind::Undefined
            | Kind::Null
            | Kind::Bool(_)
            | Kind::Number(_)
            | Kind::Static(_)
            | Kind::Hole => return Ok(v),
            Kind::Text(_) => return self.clone_text(v),
            Kind::Function(_) | Kind::Native(_) | Kind::Promise(_) | Kind::Host(_) => {
                return Err(exception("DataCloneError", "value could not be cloned"));
            }
            _ => {}
        }
        let limit = self.config.max_call_depth;
        if work.len() >= limit {
            return Err(VmError::CallDepthExceeded { limit });
        }
        self.fuel.consume(memo.len() as u64)?;
        if let Some((_, existing)) = memo.iter().find(|(k, _)| *k == v.kind) {
            // A view can memoize its backing bytes before the original
            // reference is visited. Preserve the label of this access, too.
            return Ok(existing.tagged(v.label));
        }
        let cloned = match v.kind {
            Kind::Date(_) => {
                let tv = self.date_time(v)?;
                self.make_date(tv, v.label)?
            }
            Kind::Uint8Array(id) => {
                if let Cell::ByteView { root, range } = self.heap.get(id)? {
                    // Views always target a Bytes cell: one bounded call reuses
                    // the clone graph's memo, even if a view precedes its owner.
                    let range = range.clone();
                    let owner = Value::new(Kind::Uint8Array(*root));
                    let copy = self.clone_value(owner, memo, work)?;
                    let root = copy.id().ok_or_else(invalid)?;
                    let view = self.alloc(Cell::ByteView { root, range })?;
                    Value::new(Kind::Uint8Array(view)).tagged(self.heap.label(v)?)
                } else {
                    let len = self.typed_array_bytes(id)?.len();
                    self.fuel.consume_bytes(len)?;
                    let mut data = Vec::new();
                    self.bytes.try_reserve_vec(&mut data, len)?;
                    data.extend_from_slice(self.typed_array_bytes(id)?);
                    self.make_uint8_array(data, self.heap.label(v)?)?
                }
            }
            Kind::RegExp(_) => {
                let (source, flags, _) = matching::fields(&self.heap, v)?;
                let ns = self.clone_text(source)?;
                let nf = self.clone_text(flags)?;
                let arr = self.array()?;
                self.append(arr, ns)?;
                self.append(arr, nf)?;
                self.append(arr, Value::number(0.0))?;
                Value::new(Kind::RegExp(arr.id().ok_or_else(invalid)?)).tagged(v.label)
            }
            Kind::Object(source) | Kind::Array(source) | Kind::Map(source) | Kind::Set(source) => {
                let cell = match self.heap.get(source)? {
                    Cell::Object(_, tag, shape) => {
                        if tag.is_some() {
                            self.bytes.try_alloc(size_of::<crate::arena::ErrorTag>())?;
                        }
                        Cell::Object(Vec::new(), tag.clone(), *shape)
                    }
                    Cell::Array(_) => Cell::Array(Vec::new()),
                    _ => return Err(invalid()),
                };
                let dest = self.alloc(cell)?;
                // Copy structural provenance without tagging unrelated entries.
                self.heap.join_label(dest, self.heap.label(v)?)?;
                self.bytes.push(
                    work,
                    CloneFrame {
                        source,
                        dest,
                        index: 0,
                    },
                )?;
                let kind = match v.kind {
                    Kind::Object(_) => Kind::Object(dest),
                    Kind::Map(_) => Kind::Map(dest),
                    Kind::Set(_) => Kind::Set(dest),
                    _ => Kind::Array(dest),
                };
                Value::new(kind).tagged(v.label)
            }
            _ => return Err(exception("DataCloneError", "value could not be cloned")),
        };
        self.bytes.push(memo, (v.kind, cloned))?;
        Ok(cloned)
    }
}

struct CloneFrame {
    source: Id,
    dest: Id,
    index: usize,
}

#[cfg(test)]
#[test]
fn structured_clone_charges_regexp_text() -> Exec {
    // Construct the backing fields directly to isolate cloning from the
    // regex engine's separate compilation allowance.
    let mut vm = Vm::new(VmConfig::default());
    let fields = vm.array()?;
    let pattern = vm.text(&"x".repeat(4096))?;
    vm.append(fields, pattern)?;
    vm.append(fields, Value::atom(Atom::Gi))?;
    vm.append(fields, Value::number(0.0))?;
    let regexp = Value::new(Kind::RegExp(fields.id().ok_or_else(invalid)?));
    let args = vm.array()?;
    vm.append(args, regexp)?;
    vm.bytes.try_alloc(vm.bytes.remaining() - 2048)?;
    assert!(matches!(
        vm.structured_clone_call(Args::Heap(args.id().ok_or_else(invalid)?)),
        Err(VmError::OutOfMemory {
            requested: 4096,
            ..
        })
    ));
    Ok(())
}
