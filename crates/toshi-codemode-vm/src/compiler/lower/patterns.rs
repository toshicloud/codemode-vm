//! Binding and assignment patterns consume exactly one operand.
use super::*;

impl Compiler<'_> {
    pub(super) fn default_value(&mut self, init: Option<&Expression<'_>>) -> Result {
        if let Some(e) = init {
            self.emit(Op::Dup)?;
            let end = self.jump(Op::Branch(Test::Defined, 0))?;
            self.emit(Op::Pop)?;
            self.expr(e)?;
            self.patch(end)?;
        }
        Ok(())
    }
    pub(super) fn key(&mut self, key: &PropertyKey<'_>) -> Result {
        match key {
            PropertyKey::StaticIdentifier(k) => self.string(k.name.as_str()),
            PropertyKey::StaticStringLiteral(k) => self.string(
                k.value
                    .as_str()
                    .ok_or_else(|| self.error("unpaired surrogate"))?,
            ),
            PropertyKey::StaticNumericLiteral(k) => {
                self.string(zmij_ecma::Buffer::new().format(k.value))
            }
            other => self.expr(
                other
                    .as_expression()
                    .ok_or_else(|| self.error("unsupported key"))?,
            ),
        }
    }
    fn start_object(&mut self, rest: bool) -> Result {
        self.emit(Op::RequireObject)?;
        if rest {
            // Keep the original above the rest copy. Repeated keys and
            // non-enumerable properties must read from the original.
            self.emit(Op::Dup)?;
            self.emit(Op::Object)?;
            self.emit(Op::Swap)?;
            self.emit(Op::Merge)?;
            self.emit(Op::Swap)?;
        }
        Ok(())
    }
    fn element(&mut self, index: usize) -> Result {
        self.emit(Op::Dup)?;
        let i = self.constant(Constant::Number(index as f64))?;
        self.emit(Op::Constant(i))?;
        self.emit(Op::Get)
    }
    pub(super) fn bind(&mut self, p: &BindingPattern<'_>) -> Result {
        match p {
            BindingPattern::BindingIdentifier(id) => self.write(self.symbol(id)?, Store::Init),
            BindingPattern::AssignmentPattern(a) => {
                self.default_value(Some(&a.right))?;
                self.bind(&a.left)
            }
            BindingPattern::ArrayPattern(a) => {
                self.emit(Op::Iterable)?;
                for (i, p) in a.elements.iter().enumerate() {
                    if let Some(p) = p.as_binding_pattern() {
                        self.element(i)?;
                        self.bind(p)?;
                    }
                }
                if let Some(r) = &a.rest {
                    self.emit(Op::Slice(a.elements.len() as u32))?;
                    self.bind(&r.argument)
                } else {
                    self.emit(Op::Pop)
                }
            }
            BindingPattern::ObjectPattern(o) => {
                let rest = o.rest.is_some();
                self.start_object(rest)?;
                for prop in &o.properties {
                    if !rest {
                        self.emit(Op::Dup)?;
                    }
                    self.key(&prop.key)?;
                    self.emit(if rest { Op::Take } else { Op::Get })?;
                    self.bind(&prop.value)?;
                }
                if let Some(r) = &o.rest {
                    self.emit(Op::Pop)?;
                    self.bind(&r.argument)
                } else {
                    self.emit(Op::Pop)
                }
            }
        }
    }
    fn assign_default(&mut self, p: &AssignmentTargetMaybeDefault<'_>) -> Result {
        if let AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) = p {
            self.default_value(Some(&d.init))?;
            self.assign_pattern(&d.binding)
        } else {
            self.assign_pattern(
                p.as_assignment_target()
                    .ok_or_else(|| self.error("invalid target"))?,
            )
        }
    }
    pub(super) fn assign_pattern(&mut self, p: &AssignmentTarget<'_>) -> Result {
        match p {
            AssignmentTarget::ArrayAssignmentTarget(a) => {
                self.emit(Op::Iterable)?;
                for (i, p) in a.elements.iter().enumerate() {
                    if let Some(p) = p.as_assignment_target_maybe_default() {
                        self.element(i)?;
                        self.assign_default(p)?;
                    }
                }
                if let Some(r) = &a.rest {
                    self.emit(Op::Slice(a.elements.len() as u32))?;
                    self.assign_pattern(&r.target)
                } else {
                    self.emit(Op::Pop)
                }
            }
            AssignmentTarget::ObjectAssignmentTarget(o) => {
                let rest = o.rest.is_some();
                self.start_object(rest)?;
                for prop in &o.properties {
                    if !rest {
                        self.emit(Op::Dup)?;
                    }
                    let op = if rest { Op::Take } else { Op::Get };
                    match prop {
                        AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(s) => {
                            self.string(s.binding.name.as_str())?;
                            self.emit(op)?;
                            self.default_value(s.init.as_ref())?;
                            self.store(
                                self.reference(&s.binding)
                                    .map(Target::Local)
                                    .unwrap_or(Target::Missing),
                            )?;
                            self.emit(Op::Pop)?;
                        }
                        AssignmentTargetProperty::AssignmentTargetPropertyProperty(k) => {
                            self.key(&k.name)?;
                            self.emit(op)?;
                            self.assign_default(&k.binding)?;
                        }
                    }
                }
                if let Some(r) = &o.rest {
                    self.emit(Op::Pop)?;
                    self.assign_pattern(&r.target)
                } else {
                    self.emit(Op::Pop)
                }
            }
            other => {
                let target = self.target(
                    other
                        .as_simple_assignment_target()
                        .ok_or_else(|| self.error("invalid assignment"))?,
                    false,
                )?;
                if matches!(target, Target::Member) {
                    self.emit(Op::Rotate)?;
                } else if matches!(target, Target::Prop(_)) {
                    self.emit(Op::Swap)?;
                }
                self.store(target)?;
                self.emit(Op::Pop)
            }
        }
    }
    pub(super) fn target(&mut self, t: &SimpleAssignmentTarget<'_>, read: bool) -> Result<Target> {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = t {
            if read {
                self.read(id, false)?;
            }
            return Ok(self
                .reference(id)
                .map(Target::Local)
                .unwrap_or(Target::Missing));
        }
        if let Some(m) = t.as_member_expression() {
            return self.member_target(m, read);
        }
        if let Some(e) = t.get_expression() {
            match e.get_inner_expression() {
                Expression::Identifier(id) => {
                    if read {
                        self.read(id, false)?;
                    }
                    return Ok(self
                        .reference(id)
                        .map(Target::Local)
                        .unwrap_or(Target::Missing));
                }
                other if other.is_member_expression() => {
                    let m = other.to_member_expression();
                    return self.member_target(m, read);
                }
                _ => {}
            }
        }
        Err(self.error("invalid assignment target"))
    }
    fn member_target(&mut self, m: &MemberExpression<'_>, read: bool) -> Result<Target> {
        self.expr(m.object())?;
        if let MemberExpression::StaticMemberExpression(member) = m {
            let key = self.text(member.property.name.as_str())?;
            if read {
                let site = self.prop_site(key)?;
                self.emit(Op::Dup)?;
                self.emit(Op::GetProp(site))?;
            }
            return Ok(Target::Prop(self.prop_site(key)?));
        }
        self.member_key(m)?;
        if read {
            self.emit(Op::GetKeep)?;
        }
        Ok(Target::Member)
    }

    pub(super) fn store(&mut self, t: Target) -> Result {
        self.emit(match t {
            Target::Local(s) => {
                let store = if self.scopes.symbol_flags(s).is_const_variable() {
                    Store::Const
                } else {
                    Store::Assign
                };
                return self.write(s, store);
            }
            Target::Member => Op::Set,
            Target::Prop(site) => Op::SetProp(site),
            Target::Missing => Op::Unbound,
        })
    }
}
