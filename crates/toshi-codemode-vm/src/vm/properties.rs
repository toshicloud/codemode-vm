//! Own properties, array iteration and synchronous native calls.
use super::*;

pub(super) fn index(key: &str) -> Option<usize> {
    if key.is_empty() || key.starts_with('+') || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    key.parse::<u32>()
        .ok()
        .filter(|n| *n != u32::MAX)
        .map(|n| n as usize)
}

pub(super) const GLOBAL_NAMES: &[Atom] = &[
    Atom::Undefined,
    Atom::Nan,
    Atom::Infinity,
    Atom::GlobalThis,
    Atom::Console,
    Atom::Codemode,
    #[cfg(feature = "indirect-eval")]
    Atom::Eval,
    Atom::Json,
    Atom::Object,
    Atom::Math,
    Atom::Reflect,
    Atom::RegExp,
    Atom::Map,
    Atom::Set,
    Atom::Iterator,
    Atom::Date,
    Atom::Url,
    Atom::UrlSearchParams,
    Atom::Uint8Array,
    Atom::TextEncoder,
    Atom::TextDecoder,
    Atom::EncodeUri,
    Atom::DecodeUri,
    Atom::EncodeUriComponent,
    Atom::DecodeUriComponent,
    Atom::Atob,
    Atom::Btoa,
    Atom::StructuredClone,
    Atom::ParseInt,
    Atom::ParseFloat,
    Atom::Promise,
    Atom::Tools,
    Atom::ToolError,
    Atom::State,
    Atom::Number,
    Atom::String,
    Atom::Boolean,
    Atom::Array,
    Atom::Error,
    Atom::TypeError,
    Atom::RangeError,
    Atom::ReferenceError,
    Atom::SyntaxError,
    Atom::UriError,
    Atom::AggregateError,
    Atom::IsNan,
    Atom::IsFinite,
];

impl Vm {
    pub(super) fn global(&self, name: &str) -> Option<Value> {
        use Native::*;
        let native = match name {
            "undefined" => return Some(Value::UNDEFINED),
            "NaN" => return Some(Value::number(f64::NAN)),
            "Infinity" => return Some(Value::number(f64::INFINITY)),
            "console" => Console,
            "codemode" => CodeMode,
            #[cfg(feature = "indirect-eval")]
            "eval" if self.config.allow_eval => Eval,
            "JSON" => Builtin(Bi::Json),
            "Object" => Builtin(Bi::Object),
            "Math" => Builtin(Bi::Math),
            "Reflect" => Builtin(Bi::Reflect),
            "RegExp" => Builtin(Bi::RegExp),
            "Map" => Builtin(Bi::Map),
            "Set" => Builtin(Bi::Set),
            "Iterator" => Builtin(Bi::Iterator),
            "Date" => Builtin(Bi::Date),
            "URL" => Builtin(Bi::Url),
            "URLSearchParams" => Builtin(Bi::UrlSearchParams),
            "Uint8Array" => Builtin(Bi::Uint8Array),
            "TextEncoder" => Builtin(Bi::TextEncoder),
            "TextDecoder" => Builtin(Bi::TextDecoder),
            "encodeURI" => Builtin(Bi::EncodeUri),
            "decodeURI" => Builtin(Bi::DecodeUri),
            "encodeURIComponent" => Builtin(Bi::EncodeUriComponent),
            "decodeURIComponent" => Builtin(Bi::DecodeUriComponent),
            "atob" => Builtin(Bi::Atob),
            "btoa" => Builtin(Bi::Btoa),
            "structuredClone" => Builtin(Bi::StructuredClone),
            "parseInt" => Builtin(Bi::NumberParseInt),
            "parseFloat" => Builtin(Bi::NumberParseFloat),
            "Promise" => Promise,
            "tools" => Tools,
            "ToolError" => Error(ErrorKind::Tool),
            "Number" => Number,
            "String" => String,
            "Boolean" => Boolean,
            "Array" => Array,
            "Error" => Error(ErrorKind::Base),
            "TypeError" => Error(ErrorKind::Type),
            "RangeError" => Error(ErrorKind::Range),
            "ReferenceError" => Error(ErrorKind::Reference),
            "SyntaxError" => Error(ErrorKind::Syntax),
            "URIError" => Error(ErrorKind::Uri),
            "AggregateError" => Error(ErrorKind::Aggregate),
            "isNaN" => Builtin(Bi::NumberCoerceNan),
            "isFinite" => Builtin(Bi::NumberCoerceFinite),
            _ => return None,
        };
        Some(Value::new(Kind::Native(native)))
    }

    pub(super) fn missing_identifier(&mut self, name: &str) -> Exec<Value> {
        const SUFFIX: &str = " is not defined";
        let mut message = String::new();
        // The exception owns this temporary until exception_value moves it into the arena.
        ByteBudget::new(self.bytes.remaining())
            .grow_string(&mut message, name.len().min(64 * 4) + SUFFIX.len())?;
        for c in name.chars().take(64) {
            self.fuel.consume(1)?;
            message.push(if c.is_control() || c.is_whitespace() {
                '?'
            } else {
                c
            });
        }
        message.push_str(SUFFIX);
        Err(exception_owned(
            "ReferenceError",
            message,
            Label::TRUSTED_LOCAL,
        ))
    }
    pub(super) fn append(&mut self, arr: Value, v: Value) -> Exec {
        let Kind::Array(id) = arr.kind else {
            return Err(exception("TypeError", "expected array"));
        };
        let label = self.heap.label(v)?;
        let items = self.heap.array_mut(id)?;
        items.push(&mut self.bytes, v)?;
        self.heap.join_label(id, label)
    }
    pub(super) fn extend(&mut self, arr: Value, src: Id, start: usize) -> Exec {
        let end = self.heap.array(src)?.len();
        self.fuel.consume(end.saturating_sub(start) as u64)?;
        for i in start..end {
            let v = self.heap.array(src)?.get(i).ok_or_else(invalid)?;
            self.append(
                arr,
                if v.kind == Kind::Hole {
                    Value::UNDEFINED
                } else {
                    v
                },
            )?;
        }
        Ok(())
    }
    pub(super) fn iterable(&mut self, v: Value) -> Exec<Id> {
        if matches!(v.kind, Kind::Iterator(_)) {
            let Some(arr) = self.drain_iterator_sync(v)? else {
                return Err(exception(
                    "TypeError",
                    "iterator requires callback support here",
                ));
            };
            return arr.id().ok_or_else(invalid);
        }
        if matches!(v.kind, Kind::Host(_)) {
            return self.host_iterable(v);
        }
        if matches!(v.kind, Kind::Map(_) | Kind::Set(_)) {
            return self.collection_items(v);
        }
        if matches!(v.kind, Kind::UrlSearchParams(_)) {
            return self.url_search_params_entries(v);
        }
        if matches!(v.kind, Kind::Uint8Array(_)) {
            return self.typed_array_items(v);
        }
        if let Kind::Array(id) = v.kind {
            return Ok(id);
        }
        if !v.string() {
            return Err(exception("TypeError", "value is not iterable"));
        }
        let out = self.array()?;
        let mut offset = 0;
        while let Some(c) = self
            .heap
            .text(v)?
            .get(offset..)
            .and_then(|s| s.chars().next())
        {
            let item = self.text(c.encode_utf8(&mut [0; 4]))?.tagged(v.label);
            self.append(out, item)?;
            offset += c.len_utf8();
        }
        out.id().ok_or_else(invalid)
    }
    pub(super) fn property(&mut self, id: Id, key: Value) -> Exec<Option<(usize, Value)>> {
        let Cell::Object(fields, _) = self.heap.get(id)? else {
            return Err(invalid());
        };
        let Some(i) = self.find_key(id, super::index::Keys::Fields, fields.len(), key)? else {
            return Ok(None);
        };
        let Cell::Object(fields, _) = self.heap.get(id)? else {
            return Err(invalid());
        };
        let (raw, label) = fields.read(i).ok_or_else(invalid)?;
        Ok(Some((
            i,
            Value {
                kind: raw.kind(),
                label: label.join(key.label),
            },
        )))
    }
    /// Own value and enumerability. Keep indexed storage limited to ordinary
    /// fields: callers that mutate fields need a real position in that vector.
    pub(super) fn own_property(&mut self, id: Id, key: Value) -> Exec<Option<(Value, bool)>> {
        self.own_property_at(id, key, None)
    }
    fn own_property_at(
        &mut self,
        id: Id,
        key: Value,
        site: Option<u32>,
    ) -> Exec<Option<(Value, bool)>> {
        if let Some((slot, value)) = self.property(id, key)? {
            if let Some(site) = site
                && let Cell::Object(fields, shape) = self.heap.get(id)?
                && fields.tag().is_none()
            {
                self.prop_ics[site as usize].record(*shape, slot, None);
            }
            return Ok(Some((value, true)));
        }
        if self.heap.text(key)? == "stack"
            && let Cell::Object(fields, _) = self.heap.get(id)?
            && let Some(tag) = fields.tag()
        {
            return Ok(tag.stack.map(|value| (value.tagged(key.label), false)));
        }
        Ok(None)
    }
    pub(super) fn has(&mut self, obj: Value, key: Value) -> Exec<Value> {
        let key = self.stringify(key)?;
        let mut label = self.heap.label(obj)?.join(key.label);
        let exists = match obj.kind {
            Kind::Object(id) => {
                let found = self.own_property(id, key)?;
                if let Some((value, _)) = found {
                    label = label.join(self.heap.label(value)?);
                }
                found.is_some()
            }
            Kind::Array(id) => {
                let name = self.heap.text(key)?;
                self.fuel.consume(name.len() as u64)?;
                let exists = index(name)
                    .and_then(|i| self.heap.array(id).ok()?.get(i))
                    .is_some_and(|v| v.kind != Kind::Hole);
                exists || self.get(obj, key)?.kind != Kind::Undefined
            }
            Kind::Host(_)
            | Kind::RegExp(_)
            | Kind::Promise(_)
            | Kind::Iterator(_)
            | Kind::Set(_)
            | Kind::Map(_)
            | Kind::Date(_)
            | Kind::Url(_)
            | Kind::UrlSearchParams(_)
            | Kind::Uint8Array(_)
            | Kind::Function(_)
            | Kind::Native(_) => self.get(obj, key)?.kind != Kind::Undefined,
            _ => {
                return Err(exception(
                    "TypeError",
                    "right operand of in must be an object",
                ));
            }
        };
        Ok(Value::new(Kind::Bool(exists)).tagged(label))
    }
    pub(super) fn exclude(&mut self, rest: Value, key: Value) -> Exec {
        let id = rest.id().ok_or_else(invalid)?;
        let key = self.stringify(key)?;
        if let Some((i, _)) = self.property(id, key)? {
            let len = match self.heap.get(id)? {
                Cell::Object(fields, _) => fields.len(),
                _ => return Err(invalid()),
            };
            if i >= len {
                return Err(invalid());
            }
            let last = i + 1 == len;
            if last {
                // Removing the tail leaves every other field offset intact,
                // so the existing hash index only needs the removed bucket.
                self.remove_index_tail(id, super::index::Keys::Fields, len, i)?;
            }
            let Cell::Object(fields, shape) = self.heap.get_mut(id)? else {
                return Err(invalid());
            };
            self.fuel.consume(len as u64)?;
            fields.remove(i);
            *shape = 0;
            if !last {
                self.invalidate_keys(id)?;
            }
        }
        Ok(())
    }
    pub(super) fn get(&mut self, obj: Value, key: Value) -> Exec<Value> {
        self.get_at(obj, key, None)
    }
    pub(super) fn get_at(&mut self, obj: Value, key: Value, site: Option<u32>) -> Exec<Value> {
        if obj.nullish() {
            return Err(exception(
                "TypeError",
                "cannot read property of null or undefined",
            ));
        }
        let key = self.stringify(key)?;
        let name = self.heap.text(key)?;
        self.fuel.consume(name.len() as u64)?;
        if obj.kind == Kind::Native(Native::CodeMode) {
            if name == "state" {
                return self.ensure_state();
            }
            if name == "define" {
                return Ok(Value::new(Kind::Native(Native::Define)));
            }
            if let Some(obj) = self.session.registry
                && let Some(id) = obj.id()
            {
                return Ok(self.property(id, key)?.map_or(Value::UNDEFINED, |(_, v)| v));
            }
            return Ok(Value::UNDEFINED);
        }
        if matches!(obj.kind, Kind::Function(_) | Kind::Native(_))
            && !matches!(
                obj.kind,
                Kind::Native(
                    Native::Tools
                        | Native::Mcp
                        | Native::Server(_)
                        | Native::Console
                        | Native::CodeMode
                        | Native::Prototype(_)
                        | Native::Builtin(Bi::Math | Bi::Json | Bi::Reflect)
                )
            )
        {
            let method = match name {
                "call" => Some(Bi::FunctionCall),
                "apply" => Some(Bi::FunctionApply),
                "bind" => Some(Bi::FunctionBind),
                _ => None,
            };
            if let Some(method) = method {
                return Ok(Value::new(Kind::Native(Native::Builtin(method)))
                    .tagged(obj.label.join(key.label)));
            }
        }
        if matches!(obj.kind, Kind::Host(_)) {
            return self.host_get(obj, key);
        }
        let obj = match obj.kind {
            Kind::Uint8Array(_) | Kind::UrlSearchParams(_) => obj.tagged(self.heap.label(obj)?),
            _ => obj,
        };
        if let Some(method) = self.builtin_get(obj, key)? {
            return Ok(method.tagged(obj.label).tagged(key.label));
        }
        let name = self.heap.text(key)?;
        let result = match obj.kind {
            Kind::Native(Native::Tools | Native::Mcp | Native::Server(_)) => {
                self.tool_path(obj, key)?
            }
            Kind::Native(Native::Promise) | Kind::Promise(_) => Self::promise_method(obj, name),
            Kind::Object(id) => {
                let own = name == "hasOwnProperty";
                let is_to_string = name == "toString";
                if let Some((v, _)) = self.own_property_at(id, key, site)? {
                    v
                } else if own && !self.heap.null_prototype(id)? {
                    Value::new(Kind::Native(Native::Builtin(Bi::ObjectHasOwnProperty)))
                } else if is_to_string && !self.heap.null_prototype(id)? {
                    let method = if matches!(self.heap.get(id)?, Cell::Object(f, _) if f.tag().is_some())
                    {
                        Bi::ErrorToString
                    } else {
                        Bi::ObjectToString
                    };
                    Value::new(Kind::Native(Native::Builtin(method)))
                } else {
                    Value::UNDEFINED
                }
            }
            Kind::Array(id) => {
                let items = self.heap.array(id)?;
                match name {
                    "length" => Value::number(items.len() as f64).tagged(self.heap.label(obj)?),
                    _ => index(name)
                        .and_then(|i| items.get(i))
                        .filter(|v| v.kind != Kind::Hole)
                        .unwrap_or(Value::UNDEFINED),
                }
            }
            Kind::Uint8Array(id) => index(name)
                .and_then(|i| self.typed_array_bytes(id).ok()?.get(i).copied())
                .map(|b| Value::number(b as f64).tagged(obj.label))
                .unwrap_or(Value::UNDEFINED),
            Kind::Static(_) | Kind::Text(_) => {
                if name == "length" {
                    Value::number(self.heap.units(&mut self.fuel, obj)? as f64)
                } else if let Some(i) = index(name) {
                    self.unit_text(obj, i)?.unwrap_or(Value::UNDEFINED)
                } else {
                    Value::UNDEFINED
                }
            }
            Kind::Native(Native::Console) => {
                let level = match name {
                    "log" => ConsoleLevel::Log,
                    "error" => ConsoleLevel::Error,
                    "warn" => ConsoleLevel::Warn,
                    "info" => ConsoleLevel::Info,
                    _ => return Ok(Value::UNDEFINED),
                };
                Value::new(Kind::Native(Native::Log(level)))
            }
            _ => Value::UNDEFINED,
        };
        Ok(result.tagged(obj.label).tagged(key.label))
    }
    pub(super) fn set(&mut self, obj: Value, key: Value, value: Value) -> Exec {
        self.set_at(obj, key, value, None)
    }
    pub(super) fn set_at(
        &mut self,
        obj: Value,
        key: Value,
        value: Value,
        site: Option<u32>,
    ) -> Exec {
        let string = key.string();
        let key = self.stringify(key)?;
        let name = self.heap.text(key)?;
        self.fuel.consume(name.len() as u64)?;
        if matches!(obj.kind, Kind::Url(_)) {
            return self.url_set(obj, key, value);
        }
        if matches!(obj.kind, Kind::RegExp(_))
            && name == "lastIndex"
            && self.matching_set(obj, "lastIndex", value)?
        {
            return Ok(());
        }
        let name = self.heap.text(key)?;
        match obj.kind {
            Kind::Object(id) => self.set_object(id, key, value, string, site),
            Kind::Array(id) => {
                let pos = index(name);
                let length = if name == "length" {
                    let n = self.number(value)?;
                    if n != n as u32 as f64 {
                        return Err(exception("RangeError", "invalid array length"));
                    }
                    n as usize
                } else if let Some(i) = pos {
                    i + 1
                } else {
                    return Err(exception("TypeError", "invalid array property"));
                };
                let items = self.heap.array_mut(id)?;
                if length > items.len() {
                    let count = length - items.len();
                    let label = if pos.is_some() {
                        value.label.join(key.label)
                    } else {
                        Label::TRUSTED_LOCAL
                    };
                    items.reserve_to(&mut self.bytes, length, label)?;
                    self.fuel.consume(count as u64)?;
                    items.resize(&mut self.bytes, length, Value::new(Kind::Hole))?;
                }
                if let Some(i) = pos {
                    items.set(&mut self.bytes, i, value.tagged(key.label))?;
                } else {
                    items.truncate(length);
                }
                self.heap.join_label(id, key.label.join(value.label))
            }
            Kind::Uint8Array(id) => {
                if let Some(i) = index(name) {
                    let byte = self.coerce_uint8(value)?;
                    let provenance = self.heap.label(value)?.join(key.label).join(obj.label);
                    if let Some(slot) = self.typed_array_bytes_mut(id)?.get_mut(i) {
                        *slot = byte;
                        self.heap.join_label(id, provenance)?;
                    }
                }
                Ok(())
            }
            _ => Err(exception(
                "TypeError",
                "cannot assign property on this value",
            )),
        }
    }
    pub(super) fn delete_prop(&mut self, obj: Value, key: Value) -> Exec<bool> {
        if obj.nullish() {
            return Err(exception(
                "TypeError",
                "cannot delete property of null or undefined",
            ));
        }
        let key = self.stringify(key)?;
        match obj.kind {
            Kind::Object(id) => {
                if self.heap.text(key)? == "stack"
                    && let Cell::Object(fields, _) = self.heap.get_mut(id)?
                    && let Some(tag) = fields.tag_mut()
                    && tag.stack.take().is_some()
                {
                    return Ok(true);
                }
                self.exclude(obj, key)?;
                Ok(true)
            }
            Kind::Array(id) => {
                let name = self.heap.text(key)?;
                self.fuel.consume(name.len() as u64)?;
                let is_template = matches!(
                    self.heap.get(id)?,
                    Cell::Match(m) if m.input.kind == Kind::Hole
                );
                if matches!(name, "length" | "push") || (is_template && name == "raw") {
                    return Err(exception("TypeError", "cannot delete property"));
                }
                if let Some(i) = index(name) {
                    if is_template {
                        return Err(exception("TypeError", "cannot delete property"));
                    }
                    let items = self.heap.array_mut(id)?;
                    if i < items.len() {
                        items.set(&mut self.bytes, i, Value::new(Kind::Hole))?;
                    }
                }
                Ok(true)
            }
            Kind::Static(_) | Kind::Text(_) => {
                let name = self.heap.text(key)?;
                self.fuel.consume(name.len() as u64)?;
                let own = match index(name) {
                    Some(i) => i < self.heap.units(&mut self.fuel, obj)?,
                    None => name == "length",
                };
                if own {
                    return Err(exception("TypeError", "cannot delete property"));
                }
                Ok(true)
            }
            _ => Ok(true),
        }
    }
    pub(super) fn merge(&mut self, to: Value, from: Value) -> Exec {
        if let Kind::Object(id) = from.kind {
            let mut i = 0;
            loop {
                let Cell::Object(fields, _) = self.heap.get(id)? else {
                    return Err(invalid());
                };
                let Some((k, v)) = fields.get(i) else { break };
                self.fuel.consume(1)?;
                self.set(
                    to,
                    k.tagged(from.label),
                    v.tagged(from.label).tagged(k.label),
                )?;
                i += 1;
            }
        } else if from.string() || matches!(from.kind, Kind::Array(_)) {
            let id = self.iterable(from)?;
            for i in 0..self.heap.array(id)?.len() {
                self.fuel.consume(1)?;
                let v = self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                if v.kind != Kind::Hole {
                    self.set(
                        to,
                        Value::number(i as f64).tagged(from.label),
                        v.tagged(from.label),
                    )?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn make_error(
        &mut self,
        chunk: Option<&Chunk>,
        kind: &'static str,
        message: Value,
    ) -> Exec<Value> {
        self.make_tagged_error(chunk, kind, message, None)
    }

    pub(super) fn make_tagged_error(
        &mut self,
        chunk: Option<&Chunk>,
        kind: &'static str,
        message: Value,
        call_id: Option<crate::CallId>,
    ) -> Exec<Value> {
        self.make_tagged_error_with_site(chunk, kind, message, call_id, None)
    }

    pub(super) fn make_tagged_error_with_site(
        &mut self,
        chunk: Option<&Chunk>,
        kind: &'static str,
        message: Value,
        call_id: Option<crate::CallId>,
        call_site: Option<&str>,
    ) -> Exec<Value> {
        use crate::arena::ErrorTag;
        let stack = self.error_stack_with_site(chunk, kind, message, call_site)?;
        let tag = ErrorTag {
            class: kind,
            call_id,
            stack: Some(stack),
        };
        let fields = ObjectFields::new(&mut self.bytes, Some(tag))?;
        let error = Value::new(Kind::Object(self.alloc(Cell::Object(fields, 0))?));
        let name = match Atom::lookup(kind) {
            Some(atom) => Value::atom(atom),
            None => self.text(kind)?,
        };
        self.set(error, Value::atom(Atom::Name), name)?;
        self.set(error, Value::atom(Atom::Message), message)?;
        Ok(error.tagged(message.label))
    }
    pub(super) fn error_is_error(&mut self, args: Args) -> Exec<Value> {
        let value = args.first(self)?;
        let is = match value.kind {
            Kind::Object(id) => {
                matches!(self.heap.get(id)?, Cell::Object(f, _) if f.tag().is_some())
            }
            _ => false,
        };
        Ok(Value::new(Kind::Bool(is)).tagged(value.label))
    }

    fn install_error_cause(&mut self, err: Value, options: Value) -> Exec<Value> {
        let Some(id) = options.id() else {
            return Ok(err);
        };
        if !matches!(self.heap.get(id)?, Cell::Object(..)) {
            return Ok(err);
        }
        let key = Value::atom(Atom::Cause);
        let Some((cause, _)) = self.own_property(id, key)? else {
            return Ok(err);
        };
        let cause_label = self.heap.label(cause)?.join(options.label);
        let label = err.label.join(options.label).join(cause_label);
        self.set(err, key.tagged(options.label), cause.tagged(options.label))?;
        Ok(err.tagged(label))
    }

    pub(super) fn native(
        &mut self,
        chunk: &Chunk,
        n: Native,
        receiver: Value,
        args: Args,
    ) -> Exec<Value> {
        let values = args.values(self)?;
        let first = values.first().unwrap_or(Value::UNDEFINED);
        let empty = values.is_empty();
        match n {
            Native::Define | Native::CodeMode | Native::Prototype(_) => {
                Err(exception("TypeError", "not callable"))
            }
            #[cfg(feature = "indirect-eval")]
            Native::Eval => Err(exception("TypeError", "invalid eval context")),
            Native::Builtin(_) => Err(invalid()),
            Native::PromiseMethod(method) => self.promise_call(chunk, method, receiver, args),
            Native::Resolver(id) => {
                let Cell::Resolver {
                    promise,
                    token,
                    reject,
                } = *self.heap.get(id)?
                else {
                    return Err(invalid());
                };
                self.resolve_once(
                    promise,
                    token,
                    if reject {
                        Reply::err(first)
                    } else {
                        Reply::ok(first)
                    },
                )?;
                Ok(Value::UNDEFINED)
            }
            Native::Tool(path) => self.dispatch_tool(chunk, path, first),
            Native::Tools | Native::Server(_) | Native::Mcp | Native::Promise => {
                Err(exception("TypeError", "not callable"))
            }
            Native::Log(level) => {
                self.log(level, args)?;
                Ok(Value::UNDEFINED)
            }
            Native::String if empty => Ok(Value::atom(Atom::Empty)),
            Native::String => self.stringify(first),
            Native::Boolean => Ok(Value::new(Kind::Bool(self.truthy(first)?)).tagged(first.label)),
            Native::Number => {
                Ok(Value::number(if empty { 0. } else { self.number(first)? }).tagged(first.label))
            }
            Native::Array => {
                if values.len() == 1 && matches!(first.kind, Kind::Number(_)) {
                    let array = self.array()?;
                    self.set(array, Value::atom(Atom::Length), first)?;
                    Ok(array)
                } else {
                    args.into_array(self)
                }
            }
            Native::Push => {
                args.append_to(self, receiver, self.stack.len(), 0)?;
                let Kind::Array(id) = receiver.kind else {
                    return Err(exception("TypeError", "expected array"));
                };
                Ok(Value::number(self.heap.array(id)?.len() as f64)
                    .tagged(self.heap.label(receiver)?))
            }
            Native::Error(ErrorKind::Aggregate) => {
                let message = values.get(1).unwrap_or(Value::UNDEFINED);
                let options = values.get(2).unwrap_or(Value::UNDEFINED);
                let items = self.iterable(first)?;
                let errors = self.array()?.tagged(first.label);
                self.extend(errors, items, 0)?;
                let message = if message.kind == Kind::Undefined {
                    Value::atom(Atom::Empty).tagged(message.label)
                } else {
                    self.stringify(message)?
                };
                let err = self.make_error(Some(chunk), "AggregateError", message)?;
                self.set(err, Value::atom(Atom::Errors), errors)?;
                let err = self.install_error_cause(err, options)?;
                Ok(err.tagged(self.heap.label(errors)?))
            }
            Native::Error(kind) => {
                let options = args.values(self)?.get(1).unwrap_or(Value::UNDEFINED);
                let message = if first.kind == Kind::Undefined {
                    Value::atom(Atom::Empty).tagged(first.label)
                } else {
                    self.stringify(first)?
                };
                let err = self.make_error(Some(chunk), kind.as_str(), message)?;
                self.install_error_cause(err, options)
            }
            Native::Console => Err(exception("TypeError", "console is not callable")),
        }
    }
}
