//! Search using byte offsets; expose UTF-16 indices without rescanning prefixes.
use super::*;

pub(super) struct Scan {
    pub(super) input: Value,
    pub(super) literal: Option<Value>,
    pub(super) global: bool,
    update: Option<Value>,
    repeat: bool,
    sticky: bool,
    cursor: Option<usize>,
    counted: usize,
    units: usize,
}

impl Scan {
    pub(super) fn new(vm: &mut Vm, method: Bi, input: Value, pattern: Value) -> Exec<Self> {
        let mut input = input.tagged(pattern.label);
        let mut cursor = Some(0);
        let (mut counted, mut units) = (0, 0);
        let mut update = None;
        let mut sticky = false;
        let all = matches!(method, Bi::StringMatchAll | Bi::StringReplaceAll);
        let exec = matches!(method, Bi::RegExpTest | Bi::RegExpExec);
        let (literal, global) = if matches!(pattern.kind, Kind::RegExp(_)) || exec {
            let (source, flags, last) = fields(&vm.heap, pattern)?;
            let parsed = vm.compile_match(source, flags)?;
            let global = parsed.global;
            sticky = parsed.sticky && method != Bi::StringSplit;
            input = input.tagged(source.label).tagged(flags.label);
            if all && !global {
                return Err(exception("TypeError", "global regular expression required"));
            }
            let single = exec
                || (sticky && !global && matches!(method, Bi::StringMatch | Bi::StringReplace));
            if (global || sticky) && (single || method == Bi::StringMatchAll) {
                let offset = vm.number(last)? as usize;
                input = input.tagged(last.label);
                if offset > 0 {
                    cursor = None;
                    if offset <= vm.heap.units(&mut vm.fuel, input)? {
                        // Between surrogate halves, back up to the whole character.
                        let (byte, split) = vm.heap.seek(&mut vm.fuel, input, offset)?;
                        cursor = Some(byte);
                        counted = byte;
                        units = offset - usize::from(split);
                    }
                }
                if single {
                    update = Some(pattern)
                }
            } else if global
                && matches!(
                    method,
                    Bi::StringMatch | Bi::StringReplace | Bi::StringReplaceAll
                )
            {
                vm.matching_set(pattern, "lastIndex", Value::number(0.))?;
            }
            (None, global)
        } else {
            let text = vm.stringify(pattern)?;
            input = input.tagged(text.label);
            (Some(text), all)
        };
        let repeat = method == Bi::StringSplit || (global && !exec && method != Bi::StringSearch);
        Ok(Self {
            input,
            literal,
            global,
            repeat,
            sticky,
            cursor,
            update,
            counted,
            units,
        })
    }

    pub(super) fn index(&mut self, vm: &mut Vm, byte: usize) -> Exec<Value> {
        let part = vm
            .heap
            .text(self.input)?
            .get(self.counted..byte)
            .ok_or_else(invalid)?;
        vm.fuel.consume_bytes(part.len())?;
        self.units += utf16_len(part);
        self.counted = byte;
        Ok(Value::number(self.units as f64).tagged(self.input.label))
    }

    pub(super) fn next(&mut self, vm: &mut Vm) -> Exec<Option<RegexMatch>> {
        vm.fuel.consume(1)?;
        let text = vm.heap.text(self.input)?;
        let cursor = self.cursor.take();
        let mut hit = match (cursor, self.literal) {
            (None, _) => None,
            (Some(start), Some(literal)) => {
                let needle = vm.heap.text(literal)?;
                let tail = text.get(start..).ok_or_else(invalid)?;
                vm.fuel.consume_bytes(needle.len())?;
                let found = tail.find(needle);
                vm.fuel.consume_bytes(found.unwrap_or(tail.len()))?;
                found.map(|i| RegexMatch {
                    start: start + i,
                    end: start + i + needle.len(),
                    captures: Vec::new(),
                })
            }
            (Some(start), None) => {
                vm.match_cache
                    .current_mut()?
                    .exec_next(text, start, &mut vm.bytes, &mut vm.fuel)?
            }
        };
        if self.sticky
            && let Some(found) = &hit
            && Some(found.start) != cursor
        {
            vm.bytes.release(found.charged_bytes());
            hit = None;
        }
        if let Some(found) = &hit
            && self.repeat
        {
            self.cursor = if found.start == found.end {
                text.get(found.end..)
                    .ok_or_else(invalid)?
                    .chars()
                    .next()
                    .map(|c| found.end + c.len_utf8())
            } else {
                Some(found.end)
            };
        }
        if let Some(re) = self.update.take() {
            let end = match &hit {
                None => 0,
                Some(found) => {
                    // Leave the count at the match start, which callers ask for next.
                    self.index(vm, found.start)?;
                    let text = vm.heap.text(self.input)?;
                    let text = text.get(found.start..found.end).ok_or_else(invalid)?;
                    vm.fuel.consume_bytes(text.len())?;
                    self.units + utf16_len(text)
                }
            };
            let end = Value::number(end as f64).tagged(self.input.label);
            vm.matching_set(re, "lastIndex", end)?;
        }
        Ok(hit)
    }
}
