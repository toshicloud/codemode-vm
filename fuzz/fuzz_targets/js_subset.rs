//! Structure-aware JS-subset differential fuzz target.
//!
//! Generates typed programs via `arbitrary`, renders them to JavaScript, runs
//! them through `toshi-codemode-vm`, and compares the output against an
//! independent Rust reference evaluator.

#![no_main]

use std::fmt::Write;

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use serde_json::Value as JsonValue;
use toshi_codemode_vm::StepResult;
use toshi_codemode_vm_fuzz::load;

const MAX_INT: i64 = 1_000_000;
const MAX_REF_STEPS: usize = 512;

#[derive(Arbitrary, Clone, Copy, Debug)]
enum Var {
    A,
    B,
    C,
    D,
}

impl Var {
    fn idx(self) -> usize {
        self as usize
    }

    fn name(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
            Self::C => "c",
            Self::D => "d",
        }
    }
}

#[derive(Arbitrary, Clone, Copy, Debug)]
enum IntOp {
    Add,
    Sub,
    Mul,
}

#[derive(Arbitrary, Clone, Copy, Debug)]
enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Arbitrary, Clone, Debug)]
enum IntExpr {
    Lit(i16),
    Var(Var),
    Neg(Box<IntExpr>),
    Bin(IntOp, Box<IntExpr>, Box<IntExpr>),
    Ternary(Box<BoolExpr>, Box<IntExpr>, Box<IntExpr>),
}

#[derive(Arbitrary, Clone, Debug)]
enum BoolExpr {
    Lit(bool),
    Not(Box<BoolExpr>),
    And(Box<BoolExpr>, Box<BoolExpr>),
    Or(Box<BoolExpr>, Box<BoolExpr>),
    Cmp(CmpOp, Box<IntExpr>, Box<IntExpr>),
}

#[derive(Arbitrary, Clone, Debug)]
enum Stmt {
    Assign(Var, IntExpr),
    IfElse(BoolExpr, Vec<Stmt>, Vec<Stmt>),
    ForSum(Var, u8, IntExpr),
    TryThrow(Var, IntExpr, IntExpr),
}

#[derive(Arbitrary, Clone, Debug)]
struct Program {
    init: [i16; 4],
    stmts: Vec<Stmt>,
    arr_items: Vec<i8>,
    filter_thresh: i8,
    use_object_return: bool,
}

fn clamp(n: i64) -> Option<i64> {
    if n.abs() <= MAX_INT {
        Some(n)
    } else {
        None
    }
}

fn eval_int(expr: &IntExpr, env: &[i64; 4], depth: usize, steps: &mut usize) -> Option<i64> {
    *steps = steps.checked_add(1)?;
    if depth > 4 || *steps > MAX_REF_STEPS {
        return None;
    }
    match expr {
        IntExpr::Lit(n) => Some(i64::from(*n)),
        IntExpr::Var(v) => Some(env[v.idx()]),
        IntExpr::Neg(inner) => eval_int(inner, env, depth + 1, steps)?.checked_neg().and_then(clamp),
        IntExpr::Bin(op, lhs, rhs) => {
            let l = eval_int(lhs, env, depth + 1, steps)?;
            let r = eval_int(rhs, env, depth + 1, steps)?;
            let out = match op {
                IntOp::Add => l.checked_add(r)?,
                IntOp::Sub => l.checked_sub(r)?,
                IntOp::Mul => l.checked_mul(r)?,
            };
            clamp(out)
        }
        IntExpr::Ternary(cond, then_e, else_e) => {
            if eval_bool(cond, env, depth + 1, steps)? {
                eval_int(then_e, env, depth + 1, steps)
            } else {
                eval_int(else_e, env, depth + 1, steps)
            }
        }
    }
}

fn eval_bool(expr: &BoolExpr, env: &[i64; 4], depth: usize, steps: &mut usize) -> Option<bool> {
    *steps = steps.checked_add(1)?;
    if depth > 4 || *steps > MAX_REF_STEPS {
        return None;
    }
    match expr {
        BoolExpr::Lit(b) => Some(*b),
        BoolExpr::Not(inner) => Some(!eval_bool(inner, env, depth + 1, steps)?),
        BoolExpr::And(lhs, rhs) => {
            if !eval_bool(lhs, env, depth + 1, steps)? {
                Some(false)
            } else {
                eval_bool(rhs, env, depth + 1, steps)
            }
        }
        BoolExpr::Or(lhs, rhs) => {
            if eval_bool(lhs, env, depth + 1, steps)? {
                Some(true)
            } else {
                eval_bool(rhs, env, depth + 1, steps)
            }
        }
        BoolExpr::Cmp(op, lhs, rhs) => {
            let l = eval_int(lhs, env, depth + 1, steps)?;
            let r = eval_int(rhs, env, depth + 1, steps)?;
            Some(match op {
                CmpOp::Eq => l == r,
                CmpOp::Ne => l != r,
                CmpOp::Lt => l < r,
                CmpOp::Le => l <= r,
                CmpOp::Gt => l > r,
                CmpOp::Ge => l >= r,
            })
        }
    }
}

fn eval_stmt(stmt: &Stmt, env: &mut [i64; 4], depth: usize, steps: &mut usize) -> Option<()> {
    *steps = steps.checked_add(1)?;
    if depth > 3 || *steps > MAX_REF_STEPS {
        return None;
    }
    match stmt {
        Stmt::Assign(v, expr) => {
            let val = eval_int(expr, env, 0, steps)?;
            env[v.idx()] = val;
        }
        Stmt::IfElse(cond, then_b, else_b) => {
            let branch = if eval_bool(cond, env, 0, steps)? {
                then_b
            } else {
                else_b
            };
            for s in branch.iter().take(3) {
                eval_stmt(s, env, depth + 1, steps)?;
            }
        }
        Stmt::ForSum(v, count, delta) => {
            let limit = (*count % 8) as usize;
            for _ in 0..limit {
                let d = eval_int(delta, env, 0, steps)?;
                env[v.idx()] = clamp(env[v.idx()].checked_add(d)?)?;
            }
        }
        Stmt::TryThrow(v, thrown, add) => {
            let t = eval_int(thrown, env, 0, steps)?;
            let a = eval_int(add, env, 0, steps)?;
            env[v.idx()] = clamp(t.checked_add(a)?)?;
        }
    }
    Some(())
}

fn fmt_int(expr: &IntExpr, out: &mut String, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    match expr {
        IntExpr::Lit(n) => {
            let _ = write!(out, "({n})");
        }
        IntExpr::Var(v) => out.push_str(v.name()),
        IntExpr::Neg(inner) => {
            out.push_str("(-");
            if !fmt_int(inner, out, depth + 1) {
                return false;
            }
            out.push(')');
        }
        IntExpr::Bin(op, lhs, rhs) => {
            out.push('(');
            if !fmt_int(lhs, out, depth + 1) {
                return false;
            }
            out.push_str(match op {
                IntOp::Add => " + ",
                IntOp::Sub => " - ",
                IntOp::Mul => " * ",
            });
            if !fmt_int(rhs, out, depth + 1) {
                return false;
            }
            out.push(')');
        }
        IntExpr::Ternary(cond, then_e, else_e) => {
            out.push('(');
            if !fmt_bool(cond, out, depth + 1) {
                return false;
            }
            out.push_str(" ? ");
            if !fmt_int(then_e, out, depth + 1) {
                return false;
            }
            out.push_str(" : ");
            if !fmt_int(else_e, out, depth + 1) {
                return false;
            }
            out.push(')');
        }
    }
    true
}

fn fmt_bool(expr: &BoolExpr, out: &mut String, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    match expr {
        BoolExpr::Lit(b) => out.push_str(if *b { "true" } else { "false" }),
        BoolExpr::Not(inner) => {
            out.push_str("(!");
            if !fmt_bool(inner, out, depth + 1) {
                return false;
            }
            out.push(')');
        }
        BoolExpr::And(lhs, rhs) => {
            out.push('(');
            if !fmt_bool(lhs, out, depth + 1) {
                return false;
            }
            out.push_str(" && ");
            if !fmt_bool(rhs, out, depth + 1) {
                return false;
            }
            out.push(')');
        }
        BoolExpr::Or(lhs, rhs) => {
            out.push('(');
            if !fmt_bool(lhs, out, depth + 1) {
                return false;
            }
            out.push_str(" || ");
            if !fmt_bool(rhs, out, depth + 1) {
                return false;
            }
            out.push(')');
        }
        BoolExpr::Cmp(op, lhs, rhs) => {
            out.push('(');
            if !fmt_int(lhs, out, depth + 1) {
                return false;
            }
            out.push_str(match op {
                CmpOp::Eq => " === ",
                CmpOp::Ne => " !== ",
                CmpOp::Lt => " < ",
                CmpOp::Le => " <= ",
                CmpOp::Gt => " > ",
                CmpOp::Ge => " >= ",
            });
            if !fmt_int(rhs, out, depth + 1) {
                return false;
            }
            out.push(')');
        }
    }
    true
}

fn fmt_stmt(stmt: &Stmt, out: &mut String, depth: usize, counter: &mut usize) -> bool {
    if depth > 3 {
        return false;
    }
    match stmt {
        Stmt::Assign(v, expr) => {
            let _ = write!(out, "{} = ", v.name());
            if !fmt_int(expr, out, 0) {
                return false;
            }
            out.push(';');
        }
        Stmt::IfElse(cond, then_b, else_b) => {
            out.push_str("if (");
            if !fmt_bool(cond, out, 0) {
                return false;
            }
            out.push_str(") { ");
            for s in then_b.iter().take(3) {
                if !fmt_stmt(s, out, depth + 1, counter) {
                    return false;
                }
            }
            out.push_str(" } else { ");
            for s in else_b.iter().take(3) {
                if !fmt_stmt(s, out, depth + 1, counter) {
                    return false;
                }
            }
            out.push_str(" }");
        }
        Stmt::ForSum(v, count, delta) => {
            let id = *counter;
            *counter += 1;
            let limit = count % 8;
            let _ = write!(out, "for (let i{id} = 0; i{id} < {limit}; i{id}++) {{ {} = {} + ", v.name(), v.name());
            if !fmt_int(delta, out, 0) {
                return false;
            }
            out.push_str("; }");
        }
        Stmt::TryThrow(v, thrown, add) => {
            out.push_str("try { throw ");
            if !fmt_int(thrown, out, 0) {
                return false;
            }
            out.push_str("; } catch (e) { ");
            let _ = write!(out, "{} = e + ", v.name());
            if !fmt_int(add, out, 0) {
                return false;
            }
            out.push_str("; }");
        }
    }
    true
}

fn evaluate(program: &Program) -> Option<(String, JsonValue)> {
    let mut env = [
        i64::from(program.init[0]),
        i64::from(program.init[1]),
        i64::from(program.init[2]),
        i64::from(program.init[3]),
    ];
    let mut steps = 0usize;
    let mut source = String::new();
    let _ = write!(
        source,
        "let a = ({}); let b = ({}); let c = ({}); let d = ({}); ",
        env[0], env[1], env[2], env[3]
    );
    let mut counter = 0usize;
    for stmt in program.stmts.iter().take(6) {
        eval_stmt(stmt, &mut env, 0, &mut steps)?;
        if !fmt_stmt(stmt, &mut source, 0, &mut counter) {
            return None;
        }
    }

    let items: Vec<i64> = program
        .arr_items
        .iter()
        .take(8)
        .map(|&n| i64::from(n))
        .collect();
    let thresh = i64::from(program.filter_thresh);
    let arr_sum: i64 = items
        .iter()
        .copied()
        .map(|x| x * 2)
        .filter(|&x| x >= thresh)
        .sum();
    let list_literal = items
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let _ = write!(
        source,
        "const xs = [{list_literal}]; const s = xs.map(x => x * 2).filter(x => x >= ({thresh})).reduce((acc, x) => acc + x, 0); "
    );

    let expected = if program.use_object_return {
        source.push_str("return { a: a, b: b, c: c, d: d, s: s };");
        JsonValue::Object(
            [
                ("a".to_owned(), JsonValue::from(env[0])),
                ("b".to_owned(), JsonValue::from(env[1])),
                ("c".to_owned(), JsonValue::from(env[2])),
                ("d".to_owned(), JsonValue::from(env[3])),
                ("s".to_owned(), JsonValue::from(arr_sum)),
            ]
            .into_iter()
            .collect(),
        )
    } else {
        source.push_str("return [a, b, c, d, s];");
        JsonValue::Array(vec![
            JsonValue::from(env[0]),
            JsonValue::from(env[1]),
            JsonValue::from(env[2]),
            JsonValue::from(env[3]),
            JsonValue::from(arr_sum),
        ])
    };
    Some((source, expected))
}

fuzz_target!(|program: Program| {
    let Some((source, expected)) = evaluate(&program) else {
        return;
    };
    let Some(mut vm) = load(&source) else {
        panic!("generated valid JS-subset failed to compile: {source}");
    };
    let mut actual = None;
    for _ in 0..64 {
        match vm.step() {
            Ok(StepResult::Yielded) => continue,
            Ok(StepResult::Completed(out)) => {
                actual = Some(out.value);
                break;
            }
            Ok(other) => panic!("unexpected step for JS-subset ({other:?}): {source}"),
            Err(err) => panic!("unexpected VM error for JS-subset ({err:?}): {source}"),
        }
    }
    assert_eq!(actual, Some(expected), "differential mismatch for: {source}");
});
