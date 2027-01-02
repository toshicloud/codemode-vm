//! Resolve Oxc symbols to frame slots or lexical environment addresses.
use crate::bytecode::{Chunk, Constant, Function as Template, Location, Op, Store, Test};
use crate::{ByteBudget, CompileError, VmError};
use oxc_ast::ast::*;
use oxc_semantic::{ScopeId, Scoping, SymbolFlags, SymbolId};
use oxc_span::GetSpan;
use std::collections::HashMap;
mod control;
mod expressions;
mod patterns;
type Result<T = ()> = std::result::Result<T, VmError>;

pub(super) fn compile(
    scopes: &Scoping,
    scope: Option<ScopeId>,
    body: &[Statement<'_>],
    source: &str,
    offset: usize,
    max_heap_bytes: usize,
) -> Result<Chunk> {
    let mut c = Compiler {
        scopes,
        source,
        chunk: Chunk::default(),
        text_pool: HashMap::new(),
        num_pool: HashMap::new(),
        bytes: ByteBudget::new(max_heap_bytes),
        location: Location { line: 1, column: 1 },
        lines: Vec::new(),
        offset,
        bindings: Vec::new(),
        locals: Locals::default(),
        env_depth: 0,
        loops: Vec::new(),
        labels: Vec::new(),
        label_base: 0,
    };
    c.bytes.push(&mut c.lines, 0)?;
    for (i, b) in source.bytes().enumerate() {
        if b == b'\n' {
            c.bytes.push(&mut c.lines, i as u32 + 1)?;
        }
    }
    c.bytes.grow_vec(&mut c.bindings, scopes.symbols_len())?;
    c.bindings.resize(scopes.symbols_len(), Binding::Missing);
    c.emit(Op::Enter)?;
    c.declare(scope, None)?;
    c.statements(body)?;
    c.emit(Op::Undefined)?;
    c.emit(Op::Return)?;
    c.chunk.locals = c.locals.peak;
    fuse_locals(&mut c.chunk);
    Ok(c.chunk)
}

// Patch only GetLocal, never remove an instruction: jumps, source positions,
// saved PCs and allocation accounting all continue to use the original code.
fn fuse_locals(chunk: &mut Chunk) {
    use BinaryOperator::LessThan;
    use Op::*;
    for pc in 0..chunk.code.len() {
        let [GetLocal(slot), tail @ ..] = &chunk.code[pc..] else {
            continue;
        };
        let slot = *slot;
        chunk.code[pc] = match tail {
            [
                GetLocal(rhs),
                Binary(BinaryOperator::Addition),
                SetLocal(dest, Store::Assign),
                Pop,
                ..,
            ] if *dest == slot => AddLocals(slot, *rhs),
            [GetLocal(rhs), Binary(LessThan), Branch(Test::Falsy, to), ..] => {
                LessLocalJump(slot, *rhs, *to)
            }
            [Constant(i), Binary(LessThan), Branch(Test::Falsy, to), ..]
                if matches!(
                    chunk.pool[*i as usize],
                    crate::bytecode::Constant::Number(_)
                ) =>
            {
                LessLocalConstJump(slot, *i, *to)
            }
            [GetProp(site), ..] => GetPropLocal(slot, *site),
            _ => local_update(slot, tail, &chunk.pool).unwrap_or(GetLocal(slot)),
        };
    }
    // Prefer a fused property or update on the RHS over a simple pair.
    for pc in 1..chunk.code.len() {
        if let (GetLocal(a), GetLocal(b)) = (chunk.code[pc - 1], chunk.code[pc]) {
            chunk.code[pc - 1] = GetLocal2(a, b);
        }
    }
}

fn local_update(slot: u16, tail: &[Op], pool: &[Constant]) -> Option<Op> {
    use crate::bytecode::Update;
    use Op::*;
    use UnaryOperator::UnaryPlus;
    let (form, tail) = match tail {
        [Unary(UnaryPlus), Dup, rest @ ..] => (Update::Postfix, rest),
        [Unary(UnaryPlus), rest @ ..] => (Update::Prefix, rest),
        _ => (Update::Compound, tail),
    };
    let [
        Constant(i),
        Binary(op),
        SetLocal(dest, Store::Assign),
        rest @ ..,
    ] = tail
    else {
        return None;
    };
    let crate::bytecode::Constant::Number(n) = pool[*i as usize] else {
        return None;
    };
    if *dest != slot || n <= 0. || f64::from(n as i8) != n {
        return None;
    }
    let delta = match op {
        BinaryOperator::Addition => n as i8,
        BinaryOperator::Subtraction => -(n as i8),
        _ => return None,
    };
    let rest = if matches!(form, Update::Postfix) {
        let [Pop, tail @ ..] = rest else { return None };
        tail
    } else {
        rest
    };
    Some(AddLocalI8(slot, delta, form, matches!(rest, [Pop, ..])))
}

#[derive(Clone, Copy)]
enum Target {
    Local(SymbolId),
    Member,
    Prop(crate::bytecode::PropSite),
    Missing,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    Loop,
    Switch,
    Block,
}

#[derive(Clone, Copy)]
struct ControlTarget {
    kind: TargetKind,
    labels_start: usize,
    labels_end: usize,
}

#[derive(Clone, Copy)]
enum Binding {
    Missing,
    Local(u16),
    Captured { depth: u16, slot: u16 },
}

#[derive(Default)]
struct Locals {
    next: u16,
    peak: u16,
}

struct Scope {
    start: u16,
    captured: bool,
}

struct Compiler<'a> {
    bindings: Vec<Binding>,
    locals: Locals,
    env_depth: u16,
    scopes: &'a Scoping,
    source: &'a str,
    chunk: Chunk,
    text_pool: HashMap<String, u32>,
    num_pool: HashMap<u64, u32>,
    bytes: ByteBudget,
    location: Location,
    lines: Vec<u32>,
    offset: usize,
    loops: Vec<ControlTarget>,
    labels: Vec<u32>,
    label_base: usize,
}

// Reserve the next table before adding a key. Account for the control byte
// per slot and the empty buckets required by the table's load factor.
fn reserve_key<K: Eq + std::hash::Hash>(
    pool: &mut HashMap<K, u32>,
    bytes: &mut ByteBudget,
) -> Result {
    if pool.len() == pool.capacity() {
        let slots = (pool.len() + 1).next_power_of_two().max(4);
        let requested = slots * (size_of::<(K, u32)>() + 1) + 16;
        bytes.try_alloc(requested)?;
        pool.try_reserve(1).map_err(|_| VmError::OutOfMemory {
            used: bytes.used(),
            limit: bytes.limit(),
            requested,
        })?;
    }
    Ok(())
}

impl Compiler<'_> {
    fn at(&mut self, span: Span) {
        let n = self.lines.partition_point(|&b| b <= span.start);
        let start = self
            .lines
            .get(n.saturating_sub(1))
            .copied()
            .unwrap_or_default();
        self.location = Location {
            line: n.saturating_sub(self.offset).max(1) as u32,
            column: span.start.saturating_sub(start) + 1,
        };
    }
    fn error(&self, msg: &str) -> VmError {
        CompileError::new(
            msg,
            self.location.line as usize,
            self.location.column as usize,
            None,
        )
        .into()
    }
    fn pc(&self) -> u32 {
        self.chunk.code.len() as u32
    }
    fn emit(&mut self, op: Op) -> Result {
        if self
            .chunk
            .locations
            .last()
            .is_none_or(|&(_, loc)| loc != self.location)
        {
            let start = self.pc();
            self.bytes
                .push(&mut self.chunk.locations, (start, self.location))?;
        }
        self.bytes.push(&mut self.chunk.code, op)
    }
    fn jump(&mut self, op: Op) -> Result<u32> {
        let pos = self.pc();
        self.emit(op)?;
        Ok(pos)
    }
    fn patch(&mut self, pos: u32) -> Result {
        let end = self.pc();
        let Some(op) = self.chunk.code.get_mut(pos as usize) else {
            return Err(self.error("invalid branch"));
        };
        match op {
            Op::Branch(_, to)
            | Op::Guard(_, to)
            | Op::Jump(to)
            | Op::Catch(to)
            | Op::Finally(to)
            | Op::RunFinally(to)
            | Op::Next(to) => *to = end,
            _ => return Err(self.error("invalid branch target")),
        }
        Ok(())
    }
    fn constant(&mut self, c: Constant) -> Result<u32> {
        let id = self.chunk.pool.len() as u32;
        if let Constant::Number(n) = c {
            if let Some(&known) = self.num_pool.get(&n.to_bits()) {
                return Ok(known);
            }
            reserve_key(&mut self.num_pool, &mut self.bytes)?;
            self.num_pool.insert(n.to_bits(), id);
        }
        self.bytes.push(&mut self.chunk.pool, c)?;
        Ok(id)
    }
    fn text(&mut self, s: &str) -> Result<u32> {
        if let Some(&known) = self.text_pool.get(s) {
            return Ok(known);
        }
        reserve_key(&mut self.text_pool, &mut self.bytes)?;
        let owned = self.bytes.copy(s)?;
        let id = self.constant(Constant::Text(owned))?;
        self.text_pool.insert(self.bytes.copy(s)?, id);
        Ok(id)
    }
    fn prop_site(&mut self, key: u32) -> Result<crate::bytecode::PropSite> {
        let ic = self.chunk.prop_sites;
        self.chunk.prop_sites = ic
            .checked_add(1)
            .ok_or_else(|| self.error("too many property sites"))?;
        Ok(crate::bytecode::PropSite { key, ic })
    }
    fn string(&mut self, s: &str) -> Result {
        let id = self.text(s)?;
        self.emit(Op::Constant(id))
    }
    fn symbol(&self, id: &BindingIdentifier<'_>) -> Result<SymbolId> {
        id.symbol_id
            .get()
            .ok_or_else(|| self.error("unresolved binding"))
    }
    fn reference(&self, id: &IdentifierReference<'_>) -> Option<SymbolId> {
        self.scopes
            .get_reference(id.reference_id.get()?)
            .symbol_id()
    }
    fn read(&mut self, id: &IdentifierReference<'_>, optional: bool) -> Result {
        if let Some(s) = self.reference(id) {
            self.emit(match self.bindings[s.index()] {
                Binding::Local(slot) => Op::GetLocal(slot),
                Binding::Captured { depth, slot } => Op::Read(self.env_depth - depth, slot),
                Binding::Missing => Op::MissingBinding,
            })
        } else {
            let name = self.text(id.name.as_str())?;
            self.emit(Op::Global(name, optional))
        }
    }
    fn write(&mut self, id: SymbolId, store: Store) -> Result {
        self.emit(match self.bindings[id.index()] {
            Binding::Local(slot) => Op::SetLocal(slot, store),
            Binding::Captured { depth, slot } => Op::Write(self.env_depth - depth, slot, store),
            Binding::Missing => Op::MissingBinding,
        })
    }

    // Indirect eval runs in a fresh frame; persisted helpers are compiled
    // independently. Only resolved references can cross a lexical boundary.
    fn captured(&self, id: SymbolId, scope: ScopeId) -> bool {
        self.scopes.get_resolved_references(id).any(|reference| {
            self.scopes
                .scope_ancestors(reference.scope_id())
                .take_while(|&s| s != scope)
                .any(|s| self.scopes.scope_flags(s).is_function())
        })
    }

    fn declare(
        &mut self,
        scope: Option<ScopeId>,
        params: Option<&FormalParameters<'_>>,
    ) -> Result<Scope> {
        let start = self.locals.next;
        let mut captures = 0u16;
        let mut capture_pc = 0;
        if let Some(scope) = scope {
            for id in self.scopes.iter_bindings_in(scope) {
                let flags = self.scopes.symbol_flags(id);
                if !flags.can_be_referenced_by_value() {
                    continue;
                }
                let initialized = flags.contains(SymbolFlags::FunctionScopedVariable)
                    && !params.is_some_and(|p| {
                        let span = self.scopes.symbol_span(id);
                        p.span.start <= span.start && span.end <= p.span.end
                    });
                let binding = if self.captured(id, scope) {
                    if captures == 0 {
                        capture_pc = self.chunk.code.len();
                        self.emit(Op::Capture(false))?;
                        self.env_depth += 1;
                    }
                    self.emit(Op::Declare(initialized))?;
                    let slot = captures;
                    captures = captures
                        .checked_add(1)
                        .ok_or_else(|| self.error("too many captured bindings"))?;
                    Binding::Captured {
                        depth: self.env_depth,
                        slot,
                    }
                } else {
                    let slot = self.locals.next;
                    self.locals.next = slot
                        .checked_add(1)
                        .ok_or_else(|| self.error("too many local bindings"))?;
                    if initialized {
                        self.emit(Op::InitVar(slot))?;
                    }
                    Binding::Local(slot)
                };
                self.bindings[id.index()] = binding;
            }
        }
        if captures == 1 {
            self.chunk.code[capture_pc] = Op::Capture(true);
        }
        self.locals.peak = self.locals.peak.max(self.locals.next);
        Ok(Scope {
            start,
            captured: captures != 0,
        })
    }

    fn enter(&mut self, scope: Option<ScopeId>) -> Result<Scope> {
        let scope = self.declare(scope, None)?;
        // A continue, break or throw can bypass the previous block's exit.
        self.clear_block(&scope)?;
        Ok(scope)
    }

    fn clear_block(&mut self, scope: &Scope) -> Result {
        let count = self.locals.next - scope.start;
        if count != 0 {
            self.emit(Op::ClearLocals(scope.start, count))?;
        }
        Ok(())
    }

    fn exit(&mut self, scope: Scope) -> Result {
        self.clear_block(&scope)?;
        self.locals.next = scope.start;
        if scope.captured {
            self.env_depth -= 1;
            self.emit(Op::Exit)?;
        }
        Ok(())
    }

    fn key_name<'a>(key: &'a PropertyKey<'_>) -> Option<&'a str> {
        match key {
            PropertyKey::StaticIdentifier(k) => Some(k.name.as_str()),
            PropertyKey::StaticStringLiteral(k) => k.value.as_str(),
            PropertyKey::StringLiteral(k) => k.value.as_str(),
            _ => None,
        }
    }

    fn function(&mut self, f: &Function<'_>, named: bool, inferred: Option<&str>) -> Result {
        let body = f
            .body
            .as_ref()
            .ok_or_else(|| self.error("function body required"))?;
        let name =
            f.id.as_ref()
                .map(|id| id.name.as_str())
                .or(inferred)
                .map(|name| self.text(name))
                .transpose()?;
        let self_id = if named {
            f.id.as_ref().map(|id| self.symbol(id)).transpose()?
        } else {
            None
        };
        self.closure(
            f.scope_id.get(),
            &f.params,
            name,
            self_id,
            (false, f.r#async, f.span, !named && f.id.is_none()),
            |c| c.statements(&body.statements),
        )
    }
    fn arrow(&mut self, f: &ArrowFunctionExpression<'_>, inferred: Option<&str>) -> Result {
        let name = inferred.map(|name| self.text(name)).transpose()?;
        self.closure(
            f.scope_id.get(),
            &f.params,
            name,
            None,
            (true, f.r#async, f.span, false),
            |c| match &f.body {
                ArrowFunctionBody::FunctionBody(b) => c.statements(&b.statements),
                other => {
                    c.expr(
                        other
                            .as_expression()
                            .ok_or_else(|| c.error("invalid arrow body"))?,
                    )?;
                    c.emit(Op::Return)
                }
            },
        )
    }
    fn closure(
        &mut self,
        scope: Option<ScopeId>,
        params: &FormalParameters<'_>,
        name: Option<u32>,
        self_id: Option<SymbolId>,
        (arrow, asynchronous, span, method): (bool, bool, Span, bool),
        body: impl FnOnce(&mut Self) -> Result,
    ) -> Result {
        let skip = self.jump(Op::Jump(0))?;
        let source = self
            .source
            .get(span.start as usize..span.end as usize)
            .ok_or_else(|| self.error("invalid function source"))?;
        // Method spans do not contain a standalone function expression.
        // Persist the parameter list and body rather than the property key.
        let source = if method {
            let tail = self
                .source
                .get(params.span.start as usize..span.end as usize)
                .ok_or_else(|| self.error("invalid method source"))?;
            let prefix = if asynchronous {
                "async function"
            } else {
                "function"
            };
            let mut text = String::new();
            self.bytes
                .grow_string(&mut text, prefix.len() + tail.len())?;
            text.push_str(prefix);
            text.push_str(tail);
            self.constant(Constant::Text(text))?
        } else {
            self.text(source)?
        };
        let template = Template {
            source,
            entry: self.pc(),
            arrow,
            asynchronous,
            name,
        };
        let id = self.chunk.functions.len() as u32;
        self.bytes.push(&mut self.chunk.functions, template)?;
        let outer_loops = std::mem::take(&mut self.loops);
        let outer_labels = std::mem::take(&mut self.labels);
        let outer_label_base = std::mem::take(&mut self.label_base);
        let outer_locals = std::mem::take(&mut self.locals);
        let outer_depth = self.env_depth;
        let entry = self.jump(Op::Locals(0))?;
        self.declare(scope, Some(params))?;
        if let Some(s) = self_id {
            self.emit(Op::Callee)?;
            self.write(s, Store::Init)?;
        }
        for (i, p) in params.items.iter().enumerate() {
            self.emit(Op::Argument(i as u32))?;
            self.default_value(p.initializer.as_deref())?;
            self.bind(&p.pattern)?;
        }
        if let Some(p) = &params.rest {
            self.emit(Op::Rest(params.items.len() as u32))?;
            self.bind(&p.rest.argument)?;
        }
        body(self)?;
        self.emit(Op::Undefined)?;
        self.emit(Op::Return)?;
        self.bytes
            .release(self.loops.capacity() * size_of::<ControlTarget>());
        self.bytes
            .release(self.labels.capacity() * size_of::<u32>());
        self.chunk.code[entry as usize] = Op::Locals(self.locals.peak);
        self.locals = outer_locals;
        self.env_depth = outer_depth;
        self.loops = outer_loops;
        self.labels = outer_labels;
        self.label_base = outer_label_base;
        self.patch(skip)?;
        self.emit(Op::Closure(id))
    }
}
