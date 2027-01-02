//! Permit lookaround, not arbitrary backtracking extensions.

use std::borrow::Cow;

use super::RegexFlags;
use crate::budget::{ByteBudget, FuelBudget};
use crate::error::VmError;
use crate::host::Label;
use fancy_regex::{Expr, Regex, RegexBuilder};

const BACKTRACK_LIMIT: usize = 100_000;
const INPUT_LIMIT: usize = 256 * 1024;
const LIMIT: VmError = VmError::Exception {
    kind: "RangeError",
    message: Cow::Borrowed("regex execution limit exceeded"),
    label: Label::TRUSTED_LOCAL,
};

pub(super) fn charge(input: &str, fuel: &mut FuelBudget) -> Result<(), VmError> {
    // Lookbehind may inspect the prefix. The library limits backtracks, not
    // forward scans, so also bound the whole input, even at nonzero offsets.
    if input.len() > INPUT_LIMIT {
        return Err(LIMIT);
    }
    fuel.consume(BACKTRACK_LIMIT as u64 + input.len() as u64)
}

pub(super) fn runtime(_: fancy_regex::Error) -> VmError {
    LIMIT
}

fn validate(
    expr: &Expr,
    depth: usize,
    mut repeats: usize,
    delegates: &mut usize,
    fuel: &mut FuelBudget,
) -> Result<bool, VmError> {
    fuel.consume(1)?;
    if depth >= 32 {
        return Err(LIMIT);
    }
    // Each leaf may start a separate delegated regex program.
    if expr.children_iter().next().is_none() {
        *delegates += 1;
        if *delegates > 128 {
            return Err(LIMIT);
        }
    }
    let mut found = match expr {
        Expr::LookAround(..) => true,
        Expr::Empty
        | Expr::Any { .. }
        | Expr::Literal { .. }
        | Expr::Assertion(_)
        | Expr::Concat(_)
        | Expr::Alt(_)
        | Expr::Group(_)
        | Expr::Delegate { .. } => false,
        Expr::Repeat { lo, hi, .. } => {
            // Mandatory repetitions of zero-width assertions can multiply
            // without consuming input or incrementing the backtrack counter.
            let bound = if *hi == usize::MAX { (*lo).max(2) } else { *hi };
            repeats /= bound.max(1);
            if repeats == 0 {
                return Err(LIMIT);
            }
            false
        }
        _ => return Err(VmError::Regex("unsupported regex extension".into())),
    };
    for child in expr.children_iter() {
        found |= validate(child, depth + 1, repeats, delegates, fuel)?;
    }
    Ok(found)
}

// The lookaround engine can't switch off Unicode for just an assertion.
// Lower boundaries after validating the source so generated branches don't
// consume the author's nesting and leaf limits. Class escapes were already
// normalized; skip escaped backslashes so a literal "\\b" stays literal.
fn lower_boundaries<'a>(
    pattern: &'a str,
    bytes: &mut ByteBudget,
    delegates: &mut usize,
    fuel: &mut FuelBudget,
) -> Result<Cow<'a, str>, VmError> {
    let mut out = String::new();
    let mut copied = 0;
    let mut chars = pattern.char_indices();
    while let Some((pos, ch)) = chars.next() {
        if ch != '\\' {
            continue;
        }
        let replacement = match chars.next() {
            Some((_, 'b')) => {
                r"(?:(?<![A-Za-z0-9_])(?=[A-Za-z0-9_])|(?<=[A-Za-z0-9_])(?![A-Za-z0-9_]))"
            }
            Some((_, 'B')) => {
                r"(?:(?<![A-Za-z0-9_])(?![A-Za-z0-9_])|(?<=[A-Za-z0-9_])(?=[A-Za-z0-9_]))"
            }
            _ => continue,
        };
        // One assertion becomes four leaves in the compiled program.
        *delegates += 3;
        fuel.consume(replacement.len() as u64)?;
        bytes.grow_string(&mut out, pos - copied + replacement.len())?;
        out.push_str(&pattern[copied..pos]);
        out.push_str(replacement);
        copied = pos + 2;
    }
    if copied == 0 {
        return Ok(Cow::Borrowed(pattern));
    }
    bytes.grow_string(&mut out, pattern.len() - copied)?;
    out.push_str(&pattern[copied..]);
    Ok(Cow::Owned(out))
}

pub(super) fn compile(
    pattern: &str,
    flags: RegexFlags,
    limit: usize,
    bytes: &mut ByteBudget,
    fuel: &mut FuelBudget,
) -> Result<Regex, VmError> {
    let syntax = |err: fancy_regex::Error| VmError::Regex(err.to_string());
    let tree = Expr::parse_tree(pattern).map_err(syntax)?;
    let mut delegates = 0;
    if !validate(&tree.expr, 0, 1024, &mut delegates, fuel)? {
        return Err(VmError::Regex("expected a lookaround expression".into()));
    }
    let pattern = lower_boundaries(pattern, bytes, &mut delegates, fuel)?;
    let per_delegate = limit / delegates.max(1);
    let result = RegexBuilder::new(&pattern)
        .case_insensitive(flags.ignore_case)
        .multi_line(flags.multiline)
        .dot_matches_new_line(flags.dot_all)
        .delegate_size_limit(per_delegate)
        .delegate_dfa_size_limit(per_delegate)
        .max_prog_size((limit / 128).min(4096))
        .backtrack_limit(BACKTRACK_LIMIT)
        .build()
        .map_err(syntax);
    if let Cow::Owned(buf) = pattern {
        bytes.release(buf.capacity());
    }
    result
}
