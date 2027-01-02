//! Preflight only statically resolved host tool names. Dynamic access still
//! goes through the runtime registry and both dispatch policies.
use super::{AstKind, CompileError, Expression, VmError, offset_to_line_col};
use crate::ByteBudget;
use oxc_ast::ast::StaticMemberExpression;
use oxc_semantic::Semantic;
use std::borrow::Cow;

pub(super) fn check(
    semantic: &Semantic<'_>,
    source: &str,
    line_offset: usize,
    known: &[String],
    max_bytes: usize,
) -> Result<(), VmError> {
    for node in semantic.nodes().iter() {
        let AstKind::StaticMemberExpression(member) = node.kind() else {
            continue;
        };
        let mut bytes = ByteBudget::new(max_bytes);
        let Some(name) = tool_name(semantic, member, &mut bytes)? else {
            continue;
        };
        if known.iter().any(|tool| tool == &name) {
            continue;
        }
        let (line, column) = offset_to_line_col(source, member.span.start as usize, line_offset);
        let mut message = String::new();
        bytes.grow_string(&mut message, name.len().saturating_add(24))?;
        message.push_str("unknown tool `tools.");
        message.push_str(&name);
        message.push('`');
        let hint = if let Some(tool) = closest(&name, known, &mut bytes)? {
            let mut hint = String::new();
            bytes.grow_string(&mut hint, tool.len().saturating_add(24))?;
            hint.push_str("did you mean `tools.");
            hint.push_str(tool);
            hint.push_str("`?");
            Some(hint)
        } else {
            None
        };
        return Err(CompileError::new(message, line, column, hint).into());
    }
    Ok(())
}

fn global_tools(semantic: &Semantic<'_>, object: &Expression<'_>) -> bool {
    matches!(object.get_inner_expression(), Expression::Identifier(id)
        if id.name == "tools" && id.reference_id.get().is_some_and(|id|
            semantic.scoping().get_reference(id).symbol_id().is_none()))
}

fn tool_name<'a>(
    semantic: &Semantic<'_>,
    member: &'a StaticMemberExpression<'_>,
    bytes: &mut ByteBudget,
) -> Result<Option<Cow<'a, str>>, VmError> {
    let name = member.property.name.as_str();
    if global_tools(semantic, &member.object) {
        return Ok((name != "mcp").then_some(Cow::Borrowed(name)));
    }
    let Expression::StaticMemberExpression(server) = member.object.get_inner_expression() else {
        return Ok(None);
    };
    let Expression::StaticMemberExpression(mcp) = server.object.get_inner_expression() else {
        return Ok(None);
    };
    if mcp.property.name != "mcp" || !global_tools(semantic, &mcp.object) {
        return Ok(None);
    }
    let server = server.property.name.as_str();
    let mut path = String::new();
    bytes.grow_string(&mut path, 5 + server.len() + name.len())?;
    path.push_str("mcp.");
    path.push_str(server);
    path.push('.');
    path.push_str(name);
    Ok(Some(Cow::Owned(path)))
}

// One Levenshtein row shared across candidates. Limit diagnostic work on
// pathological identifiers; validation itself never depends on a suggestion.
fn closest<'a>(
    name: &str,
    known: &'a [String],
    bytes: &mut ByteBudget,
) -> Result<Option<&'a str>, VmError> {
    let width = name.chars().count();
    let mut row = Vec::new();
    bytes.grow_vec(&mut row, width)?;
    let mut best = None;
    // Allow one typo in short names and up to three in longer tool paths.
    let mut distance = (width / 3).clamp(1, 3) + 1;
    let mut work = 2_000_000usize;
    for candidate in known {
        let Some(left) = work.checked_sub(width.saturating_mul(candidate.len())) else {
            return Ok(None);
        };
        work = left;
        row.clear();
        row.extend(1..=width);
        for (i, c) in candidate.chars().enumerate() {
            let mut diagonal = i;
            let mut prior = i + 1;
            for (slot, ch) in row.iter_mut().zip(name.chars()) {
                let next = (diagonal + usize::from(ch != c)).min(prior.min(*slot) + 1);
                diagonal = *slot;
                *slot = next;
                prior = next;
            }
        }
        if let Some(&d) = row.last()
            && d < distance
        {
            distance = d;
            best = Some(candidate.as_str());
        }
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closest_counts_characters_and_keeps_manifest_order_on_ties() {
        let known = ["ax", "é", "abc", "β"].map(String::from);
        let mut bytes = ByteBudget::new(1024);
        assert_eq!(closest("γ", &known, &mut bytes), Ok(Some("é")));
        assert_eq!(closest("abcd", &known, &mut bytes), Ok(Some("abc")));
    }
}
