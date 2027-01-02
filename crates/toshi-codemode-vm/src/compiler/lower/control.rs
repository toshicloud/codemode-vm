//! Statements, loop/switch/label targets and explicit exception regions.
use super::*;

impl Compiler<'_> {
    fn hoist_functions(&mut self, body: &[Statement<'_>]) -> Result {
        for s in body {
            if let Statement::FunctionDeclaration(f) = s
                && f.body.is_some()
            {
                self.at(f.span);
                self.function(f, false, None)?;
                let id =
                    f.id.as_ref()
                        .ok_or_else(|| self.error("missing function name"))?;
                self.write(self.symbol(id)?, Store::Init)?;
            }
        }
        Ok(())
    }
    pub(super) fn statements(&mut self, body: &[Statement<'_>]) -> Result {
        self.hoist_functions(body)?;
        for s in body {
            self.statement(s)?;
        }
        Ok(())
    }
    fn block(&mut self, b: &BlockStatement<'_>) -> Result {
        if b.body.is_empty() {
            return Ok(());
        }
        let scope = self.enter(b.scope_id.get())?;
        self.statements(&b.body)?;
        self.exit(scope)
    }
    fn declaration(&mut self, d: &VariableDeclaration<'_>) -> Result {
        if d.declare {
            return Ok(());
        }
        if matches!(
            d.kind,
            VariableDeclarationKind::Using | VariableDeclarationKind::AwaitUsing
        ) {
            return Err(self.error("using declarations are not supported"));
        }
        for item in &d.declarations {
            if let Some(init) = &item.init {
                let name = match &item.id {
                    BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
                    _ => None,
                };
                self.initializer(init, name)?;
            } else if d.kind == VariableDeclarationKind::Var {
                continue;
            } else {
                self.emit(Op::Undefined)?;
            }
            self.bind(&item.id)?;
        }
        Ok(())
    }
    fn label_matches(&self, id: u32, name: &str) -> bool {
        matches!(self.chunk.pool.get(id as usize), Some(Constant::Text(s)) if s == name)
    }
    fn has_label(&self, name: &str) -> bool {
        self.labels.iter().any(|&id| self.label_matches(id, name))
    }
    fn target_has_label(&self, target: &ControlTarget, name: &str) -> bool {
        self.labels
            .get(target.labels_start..target.labels_end)
            .is_some_and(|ids| ids.iter().any(|&id| self.label_matches(id, name)))
    }
    fn start_target(&mut self, kind: TargetKind) -> Result<u32> {
        let labels_start = self.label_base;
        let labels_end = self.labels.len();
        self.label_base = labels_end;
        self.bytes.push(
            &mut self.loops,
            ControlTarget {
                kind,
                labels_start,
                labels_end,
            },
        )?;
        self.jump(Op::Loop(0, 0))
    }
    fn end_target(&mut self, start: u32, repeat: u32) -> Result {
        let end = self.pc();
        let slot = self
            .chunk
            .code
            .get_mut(start as usize)
            .ok_or_else(|| CompileError::new("invalid control target", 1, 1, None))?;
        *slot = Op::Loop(end, repeat);
        let target = self
            .loops
            .pop()
            .ok_or_else(|| CompileError::new("control target underflow", 1, 1, None))?;
        self.labels.truncate(target.labels_start);
        self.label_base = target.labels_start;
        self.emit(Op::EndLoop)
    }
    fn target_depth(&self, label: Option<&LabelIdentifier<'_>>, is_continue: bool) -> Result<u32> {
        match label {
            Some(label) => {
                let name = label.name.as_str();
                let Some((pos, target)) = self
                    .loops
                    .iter()
                    .rev()
                    .enumerate()
                    .find(|(_, t)| self.target_has_label(t, name))
                else {
                    return Err(self.error(&format!("undefined label '{name}'")));
                };
                if is_continue && target.kind != TargetKind::Loop {
                    return Err(
                        self.error(&format!("label '{name}' does not target an enclosing loop"))
                    );
                }
                Ok(pos as u32)
            }
            None => {
                let wanted = |t: &ControlTarget| {
                    if is_continue {
                        t.kind == TargetKind::Loop
                    } else {
                        matches!(t.kind, TargetKind::Loop | TargetKind::Switch)
                    }
                };
                self.loops
                    .iter()
                    .rev()
                    .position(wanted)
                    .map(|i| i as u32)
                    .ok_or_else(|| {
                        self.error(if is_continue {
                            "continue statement outside of a loop"
                        } else {
                            "break statement outside of a loop or switch"
                        })
                    })
            }
        }
    }
    fn emit_object_keys(&mut self, rhs: &Expression<'_>) -> Result {
        // Guard null/undefined -> empty keys array; otherwise invoke global Object.keys(rhs).
        self.expr(rhs)?;
        let nullish = self.jump(Op::Guard(false, 0))?;
        self.emit(Op::Array)?;
        self.emit(Op::Swap)?;
        self.emit(Op::Append)?;
        self.emit(Op::Undefined)?;
        let obj_name = self.text("Object")?;
        self.emit(Op::Global(obj_name, false))?;
        self.string("keys")?;
        self.emit(Op::Get)?;
        self.emit(Op::Rotate)?;
        self.emit(Op::Call)?;
        let ready = self.jump(Op::Jump(0))?;
        self.patch(nullish)?;
        self.emit(Op::Pop)?;
        self.emit(Op::Array)?;
        self.patch(ready)
    }
    fn for_each_loop(
        &mut self,
        left: &ForStatementLeft<'_>,
        scope: Option<ScopeId>,
        body: &Statement<'_>,
    ) -> Result {
        let zero = self.constant(Constant::Number(0.))?;
        self.emit(Op::Constant(zero))?;
        let start = self.start_target(TargetKind::Loop)?;
        let next = self.jump(Op::Next(0))?;
        let scope = self.enter(scope)?;
        if let ForStatementLeft::VariableDeclaration(d) = left {
            let item = d
                .declarations
                .first()
                .ok_or_else(|| self.error("missing loop binding"))?;
            self.bind(&item.id)?;
        } else if let Some(target) = left.as_assignment_target() {
            self.assign_pattern(target)?;
        }
        self.statement(body)?;
        self.exit(scope)?;
        self.emit(Op::Jump(next))?;
        self.patch(next)?;
        self.end_target(start, next)?;
        self.emit(Op::Pop)?;
        self.emit(Op::Pop)
    }
    fn switch_stmt(&mut self, sw: &SwitchStatement<'_>) -> Result {
        self.expr(&sw.discriminant)?;
        let scope = self.enter(sw.scope_id.get())?;
        let start = self.start_target(TargetKind::Switch)?;
        let mut case_jumps: Vec<(usize, u32)> = Vec::new();
        let res = (|| -> Result {
            for case in &sw.cases {
                self.hoist_functions(&case.consequent)?;
            }
            let mut default_idx: Option<usize> = None;
            for (i, case) in sw.cases.iter().enumerate() {
                if let Some(test) = &case.test {
                    self.at(test.span());
                    self.emit(Op::Dup)?;
                    self.expr(test)?;
                    self.emit(Op::Binary(BinaryOperator::StrictEquality))?;
                    let j = self.jump(Op::Branch(Test::Truthy, 0))?;
                    self.bytes.push(&mut case_jumps, (i, j))?;
                } else if default_idx.is_none() {
                    default_idx = Some(i);
                } else {
                    return Err(self.error("multiple default clauses in switch"));
                }
            }
            let default_jmp = self.jump(Op::Jump(0))?;
            for (i, case) in sw.cases.iter().enumerate() {
                for &(ci, j) in &case_jumps {
                    if ci == i {
                        self.patch(j)?;
                    }
                }
                if default_idx == Some(i) {
                    self.patch(default_jmp)?;
                }
                for s in &case.consequent {
                    self.statement(s)?;
                }
            }
            if default_idx.is_none() {
                self.patch(default_jmp)?;
            }
            let end = self.pc();
            self.end_target(start, end)?;
            self.emit(Op::Pop)?;
            self.exit(scope)
        })();
        self.bytes
            .release(case_jumps.capacity() * size_of::<(usize, u32)>());
        res
    }
    fn statement(&mut self, s: &Statement<'_>) -> Result {
        self.at(s.span());
        if let Statement::LabeledStatement(l) = s {
            let name = l.label.name.as_str();
            if self.has_label(name) {
                return Err(self.error(&format!("duplicate label '{name}'")));
            }
            let id = self.text(name)?;
            self.bytes.push(&mut self.labels, id)?;
            return self.statement(&l.body);
        }
        if self.labels.len() > self.label_base
            && !matches!(
                s,
                Statement::WhileStatement(_)
                    | Statement::DoWhileStatement(_)
                    | Statement::ForStatement(_)
                    | Statement::ForOfStatement(_)
                    | Statement::ForInStatement(_)
                    | Statement::SwitchStatement(_)
            )
        {
            let start = self.start_target(TargetKind::Block)?;
            self.statement_inner(s)?;
            let end = self.pc();
            return self.end_target(start, end);
        }
        self.statement_inner(s)
    }
    fn statement_inner(&mut self, s: &Statement<'_>) -> Result {
        match s {
            Statement::VariableDeclaration(d) => self.declaration(d),
            Statement::FunctionDeclaration(_)
            | Statement::EmptyStatement(_)
            | Statement::TSInterfaceDeclaration(_)
            | Statement::TSTypeAliasDeclaration(_) => Ok(()),
            Statement::BlockStatement(b) => self.block(b),
            Statement::LabeledStatement(_) => Err(self.error("unexpected nested label")),
            Statement::BreakStatement(b) => {
                self.emit(Op::Break(self.target_depth(b.label.as_ref(), false)?))
            }
            Statement::ContinueStatement(b) => {
                self.emit(Op::Continue(self.target_depth(b.label.as_ref(), true)?))
            }
            Statement::ExpressionStatement(e) => {
                self.expr(&e.expression)?;
                self.emit(Op::Pop)
            }
            Statement::ReturnStatement(r) => {
                if let Some(e) = &r.argument {
                    self.expr(e)?
                } else {
                    self.emit(Op::Undefined)?
                }
                self.emit(Op::Return)
            }
            Statement::ThrowStatement(t) => {
                self.expr(&t.argument)?;
                self.at(t.span);
                self.emit(Op::Throw)
            }
            Statement::IfStatement(i) => {
                self.expr(&i.test)?;
                let no = self.jump(Op::Branch(Test::Falsy, 0))?;
                self.statement(&i.consequent)?;
                let done = self.jump(Op::Jump(0))?;
                self.patch(no)?;
                if let Some(s) = &i.alternate {
                    self.statement(s)?;
                }
                self.patch(done)
            }
            Statement::SwitchStatement(sw) => self.switch_stmt(sw),
            Statement::WhileStatement(w) => {
                let start = self.start_target(TargetKind::Loop)?;
                let test = self.pc();
                self.expr(&w.test)?;
                let done = self.jump(Op::Branch(Test::Falsy, 0))?;
                self.statement(&w.body)?;
                self.emit(Op::Jump(test))?;
                self.patch(done)?;
                self.end_target(start, test)
            }
            Statement::DoWhileStatement(w) => {
                let start = self.start_target(TargetKind::Loop)?;
                let body = self.pc();
                self.statement(&w.body)?;
                let test = self.pc();
                self.expr(&w.test)?;
                self.emit(Op::Branch(Test::Truthy, body))?;
                self.end_target(start, test)
            }
            Statement::ForStatement(f) => {
                let scope = self.enter(f.scope_id.get())?;
                let mut fork = false;
                let before_init = self.chunk.functions.len();
                if let Some(init) = &f.init {
                    if let ForStatementInit::VariableDeclaration(d) = init {
                        self.declaration(d)?;
                        fork = scope.captured && d.kind == VariableDeclarationKind::Let;
                    } else if let Some(e) = init.as_expression() {
                        self.expr(e)?;
                        self.emit(Op::Pop)?;
                    }
                }
                // Only a closure created during initialization can observe
                // the binding before the first per-iteration environment.
                if fork && self.chunk.functions.len() != before_init {
                    self.emit(Op::Fork(false))?;
                }
                let start = self.start_target(TargetKind::Loop)?;
                let test = self.pc();
                let done = if let Some(e) = &f.test {
                    self.expr(e)?;
                    Some(self.jump(Op::Branch(Test::Falsy, 0))?)
                } else {
                    None
                };
                self.statement(&f.body)?;
                let update = self.pc();
                if fork {
                    self.emit(Op::Fork(true))?;
                }
                if let Some(e) = &f.update {
                    self.expr(e)?;
                    self.emit(Op::Pop)?;
                }
                self.emit(Op::Jump(test))?;
                if let Some(pos) = done {
                    self.patch(pos)?;
                }
                self.end_target(start, update)?;
                self.exit(scope)
            }
            Statement::ForOfStatement(f) => {
                // The RHS sees TDZ bindings distinct from every iteration.
                let scope = self.enter(f.scope_id.get())?;
                self.expr(&f.right)?;
                self.exit(scope)?;
                self.emit(Op::Iterable)?;
                self.for_each_loop(&f.left, f.scope_id.get(), &f.body)
            }
            Statement::ForInStatement(f) => {
                let scope = self.enter(f.scope_id.get())?;
                self.emit_object_keys(&f.right)?;
                self.exit(scope)?;
                self.for_each_loop(&f.left, f.scope_id.get(), &f.body)
            }
            Statement::TryStatement(t) => {
                let finally = t
                    .finalizer
                    .as_ref()
                    .map(|_| self.jump(Op::Finally(0)))
                    .transpose()?;
                let catch = t
                    .handler
                    .as_ref()
                    .map(|_| self.jump(Op::Catch(0)))
                    .transpose()?;
                self.block(&t.block)?;
                if let (Some(pos), Some(h)) = (catch, &t.handler) {
                    self.emit(Op::Leave)?;
                    let skip = self.jump(Op::Jump(0))?;
                    self.patch(pos)?;
                    let scope = self.enter(h.scope_id.get())?;
                    if let Some(param) = &h.param {
                        self.bind(&param.pattern)?;
                    } else {
                        self.emit(Op::Pop)?;
                    }
                    self.block(&h.body)?;
                    self.exit(scope)?;
                    self.patch(skip)?;
                }
                if let (Some(pos), Some(b)) = (finally, &t.finalizer) {
                    let resume = self.jump(Op::RunFinally(0))?;
                    self.patch(pos)?;
                    self.block(b)?;
                    self.emit(Op::Resume)?;
                    self.patch(resume)?;
                }
                Ok(())
            }
            _ => Err(self.error("statement outside the synchronous subset")),
        }
    }
}
