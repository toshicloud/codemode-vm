//! Parse directly into arena cells, preserving insertion order, negative zero
//! and overflowing numbers without building a recursive intermediate tree.
use super::*;

fn syntax() -> VmError {
    exception("SyntaxError", "invalid JSON")
}

struct Input {
    text: Value,
    offset: usize,
}

impl Input {
    fn rest<'a>(&self, vm: &'a Vm) -> Exec<&'a str> {
        vm.heap
            .text(self.text)?
            .get(self.offset..)
            .ok_or_else(syntax)
    }

    fn whitespace(&mut self, vm: &Vm) -> Exec {
        self.offset += self
            .rest(vm)?
            .bytes()
            .take_while(|b| matches!(b, b' ' | b'\n' | b'\r' | b'\t'))
            .count();
        Ok(())
    }

    fn take(&mut self, vm: &Vm, token: &str) -> Exec<bool> {
        if self.rest(vm)?.starts_with(token) {
            self.offset += token.len();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn digits(&mut self, vm: &Vm) -> Exec {
        let n = self
            .rest(vm)?
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        if n == 0 {
            return Err(syntax());
        }
        self.offset += n;
        Ok(())
    }

    fn number(&mut self, vm: &Vm) -> Exec<Value> {
        let start = self.offset;
        self.take(vm, "-")?;
        if !self.take(vm, "0")? {
            self.digits(vm)?;
        }
        if self.take(vm, ".")? {
            self.digits(vm)?;
        }
        if self.take(vm, "e")? || self.take(vm, "E")? {
            if !self.take(vm, "+")? {
                self.take(vm, "-")?;
            }
            self.digits(vm)?;
        }
        let s = vm
            .heap
            .text(self.text)?
            .get(start..self.offset)
            .ok_or_else(syntax)?;
        Ok(Value::number(s.parse().map_err(|_| syntax())?))
    }

    fn string(&mut self, vm: &mut Vm) -> Exec<Value> {
        if !self.take(vm, "\"")? {
            return Err(syntax());
        }
        let mut out = String::new();
        if let Err(e) = self.decode(vm, &mut out) {
            vm.bytes.release(out.capacity());
            return Err(e);
        }
        Ok(Value::new(Kind::Text(vm.alloc(Cell::Text(out))?)).tagged(self.text.label))
    }

    fn decode(&mut self, vm: &mut Vm, out: &mut String) -> Exec {
        let mut chars = vm
            .heap
            .text(self.text)?
            .get(self.offset..)
            .ok_or_else(syntax)?
            .chars();
        let initial = chars.as_str().len();
        while let Some(c) = chars.next() {
            let c = match c {
                '"' => {
                    self.offset += initial - chars.as_str().len();
                    return Ok(());
                }
                '\0'..='\x1f' => return Err(syntax()),
                '\\' => match chars.next().ok_or_else(syntax)? {
                    c @ ('"' | '/' | '\\') => c,
                    'b' => '\x08',
                    'f' => '\x0c',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'u' => unicode(&mut chars)?,
                    _ => return Err(syntax()),
                },
                c => c,
            };
            vm.bytes.grow_string(out, c.len_utf8())?;
            out.push(c);
        }
        Err(syntax())
    }

    fn value(&mut self, vm: &mut Vm, stack: &mut Vec<Value>) -> Exec<Value> {
        self.whitespace(vm)?;
        let value = if self.take(vm, "null")? {
            Value::new(Kind::Null)
        } else if self.take(vm, "true")? {
            Value::new(Kind::Bool(true))
        } else if self.take(vm, "false")? {
            Value::new(Kind::Bool(false))
        } else if self.rest(vm)?.starts_with('"') {
            self.string(vm)?
        } else if self.rest(vm)?.starts_with(['[', '{']) {
            if stack.len() >= vm.config.max_call_depth {
                return Err(VmError::CallDepthExceeded {
                    limit: vm.config.max_call_depth,
                });
            }
            let (container, close) = if self.take(vm, "[")? {
                (vm.array()?, "]")
            } else {
                self.offset += 1;
                (vm.object()?, "}")
            };
            self.whitespace(vm)?;
            if !self.take(vm, close)? {
                vm.bytes.push(stack, container)?;
            }
            container
        } else {
            self.number(vm)?
        };
        Ok(value.tagged(self.text.label))
    }

    fn parse(&mut self, vm: &mut Vm, stack: &mut Vec<Value>) -> Exec<Value> {
        let root = self.value(vm, stack)?;
        while let Some(&parent) = stack.last() {
            vm.fuel.consume(1)?;
            let depth = stack.len();
            self.whitespace(vm)?;
            if matches!(parent.kind, Kind::Object(_)) {
                let key = self.string(vm)?;
                self.whitespace(vm)?;
                if !self.take(vm, ":")? {
                    return Err(syntax());
                }
                let value = self.value(vm, stack)?;
                vm.set(parent, key, value)?;
            } else {
                let value = self.value(vm, stack)?;
                vm.append(parent, value)?;
            }
            if stack.len() > depth {
                continue;
            }
            while let Some(container) = stack.last() {
                vm.fuel.consume(1)?;
                self.whitespace(vm)?;
                if self.take(vm, ",")? {
                    break;
                }
                let close = if matches!(container.kind, Kind::Array(_)) {
                    "]"
                } else {
                    "}"
                };
                if !self.take(vm, close)? {
                    return Err(syntax());
                }
                stack.pop();
            }
        }
        self.whitespace(vm)?;
        if !self.rest(vm)?.is_empty() {
            return Err(syntax());
        }
        Ok(root)
    }
}

fn hex(chars: &mut std::str::Chars<'_>) -> Exec<u32> {
    let mut n = 0;
    for _ in 0..4 {
        n = n * 16
            + chars
                .next()
                .and_then(|c| c.to_digit(16))
                .ok_or_else(syntax)?;
    }
    Ok(n)
}

// Arena strings are UTF-8. Match indexed string access for isolated surrogates.
fn unicode(chars: &mut std::str::Chars<'_>) -> Exec<char> {
    let mut code = hex(chars)?;
    if (0xd800..=0xdbff).contains(&code)
        && let Some(s) = chars.as_str().strip_prefix("\\u")
    {
        let mut next = s.chars();
        let low = hex(&mut next)?;
        if (0xdc00..=0xdfff).contains(&low) {
            code = 0x10000 + ((code - 0xd800) << 10) + low - 0xdc00;
            *chars = next;
        }
    }
    Ok(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER))
}

pub(super) fn parse(vm: &mut Vm, value: Value) -> Exec<Value> {
    let text = vm.stringify(value)?;
    // Precharge every byte before any scanning, decoding or number conversion.
    vm.fuel.consume(vm.heap.text(text)?.len() as u64)?;
    let mut stack = Vec::new();
    let result = Input { text, offset: 0 }.parse(vm, &mut stack);
    vm.bytes.release(stack.capacity() * size_of::<Value>());
    result
}
