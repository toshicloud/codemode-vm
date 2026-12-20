//! Oxc symbols are stable binding keys, including in captured outer environments.
use crate::bytecode::{Chunk, Constant, Function as Template, Location, Op, Test};
use crate::{ByteBudget, CompileError, VmError};
use oxc_ast::ast::*;
use oxc_semantic::{ScopeId, Scoping, SymbolFlags, SymbolId};
use oxc_span::GetSpan;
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
) -> Result<Chunk> {
    let mut c = Compiler {
        scopes,
        source,
        chunk: Chunk::default(),
        bytes: ByteBudget::default(),
        location: Location { line: 1, column: 1 },
        lines: Vec::new(),
        offset,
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
    c.enter(scope)?;
    c.statements(body)?;
    c.emit(Op::Undefined)?;
    c.emit(Op::Return)?;
    Ok(c.chunk)
}

#[derive(Clone, Copy)]
enum Target {
    Local(SymbolId),
    Member,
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

struct Compiler<'a> {
    scopes: &'a Scoping,
    source: &'a str,
    chunk: Chunk,
    bytes: ByteBudget,
    location: Location,
    lines: Vec<u32>,
    offset: usize,
    loops: Vec<ControlTarget>,
    labels: Vec<u32>,
    label_base: usize,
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
        self.bytes.push(&mut self.chunk.code, op)?;
        self.bytes.push(&mut self.chunk.locations, self.location)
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
        self.bytes.push(&mut self.chunk.pool, c)?;
        Ok(id)
    }
    fn text(&mut self, s: &str) -> Result<u32> {
        let owned = self.bytes.copy(s)?;
        self.constant(Constant::Text(owned))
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
            self.emit(Op::Read(s))
        } else {
            let name = self.text(id.name.as_str())?;
            self.emit(Op::Global(name, optional))
        }
    }
    fn enter(&mut self, scope: Option<ScopeId>) -> Result {
        self.enter_with_params(scope, None)
    }
    fn enter_with_params(
        &mut self,
        scope: Option<ScopeId>,
        params: Option<&FormalParameters<'_>>,
    ) -> Result {
        self.emit(Op::Enter)?;
        if let Some(scope) = scope {
            for id in self.scopes.iter_bindings_in(scope) {
                let flags = self.scopes.symbol_flags(id);
                if flags.can_be_referenced_by_value() {
                    self.emit(Op::Declare(
                        id,
                        flags.is_const_variable(),
                        flags.contains(SymbolFlags::FunctionScopedVariable)
                            && !params.is_some_and(|p| {
                                let span = self.scopes.symbol_span(id);
                                p.span.start <= span.start && span.end <= p.span.end
                            }),
                    ))?;
                }
            }
        }
        Ok(())
    }

    fn function(&mut self, f: &Function<'_>, named: bool) -> Result {
        let body = f
            .body
            .as_ref()
            .ok_or_else(|| self.error("function body required"))?;
        let name =
            f.id.as_ref()
                .map(|id| self.text(id.name.as_str()))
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
            (false, f.r#async, f.span),
            |c| c.statements(&body.statements),
        )
    }
    fn arrow(&mut self, f: &ArrowFunctionExpression<'_>) -> Result {
        self.closure(
            f.scope_id.get(),
            &f.params,
            None,
            None,
            (true, f.r#async, f.span),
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
        (arrow, asynchronous, span): (bool, bool, Span),
        body: impl FnOnce(&mut Self) -> Result,
    ) -> Result {
        let skip = self.jump(Op::Jump(0))?;
        let source = self
            .source
            .get(span.start as usize..span.end as usize)
            .ok_or_else(|| self.error("invalid function source"))?;
        let source = self.text(source)?;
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
        self.enter_with_params(scope, Some(params))?;
        if let Some(s) = self_id {
            self.emit(Op::Callee)?;
            self.emit(Op::Write(s, true))?;
            self.emit(Op::Pop)?;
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
        self.bytes.release(self.labels.capacity() * size_of::<u32>());
        self.loops = outer_loops;
        self.labels = outer_labels;
        self.label_base = outer_label_base;
        self.patch(skip)?;
        self.emit(Op::Closure(id))
    }
}
