//! String replacement templates and GC-visible plans for stackless callbacks.
use super::*;

struct Output<'a> {
    text: String,
    bytes: &'a mut ByteBudget,
    fuel: &'a mut FuelBudget,
}

impl Output<'_> {
    fn push(&mut self, part: &str) -> Exec {
        self.fuel.consume(part.len() as u64)?;
        self.bytes.grow_string(&mut self.text, part.len())?;
        self.text.push_str(part);
        Ok(())
    }

    fn substitute(
        &mut self,
        input: &str,
        hit: &RegexMatch,
        mut template: &str,
        regex: Option<&BudgetedRegex>,
    ) -> Exec {
        self.fuel.consume(template.len() as u64)?;
        while let Some((before, after)) = template.split_once('$') {
            self.push(before)?;
            let mut consumed = 1;
            let part = match after.as_bytes().first() {
                Some(b'$') => "$",
                Some(b'&') => input.get(hit.start..hit.end).ok_or_else(invalid)?,
                Some(b'`') => input.get(..hit.start).ok_or_else(invalid)?,
                Some(b'\'') => input.get(hit.end..).ok_or_else(invalid)?,
                Some(b'<')
                    if let Some(re) = regex
                        && let Some((name, _)) = after[1..].split_once('>') =>
                {
                    let mut named = false;
                    let mut part = "";
                    for (i, capture) in re.capture_names().enumerate() {
                        self.fuel.consume(1 + name.len() as u64)?;
                        named |= capture.is_some();
                        if capture == Some(name) {
                            if let Some(Some(range)) = hit.captures.get(i) {
                                part = input.get(range.clone()).ok_or_else(invalid)?;
                            }
                            break;
                        }
                    }
                    if named {
                        consumed = name.len() + 2;
                        part
                    } else {
                        consumed = 0;
                        "$"
                    }
                }
                Some(digit @ b'0'..=b'9') => {
                    let mut group = usize::from(digit - b'0');
                    if let Some(next @ b'0'..=b'9') = after.as_bytes().get(1) {
                        let pair = group * 10 + usize::from(next - b'0');
                        if pair > 0 && pair < hit.captures.len() {
                            group = pair;
                            consumed = 2
                        }
                    }
                    match hit.captures.get(group).filter(|_| group != 0) {
                        Some(Some(range)) => input.get(range.clone()).ok_or_else(invalid)?,
                        Some(None) => "",
                        None => {
                            consumed = 0;
                            "$"
                        }
                    }
                }
                _ => {
                    consumed = 0;
                    "$"
                }
            };
            self.push(part)?;
            template = after.get(consumed..).ok_or_else(invalid)?;
        }
        self.push(template)
    }
}

impl Vm {
    pub(super) fn replace_text(
        &mut self,
        method: &str,
        receiver: Value,
        pattern: Value,
        replacement: Value,
    ) -> Exec<Value> {
        let input = self.match_input(receiver)?;
        let mut scan = Scan::new(self, method, input, pattern)?;
        let input = scan.input;
        let template = self.stringify(replacement)?;
        let mut text = String::new();
        let mut prev = 0;
        while let Some(hit) = scan.next(self)? {
            let raw = self.heap.text(input)?;
            let mut out = Output {
                text,
                bytes: &mut self.bytes,
                fuel: &mut self.fuel,
            };
            out.push(raw.get(prev..hit.start).ok_or_else(invalid)?)?;
            let regex = if scan.literal.is_none() {
                Some(self.match_cache.current()?)
            } else {
                None
            };
            out.substitute(raw, &hit, self.heap.text(template)?, regex)?;
            text = out.text;
            prev = hit.end;
            self.bytes.release(hit.charged_bytes());
        }
        let mut out = Output {
            text,
            bytes: &mut self.bytes,
            fuel: &mut self.fuel,
        };
        out.push(self.heap.text(input)?.get(prev..).ok_or_else(invalid)?)?;
        let text = out.text;
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(text))?))
            .tagged(input.label.join(template.label)))
    }

    // A plan contains only the unmatched spans. It has one more entry than
    // the list of calls, including when there are no matches at all.
    pub(in crate::vm) fn matching_plan(
        &mut self,
        method: &'static str,
        receiver: Value,
        args: Id,
    ) -> Exec<(Value, Value)> {
        let (pattern, callback) = arguments(self.heap.array(args)?);
        let input = self.match_input(receiver)?;
        let mut scan = Scan::new(self, method, input, pattern)?;
        let input = scan.input;
        let plan = self.array()?.tagged(input.label.join(callback.label));
        let calls = self.array()?;
        let mut prev = 0;
        while let Some(hit) = scan.next(self)? {
            let span = self.match_slice(input, prev..hit.start)?;
            self.append(plan, span)?;
            let args = self.array()?;
            if scan.literal.is_some() {
                let full = self.match_slice(input, hit.start..hit.end)?;
                self.append(args, full)?;
            } else {
                self.append_captures(args, input, &hit, 0, usize::MAX)?;
            }
            let groups = if scan.literal.is_none() {
                self.named_groups(args, input.label)?
            } else {
                Value::UNDEFINED
            };
            let offset = scan.index(self, hit.start)?;
            self.append(args, offset)?;
            self.append(args, input)?;
            if groups.kind != Kind::Undefined {
                self.append(args, groups)?;
            }
            self.append(calls, args)?;
            prev = hit.end;
            self.bytes.release(hit.charged_bytes());
        }
        let tail = self.match_slice(input, prev..self.heap.text(input)?.len())?;
        self.append(plan, tail)?;
        Ok((plan, calls))
    }

    pub(in crate::vm) fn matching_finish(&mut self, plan: Value, results: Value) -> Exec<Value> {
        let spans = plan.id().ok_or_else(invalid)?;
        let values = results.id().ok_or_else(invalid)?;
        let n = self.heap.array(values)?.len();
        if self.heap.array(spans)?.len() != n + 1 {
            return Err(invalid());
        }
        let mut label = plan.label.join(results.label);
        let mut text = String::new();
        for i in 0..=n {
            self.fuel.consume(1)?;
            let span = *self.heap.array(spans)?.get(i).ok_or_else(invalid)?;
            let value = if let Some(&v) = self.heap.array(values)?.get(i) {
                self.stringify(v)?
            } else {
                Value::new(Kind::Static(""))
            };
            for part in [span, value] {
                label = label.join(part.label);
                let s = self.heap.text(part)?;
                self.fuel.consume(s.len() as u64)?;
                self.bytes.grow_string(&mut text, s.len())?;
                text.push_str(s);
            }
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(text))?)).tagged(label))
    }
}
