//! Expression lowering, including short-circuit evaluation and method receivers.
use super::*;

fn short_circuit(op: LogicalOperator) -> Test {
    match op {
        LogicalOperator::Or => Test::Truthy,
        LogicalOperator::And => Test::Falsy,
        LogicalOperator::Coalesce => Test::Present,
    }
}

impl Compiler<'_> {
    fn object_literal(properties: &[ObjectPropertyKind<'_>]) -> Op {
        // Bound duplicate detection without allocating a set for small literals.
        let mut keys = [""; 64];
        let mut count = 0;
        for item in properties {
            let key = match item {
                ObjectPropertyKind::ObjectProperty(p) => &p.key,
                ObjectPropertyKind::MethodProperty(p) => &p.key,
                ObjectPropertyKind::SpreadProperty(_) => return Op::Object,
            };
            let Some(name) = Self::static_key(key) else {
                return Op::Object;
            };
            if name != "__proto__" && !keys[..count].contains(&name) {
                keys[count] = name;
                count += 1;
                if count == keys.len() {
                    break;
                }
            }
        }
        if count == 0 {
            Op::Object
        } else {
            Op::ObjectCap(count as u16)
        }
    }

    pub(super) fn expr(&mut self, e: &Expression<'_>) -> Result {
        self.initializer(e, None)
    }

    // Only the initializer itself gets the inferred name, not nested closures.
    pub(super) fn initializer(&mut self, e: &Expression<'_>, name: Option<&str>) -> Result {
        self.at(e.span());
        let e = e.get_inner_expression();
        match e {
            Expression::BooleanLiteral(b) => self.emit(Op::Boolean(b.value)),
            Expression::NullLiteral(_) => self.emit(Op::Null),
            Expression::NumericLiteral(n) => {
                let id = self.constant(Constant::Number(n.value))?;
                self.emit(Op::Constant(id))
            }
            Expression::StringLiteral(s) => self.string(
                s.value
                    .as_str()
                    .ok_or_else(|| self.error("unpaired surrogate"))?,
            ),
            Expression::Identifier(id) => self.read(id, false),
            Expression::ThisExpression(_) => self.emit(Op::This),
            Expression::FunctionExpression(f) => self.function(f, true, name),
            Expression::ArrowFunctionExpression(f) => self.arrow(f, name),
            Expression::UnaryExpression(u) => {
                if u.operator == UnaryOperator::Delete {
                    return self.delete(&u.argument, u.span);
                }
                if u.operator == UnaryOperator::Typeof
                    && let Expression::Identifier(id) = u.argument.get_inner_expression()
                {
                    self.read(id, true)?;
                } else {
                    self.expr(&u.argument)?;
                }
                self.emit(Op::Unary(u.operator))
            }
            Expression::BinaryExpression(b) => {
                self.expr(&b.left)?;
                self.expr(&b.right)?;
                self.at(b.span);
                self.emit(Op::Binary(b.operator))
            }
            Expression::LogicalExpression(l) => {
                self.expr(&l.left)?;
                self.emit(Op::Dup)?;
                let end = self.jump(Op::Branch(short_circuit(l.operator), 0))?;
                self.emit(Op::Pop)?;
                self.expr(&l.right)?;
                self.patch(end)
            }
            Expression::ConditionalExpression(c) => {
                self.expr(&c.test)?;
                let no = self.jump(Op::Branch(Test::Falsy, 0))?;
                self.expr(&c.consequent)?;
                let done = self.jump(Op::Jump(0))?;
                self.patch(no)?;
                self.expr(&c.alternate)?;
                self.patch(done)
            }
            Expression::SequenceExpression(s) => {
                for (i, e) in s.expressions.iter().enumerate() {
                    if i > 0 {
                        self.emit(Op::Pop)?;
                    }
                    self.expr(e)?;
                }
                Ok(())
            }
            Expression::TemplateLiteral(t) => {
                for (i, q) in t.quasis.iter().enumerate() {
                    if i > 0 {
                        self.expr(
                            t.expressions
                                .get(i - 1)
                                .ok_or_else(|| self.error("missing substitution"))?,
                        )?;
                        self.emit(Op::Stringify)?;
                        self.emit(Op::Binary(BinaryOperator::Addition))?;
                    }
                    self.string(
                        q.value
                            .cooked
                            .and_then(|s| s.as_str())
                            .ok_or_else(|| self.error("invalid template literal"))?,
                    )?;
                    if i > 0 {
                        self.emit(Op::Binary(BinaryOperator::Addition))?;
                    }
                }
                Ok(())
            }
            Expression::ArrayExpression(a) => {
                self.emit(Op::Array)?;
                for item in &a.elements {
                    match item {
                        ArrayExpressionElement::SpreadElement(s) => {
                            self.expr(&s.argument)?;
                            self.emit(Op::Spread)?;
                        }
                        ArrayExpressionElement::Elision(_) => {
                            self.emit(Op::Hole)?;
                            self.emit(Op::Append)?;
                        }
                        other => {
                            self.expr(
                                other
                                    .as_expression()
                                    .ok_or_else(|| self.error("invalid array item"))?,
                            )?;
                            self.emit(Op::Append)?;
                        }
                    }
                }
                Ok(())
            }
            Expression::ObjectExpression(o) => {
                self.emit(Self::object_literal(&o.properties))?;
                for item in &o.properties {
                    match item {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            let define = self.definition(&p.key)?;
                            self.initializer(&p.value, Self::key_name(&p.key))?;
                            self.emit(define)?;
                        }
                        ObjectPropertyKind::MethodProperty(p)
                            if p.kind == ObjectMethodKind::Method =>
                        {
                            let define = self.definition(&p.key)?;
                            self.function(&p.value, false, Self::key_name(&p.key))?;
                            self.emit(define)?;
                        }
                        ObjectPropertyKind::MethodProperty(_) => {
                            return Err(self.error("accessor properties are not supported"));
                        }
                        ObjectPropertyKind::SpreadProperty(p) => {
                            self.expr(&p.argument)?;
                            self.emit(Op::Merge)?;
                        }
                    }
                }
                Ok(())
            }
            Expression::UpdateExpression(u) => {
                let target = self.target(&u.argument, true)?;
                self.emit(Op::Unary(UnaryOperator::UnaryPlus))?;
                if !u.prefix {
                    self.emit(match target {
                        Target::Member => Op::SaveOld,
                        Target::Prop(_) => Op::SaveOldProp,
                        _ => Op::Dup,
                    })?;
                }
                let one = self.constant(Constant::Number(1.))?;
                self.emit(Op::Constant(one))?;
                self.emit(Op::Binary(if u.operator == UpdateOperator::Increment {
                    BinaryOperator::Addition
                } else {
                    BinaryOperator::Subtraction
                }))?;
                self.store(target)?;
                if !u.prefix {
                    self.emit(Op::Pop)?;
                }
                Ok(())
            }
            Expression::AssignmentExpression(a) => self.assignment(a),
            Expression::NewExpression(n) => {
                if !matches!(&n.callee,Expression::Identifier(id) if matches!(id.name.as_str(),"Error"|"TypeError"|"RangeError"|"ReferenceError"|"SyntaxError"|"ToolError"|"Map"|"Set"|"RegExp"|"Array"|"Date"|"URL"|"URLSearchParams"|"Uint8Array"|"Promise"|"TextEncoder"|"TextDecoder"|"AggregateError"|"URIError"))
                {
                    let name = match &n.callee {
                        Expression::Identifier(id) => Some(self.text(id.name.as_str())?),
                        _ => None,
                    };
                    return self.emit(Op::Constructor(name));
                }
                self.emit(Op::Undefined)?;
                self.expr(&n.callee)?;
                let argc = self.arguments(&n.arguments)?;
                self.emit(argc.map_or(Op::Construct, Op::ConstructN))
            }
            Expression::CallExpression(_)
            | Expression::ChainExpression(_)
            | Expression::StaticMemberExpression(_)
            | Expression::ComputedMemberExpression(_) => {
                let mut guards = Vec::new();
                self.chain(e, &mut guards)?;
                self.patch_guards(guards)
            }
            Expression::AwaitExpression(a) => {
                self.expr(&a.argument)?;
                self.at(a.span);
                self.emit(Op::Await)
            }
            Expression::TaggedTemplateExpression(t) => self.tagged_template(t),
            Expression::RegExpLiteral(re) => {
                let raw = re
                    .raw
                    .ok_or_else(|| self.error("missing regular expression source"))?;
                let (pattern, flags) = raw
                    .as_str()
                    .strip_prefix('/')
                    .and_then(|s| s.rsplit_once('/'))
                    .ok_or_else(|| self.error("invalid regular expression"))?;
                self.emit(Op::Undefined)?;
                let id = self.text("RegExp")?;
                self.emit(Op::Global(id, false))?;
                self.string(pattern)?;
                self.string(flags)?;
                self.emit(Op::ConstructN(2))
            }
            _ => Err(self.error("expression outside the synchronous subset")),
        }
    }
    fn delete(&mut self, argument: &Expression<'_>, span: Span) -> Result {
        let arg = argument.get_inner_expression();
        if let Some(m) = arg.as_member_expression() {
            self.expr(m.object())?;
            self.member_key(m)?;
            self.at(span);
            return self.emit(Op::Delete);
        }
        if let Expression::ChainExpression(c) = arg
            && let Some(m) = c.expression.as_member_expression()
        {
            let mut guards = Vec::new();
            self.chain(m.object(), &mut guards)?;
            if m.optional() {
                self.guard(&mut guards, false)?;
            }
            self.member_key(m)?;
            self.at(span);
            self.emit(Op::Delete)?;
            let done = self.jump(Op::Jump(0))?;
            for &pos in &guards {
                self.patch(pos)?;
            }
            self.bytes.release(guards.capacity() * size_of::<u32>());
            self.emit(Op::Pop)?;
            self.emit(Op::Boolean(true))?;
            return self.patch(done);
        }
        if matches!(arg, Expression::Identifier(_)) {
            return Err(self.error("delete of an unqualified identifier in strict mode"));
        }
        self.expr(arg)?;
        self.emit(Op::Pop)?;
        self.emit(Op::Boolean(true))
    }
    fn tagged_template(&mut self, t: &TaggedTemplateExpression<'_>) -> Result {
        if let Some(m) = t.tag.get_inner_expression().as_member_expression() {
            let mut guards = Vec::new();
            self.member(m, &mut guards, true)?;
            for &pos in &guards {
                self.patch(pos)?;
            }
            self.bytes.release(guards.capacity() * size_of::<u32>());
        } else {
            self.expr(&t.tag)?;
            self.emit(Op::Undefined)?;
            self.emit(Op::Swap)?;
        }
        self.emit(Op::Array)?;
        self.emit(Op::Array)?;
        for q in &t.quasi.quasis {
            match q.value.cooked {
                Some(cooked) => {
                    let s = cooked
                        .as_str()
                        .ok_or_else(|| self.error("unpaired surrogate"))?;
                    self.string(s)?;
                }
                None => self.emit(Op::Undefined)?,
            }
            self.emit(Op::Append)?;
        }
        self.emit(Op::Array)?;
        for q in &t.quasi.quasis {
            self.string(q.value.raw.as_str())?;
            self.emit(Op::Append)?;
        }
        self.emit(Op::TemplateRaw)?;
        self.emit(Op::Append)?;
        for e in &t.quasi.expressions {
            self.expr(e)?;
            self.emit(Op::Append)?;
        }
        self.at(t.span);
        self.emit(Op::Call)
    }
    fn assignment(&mut self, a: &AssignmentExpression<'_>) -> Result {
        let Some(t) = a.left.as_simple_assignment_target() else {
            self.expr(&a.right)?;
            self.emit(Op::Dup)?;
            return self.assign_pattern(&a.left);
        };
        let target = self.target(t, !a.operator.is_assign())?;
        let name = match t {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => Some(id.name.as_str()),
            SimpleAssignmentTarget::StaticMemberExpression(m) => Some(m.property.name.as_str()),
            SimpleAssignmentTarget::ComputedMemberExpression(m) => {
                match m.expression.get_inner_expression() {
                    Expression::StringLiteral(k) => k.value.as_str(),
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(op) = a.operator.to_logical_operator() {
            self.emit(Op::Dup)?;
            let skip = self.jump(Op::Branch(short_circuit(op), 0))?;
            self.emit(Op::Pop)?;
            self.initializer(&a.right, name)?;
            self.store(target)?;
            let end = self.jump(Op::Jump(0))?;
            self.patch(skip)?;
            if matches!(target, Target::Member) {
                self.emit(Op::DropPair)?;
            } else if matches!(target, Target::Prop(_)) {
                self.emit(Op::Swap)?;
                self.emit(Op::Pop)?;
            }
            self.patch(end)
        } else {
            self.initializer(&a.right, name)?;
            if let Some(op) = a.operator.to_binary_operator() {
                self.emit(Op::Binary(op))?;
            }
            self.store(target)
        }
    }
    fn arguments(&mut self, args: &[Argument<'_>]) -> Result<Option<u16>> {
        let argc = u16::try_from(args.len())
            .ok()
            .filter(|_| !args.iter().any(|a| matches!(a, Argument::SpreadElement(_))));
        if argc.is_none() {
            self.emit(Op::Array)?;
        }
        for a in args {
            if let Argument::SpreadElement(s) = a {
                self.expr(&s.argument)?;
                self.emit(Op::Spread)?;
            } else {
                self.expr(
                    a.as_expression()
                        .ok_or_else(|| self.error("invalid argument"))?,
                )?;
                if argc.is_none() {
                    self.emit(Op::Append)?;
                }
            }
        }
        Ok(argc)
    }
    fn static_key<'a>(key: &'a PropertyKey<'_>) -> Option<&'a str> {
        match key {
            PropertyKey::StaticIdentifier(_) | PropertyKey::StaticStringLiteral(_) => {
                Self::key_name(key)
            }
            _ => None,
        }
    }
    fn definition(&mut self, key: &PropertyKey<'_>) -> Result<Op> {
        if let Some(name) = Self::static_key(key) {
            let key = self.text(name)?;
            return Ok(Op::DefineProp(self.prop_site(key)?));
        }
        self.key(key)?;
        Ok(Op::Define)
    }
    pub(super) fn member_key(&mut self, m: &MemberExpression<'_>) -> Result {
        match m {
            MemberExpression::StaticMemberExpression(m) => self.string(m.property.name.as_str()),
            MemberExpression::ComputedMemberExpression(m) => self.expr(&m.expression),
            _ => Err(self.error("private fields are not supported")),
        }
    }
    fn guard(&mut self, guards: &mut Vec<u32>, receiver: bool) -> Result {
        let pc = self.jump(Op::Guard(receiver, 0))?;
        self.bytes.push(guards, pc)
    }
    fn patch_guards(&mut self, guards: Vec<u32>) -> Result {
        for &pos in &guards {
            self.patch(pos)?;
        }
        self.bytes.release(guards.capacity() * size_of::<u32>());
        Ok(())
    }
    fn member(&mut self, m: &MemberExpression<'_>, guards: &mut Vec<u32>, method: bool) -> Result {
        self.chain(m.object(), guards)?;
        if m.optional() {
            self.guard(guards, false)?;
        }
        if let MemberExpression::StaticMemberExpression(member) = m {
            let key = self.text(member.property.name.as_str())?;
            let site = self.prop_site(key)?;
            self.at(m.span());
            return self.emit(if method {
                Op::GetMethodProp(site)
            } else {
                Op::GetProp(site)
            });
        }
        self.member_key(m)?;
        self.at(m.span());
        self.emit(if method { Op::GetMethod } else { Op::Get })
    }
    fn call(&mut self, c: &CallExpression<'_>, guards: &mut Vec<u32>) -> Result {
        let callee = c.callee.get_inner_expression();
        if let Some(m) = callee.as_member_expression() {
            self.member(m, guards, true)?;
        } else if let Expression::ChainExpression(chain) = callee
            && let Some(m) = match &chain.expression {
                ChainElement::TSNonNullExpression(n) => {
                    n.expression.get_inner_expression().as_member_expression()
                }
                other => other.as_member_expression(),
            }
        {
            // Parentheses end the inner chain, not the method reference.
            // GetMethod leaves a pair; either kind of Guard leaves one undefined.
            let mut inner = Vec::new();
            self.member(m, &mut inner, true)?;
            let found = self.jump(Op::Jump(0))?;
            self.patch_guards(inner)?;
            self.emit(Op::Undefined)?;
            self.patch(found)?;
        } else {
            self.chain(&c.callee, guards)?;
            self.emit(Op::Undefined)?;
            self.emit(Op::Swap)?;
        }
        if c.optional {
            self.guard(guards, true)?;
        }
        let argc = self.arguments(&c.arguments)?;
        self.at(c.span);
        self.emit(argc.map_or(Op::Call, Op::CallN))
    }
    fn chain(&mut self, e: &Expression<'_>, guards: &mut Vec<u32>) -> Result {
        match e {
            Expression::CallExpression(c) => self.call(c, guards),
            Expression::ChainExpression(c) => match &c.expression {
                ChainElement::CallExpression(c) => self.call(c, guards),
                ChainElement::TSNonNullExpression(n) => self.chain(&n.expression, guards),
                other => self.member(
                    other
                        .as_member_expression()
                        .ok_or_else(|| self.error("invalid chain"))?,
                    guards,
                    false,
                ),
            },
            other if other.is_member_expression() => {
                self.member(other.to_member_expression(), guards, false)
            }
            _ => self.expr(e),
        }
    }
}
