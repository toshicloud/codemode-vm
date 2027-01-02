//! Stackless JSON builtins. Only the continuation and the callback arguments
//! need to be rooted while JavaScript is running.
use super::*;

mod parse;
mod write;

use write::Writer;

const EMPTY: Value = Value::atom(Atom::Empty);
const UNDEF: Value = Value::UNDEFINED;
type Progress = Result<Value, (Value, [Value; 2])>;

fn omitted(v: Value) -> bool {
    match v.kind {
        Kind::Native(
            Native::Builtin(Bi::Json)
            | Native::Console
            | Native::Tools
            | Native::Mcp
            | Native::Server(_),
        ) => false,
        Kind::Hole | Kind::Undefined | Kind::Function(_) | Kind::Native(_) => true,
        _ => false,
    }
}

// One flat arena array keeps every live holder, key snapshot and pending
// callback input visible to the collector. The synthetic root has key "".
#[derive(Clone, Copy)]
struct Cursor {
    holder: Value,
    keys: Value,
    next: usize,
    emitted: bool,
    key: Value,
    value: Value,
}
const WIDTH: usize = 6;

impl Cursor {
    fn new(holder: Value, keys: Value) -> Self {
        Self {
            holder,
            keys,
            next: 0,
            emitted: false,
            key: UNDEF,
            value: UNDEF,
        }
    }

    fn cells(self) -> [Value; WIDTH] {
        [
            self.holder,
            self.keys,
            Value::number(self.next as f64),
            Value::new(Kind::Bool(self.emitted)),
            self.key,
            self.value,
        ]
    }

    fn read(stack: &ValueVec) -> Exec<Self> {
        let base = stack.len().checked_sub(WIDTH).ok_or_else(invalid)?;
        let [
            holder,
            keys,
            Value {
                kind: Kind::Number(Num(next)),
                ..
            },
            Value {
                kind: Kind::Bool(emitted),
                ..
            },
            key,
            value,
        ] = std::array::from_fn(|i| stack.get(base + i).expect("validated cursor"))
        else {
            return Err(invalid());
        };
        Ok(Self {
            holder,
            keys,
            next: next as usize,
            emitted,
            key,
            value,
        })
    }

    fn save(self, vm: &mut Vm, id: Id) -> Exec {
        let Cell::Array(stack) = vm.heap.get_mut(id)? else {
            return Err(invalid());
        };
        let base = stack.len().checked_sub(WIDTH).ok_or_else(invalid)?;
        for (i, v) in self.cells().into_iter().enumerate() {
            stack.set(&mut vm.bytes, base + i, v)?;
        }
        Ok(())
    }

    fn advance(&mut self, vm: &mut Vm) -> Exec<bool> {
        self.key = match self.keys.kind {
            Kind::Undefined if self.next == 0 => EMPTY,
            Kind::Number(len) if self.next < len.0 as usize => {
                vm.stringify(Value::number(self.next as f64))?
            }
            Kind::Array(id) => {
                let Some(key) = vm.heap.array(id)?.get(self.next) else {
                    return Ok(false);
                };
                key
            }
            _ => return Ok(false),
        };
        self.next += 1;
        self.value = vm.get(self.holder, self.key)?;
        Ok(true)
    }

    fn request(self) -> Progress {
        Err((self.holder, [self.key, self.value]))
    }

    fn revive(self, vm: &mut Vm, answer: Value) -> Exec {
        if answer.kind != Kind::Undefined {
            return vm.set(self.holder, self.key, answer);
        }
        if let Kind::Array(id) = self.holder.kind {
            let Cell::Array(items) = vm.heap.get_mut(id)? else {
                return Err(invalid());
            };
            let i = self.next.checked_sub(1).ok_or_else(invalid)?;
            if i < items.len() {
                items.set(&mut vm.bytes, i, Value::new(Kind::Hole))?;
            }
            Ok(())
        } else {
            vm.exclude(self.holder, self.key)
        }
    }
}

struct Walk {
    stack: Id,
    filter: Value,
    reviving: bool,
    callbacks: bool,
    writer: Writer,
}

impl Walk {
    fn descend(&self, vm: &mut Vm, holder: Value, depth: usize) -> Exec {
        let stack = vm.heap.array(self.stack)?;
        vm.fuel.consume(depth as u64 + 1)?;
        if stack
            .raw()
            .iter()
            .step_by(WIDTH)
            .any(|v| v.kind() == holder.kind)
        {
            return Err(exception(
                "TypeError",
                "Converting circular structure to JSON",
            ));
        }
        if depth >= vm.config.max_call_depth {
            return Err(VmError::CallDepthExceeded {
                limit: vm.config.max_call_depth,
            });
        }
        let keys = write::keys(vm, holder, self.filter)?;
        let frame = Cursor::new(holder, keys);
        for cell in frame.cells() {
            vm.append(Value::new(Kind::Array(self.stack)), cell)?;
        }
        Ok(())
    }

    fn run(&mut self, vm: &mut Vm, mut answer: Option<Value>) -> Exec<Progress> {
        loop {
            vm.fuel.consume(1)?;
            let stack = vm.heap.array(self.stack)?;
            let depth = (stack.len() / WIDTH).checked_sub(1).ok_or_else(invalid)?;
            let mut cursor = Cursor::read(stack)?;
            if let Some(v) = answer.take() {
                if self.reviving {
                    if depth == 0 {
                        return Ok(Ok(v));
                    }
                    cursor.revive(vm, v)?;
                    continue;
                }
                cursor.value = v;
                self.writer.result = self.writer.result.tagged(v.label);
            } else if cursor.advance(vm)? {
                cursor.save(vm, self.stack)?;
                self.writer.result = self
                    .writer
                    .result
                    .tagged(cursor.key.label)
                    .tagged(cursor.value.label);
                if self.reviving {
                    if matches!(cursor.value.kind, Kind::Array(_) | Kind::Object(_)) {
                        self.descend(vm, cursor.value, depth)?;
                        continue;
                    }
                    return Ok(cursor.request());
                }
                if self.callbacks {
                    return Ok(cursor.request());
                }
            } else {
                if depth == 0 {
                    return Ok(Ok(self.writer.result));
                }
                let Cell::Array(stack) = vm.heap.get_mut(self.stack)? else {
                    return Err(invalid());
                };
                stack.truncate(stack.len().checked_sub(WIDTH).ok_or_else(invalid)?);
                if self.reviving {
                    return Ok(Cursor::read(stack)?.request());
                }
                if cursor.emitted {
                    self.writer.indent(vm, depth - 1)?;
                }
                self.writer.push(
                    vm,
                    if matches!(cursor.holder.kind, Kind::Array(_)) {
                        "]"
                    } else {
                        "}"
                    },
                )?;
                continue;
            }

            let array = matches!(cursor.holder.kind, Kind::Array(_));
            if omitted(cursor.value) {
                if depth == 0 {
                    return Ok(Ok(UNDEF.tagged(self.writer.result.label)));
                }
                if !array {
                    continue;
                }
                cursor.value = Value::new(Kind::Null);
            }
            if depth != 0 {
                if cursor.emitted {
                    self.writer.push(vm, ",")?;
                }
                self.writer.indent(vm, depth)?;
                if !array {
                    self.writer.property(vm, cursor.key)?;
                }
            }
            if !self.reviving {
                if matches!(cursor.value.kind, Kind::Date(_)) {
                    let iso = vm.date_iso_string(cursor.value)?;
                    cursor.value = match iso {
                        Some(s) => vm.text(&s)?.tagged(cursor.value.label),
                        None => Value::new(Kind::Null).tagged(cursor.value.label),
                    };
                } else if matches!(cursor.value.kind, Kind::Url(_)) {
                    cursor.value = vm.url_href_value(cursor.value)?;
                }
                cursor.value = self.writer.project(vm, cursor.value)?;
            }
            cursor.emitted = true;
            cursor.save(vm, self.stack)?;
            self.writer.value(vm, cursor.value)?;
            if matches!(
                cursor.value.kind,
                Kind::Array(_) | Kind::Object(_) | Kind::Uint8Array(_)
            ) {
                self.descend(vm, cursor.value, depth)?;
            }
        }
    }
}

impl Vm {
    pub(super) fn json_get(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        if obj.kind != Kind::Native(Native::Builtin(Bi::Json)) {
            return Ok(None);
        }
        let method = match key {
            "parse" => Bi::JsonParse,
            "stringify" => Bi::JsonStringify,
            _ => return Ok(None),
        };
        Ok(Some(Value::new(Kind::Native(Native::Builtin(method)))))
    }

    pub(super) fn parse_value(&mut self, input: Value) -> Exec<Value> {
        parse::parse(self, input)
    }
    pub(super) fn json_call(&mut self, method: Bi, _receiver: Value, args: Args) -> Exec<Value> {
        if method == Bi::JsonParse {
            let input = args.values(self)?.first().unwrap_or(UNDEF);
            return parse::parse(self, input);
        }
        let state = self.json_init(method, args, false)?;
        self.json_next(state, None)?.map_err(|_| invalid())
    }

    pub(super) fn json_start(&mut self, method: Bi, args: Args) -> Exec<Value> {
        self.json_init(method, args, true)
    }

    fn json_init(&mut self, method: Bi, args: Args, callbacks: bool) -> Exec<Value> {
        let args = args.values(self)?;
        let input = args.first().unwrap_or(UNDEF);
        let replacer = args.get(1).unwrap_or(UNDEF);
        let space = args.get(2).unwrap_or(UNDEF);
        let (root, filter, gap) = match method {
            Bi::JsonParse => (parse::parse(self, input)?, UNDEF, EMPTY),
            Bi::JsonStringify => (
                input,
                write::filter(self, replacer)?,
                write::gap(self, space)?,
            ),
            _ => return Err(exception("TypeError", "not callable")),
        };
        let holder = self.object()?;
        self.set(holder, EMPTY, root)?;
        let stack = self.array()?;
        for cell in Cursor::new(holder, UNDEF).cells() {
            self.append(stack, cell)?;
        }
        // The writer needs a mutable buffer across callback suspensions.
        let result = Value::new(Kind::Text(self.alloc(Cell::Text(String::new()))?))
            .tagged(filter.label)
            .tagged(space.label)
            .tagged(replacer.label);
        let state = self.array()?;
        for cell in [
            stack,
            filter,
            gap,
            result,
            Value::new(Kind::Bool(method == Bi::JsonParse)),
            Value::new(Kind::Bool(callbacks)),
        ] {
            self.append(state, cell)?;
        }
        Ok(state)
    }

    // A replacer runs before descent, a reviver after descent. Never retain a
    // borrow into the arena while requesting a call. The private output cell
    // owns its charged buffer between calls, including exceptional exits.
    pub(super) fn json_next(&mut self, state: Value, answer: Option<Value>) -> Exec<Progress> {
        let id = state.id().ok_or_else(invalid)?;
        let Some([stack, filter, gap, result, revive, callback]) =
            self.heap.array(id)?.values().exact()
        else {
            return Err(invalid());
        };
        let output = result.id().ok_or_else(invalid)?;
        let Cell::Text(text) = self.heap.get_mut(output)? else {
            return Err(invalid());
        };
        let mut walk = Walk {
            stack: stack.id().ok_or_else(invalid)?,
            filter,
            reviving: revive.kind == Kind::Bool(true),
            callbacks: callback.kind == Kind::Bool(true),
            writer: Writer {
                text: std::mem::take(text),
                gap,
                result,
            },
        };
        let progress = walk.run(self, answer);
        let Cell::Text(text) = self.heap.get_mut(output)? else {
            return Err(invalid());
        };
        *text = walk.writer.text;
        let Cell::Array(cells) = self.heap.get_mut(id)? else {
            return Err(invalid());
        };
        cells.set(&mut self.bytes, 3, walk.writer.result)?;
        progress
    }
}
