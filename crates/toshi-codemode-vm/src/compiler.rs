//! `oxc_parser` + `oxc_semantic` JS/TS frontend and subset validator.

use oxc_allocator::Allocator;
use oxc_ast::ast::{Declaration, Expression, Statement};
use oxc_ast::ast_kind::AstKind;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;

use crate::error::{CompileError, VmError};

/// Default maximum source script size (64 KiB).
pub const DEFAULT_MAX_SCRIPT_BYTES: usize = 64 * 1024;

/// Wrapper prefix injected when compiling implicit async Code Mode bodies.
const ASYNC_WRAP_PREFIX: &str = "async function __codemode_main__() {\n";
const ASYNC_WRAP_SUFFIX: &str = "\n}\n";

/// Compilation options for [`compile_script`].
#[derive(Debug, Clone)]
pub struct CompileOptions {
    /// Wrap the script as an implicit `async` function body (enables top-level `await` & `return`).
    pub implicit_async_body: bool,
    /// Allow erasable TypeScript syntax (`const x: string = ...`, `as T`, `interface`, `type`).
    pub typescript: bool,
    /// Maximum source size in bytes.
    pub max_script_bytes: usize,
}

impl Default for CompileOptions {
    fn default() -> Self {
        Self {
            implicit_async_body: true,
            typescript: true,
            max_script_bytes: DEFAULT_MAX_SCRIPT_BYTES,
        }
    }
}

/// A parsed, semantically validated program ready for VM lowering and execution.
#[derive(Debug, Clone)]
pub struct Program {
    /// Original user source code.
    pub source: String,
    /// Whether the script uses `await` at top level or inside async bodies.
    pub uses_top_level_await: bool,
    /// Whether the script contains explicit `return` statements.
    pub has_return: bool,
    /// Number of top-level statements parsed inside the script body.
    pub statement_count: usize,
    /// Compilation options used to produce this program.
    pub options: CompileOptions,
}

/// Parses and validates a JavaScript or erasable TypeScript script via `oxc_parser` and `oxc_semantic`.
pub fn compile_script(source: &str, options: &CompileOptions) -> Result<Program, VmError> {
    if source.len() > options.max_script_bytes {
        return Err(VmError::ScriptTooLarge {
            size: source.len(),
            max: options.max_script_bytes,
        });
    }

    let (wrapped, line_offset) = if options.implicit_async_body {
        let mut buf = String::new();
        let total = ASYNC_WRAP_PREFIX.len() + source.len() + ASYNC_WRAP_SUFFIX.len();
        buf.try_reserve_exact(total).map_err(|_| VmError::OutOfMemory {
            requested: total,
            used: 0,
            limit: options.max_script_bytes,
        })?;
        buf.push_str(ASYNC_WRAP_PREFIX);
        buf.push_str(source);
        buf.push_str(ASYNC_WRAP_SUFFIX);
        (buf, 1usize)
    } else {
        (source.to_owned(), 0usize)
    };

    let allocator = Allocator::default();
    let source_type = if options.typescript {
        SourceType::ts()
    } else {
        SourceType::mjs()
    };

    let parsed = Parser::new(&allocator, &wrapped, source_type).parse();
    if let Some(diag) = parsed.diagnostics.first() {
        let offset = diag.labels.first().map_or(0, |label| label.offset() as usize);
        let (line, column) = offset_to_line_col(&wrapped, offset, line_offset);
        return Err(CompileError::new(diag.message.to_string(), line, column, None).into());
    }

    let semantic_ret = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_check_syntax_error(true)
        .build(&parsed.program);
    if let Some(diag) = semantic_ret.diagnostics.first() {
        let offset = diag.labels.first().map_or(0, |label| label.offset() as usize);
        let (line, column) = offset_to_line_col(&wrapped, offset, line_offset);
        return Err(CompileError::new(diag.message.to_string(), line, column, None).into());
    }

    let mut uses_await = false;
    let mut has_return = false;

    for node in semantic_ret.semantic.nodes().iter() {
        match node.kind() {
            AstKind::AwaitExpression(_) => uses_await = true,
            AstKind::ReturnStatement(_) => has_return = true,
            AstKind::WithStatement(stmt) => {
                let (line, col) = offset_to_line_col(&wrapped, stmt.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "`with` statements are not supported in strict Code Mode",
                    line,
                    col,
                    Some("destructure or reference object properties explicitly".into()),
                )
                .into());
            }
            AstKind::DebuggerStatement(stmt) => {
                let (line, col) = offset_to_line_col(&wrapped, stmt.span.start as usize, line_offset);
                return Err(CompileError::new("`debugger` statements are not supported", line, col, None).into());
            }
            AstKind::Class(class) => {
                let (line, col) = offset_to_line_col(&wrapped, class.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "`class` declarations/expressions are outside the Code Mode subset",
                    line,
                    col,
                    Some("use plain object literals or factory functions instead".into()),
                )
                .into());
            }
            AstKind::Function(func) if func.generator => {
                let (line, col) = offset_to_line_col(&wrapped, func.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "generator functions (`function*`) are outside the Code Mode subset",
                    line,
                    col,
                    Some("return an array or use async/await instead".into()),
                )
                .into());
            }
            AstKind::TSEnumDeclaration(decl) => {
                let (line, col) = offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "non-erasable TypeScript `enum` is not supported",
                    line,
                    col,
                    Some("use a `const` object or string literal union type instead".into()),
                )
                .into());
            }
            AstKind::TSNamespaceDeclaration(decl) => {
                let (line, col) = offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "non-erasable TypeScript `namespace` is not supported",
                    line,
                    col,
                    None,
                )
                .into());
            }
            AstKind::TSExternalModuleDeclaration(decl) => {
                let (line, col) = offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "non-erasable TypeScript `module` declaration is not supported",
                    line,
                    col,
                    None,
                )
                .into());
            }
            AstKind::Decorator(dec) => {
                let (line, col) = offset_to_line_col(&wrapped, dec.span.start as usize, line_offset);
                return Err(CompileError::new("decorators are not supported", line, col, None).into());
            }
            AstKind::BigIntLiteral(lit) => {
                let (line, col) = offset_to_line_col(&wrapped, lit.span.start as usize, line_offset);
                return Err(CompileError::new("`BigInt` literals are outside the Code Mode subset", line, col, None).into());
            }
            AstKind::ImportDeclaration(decl) => {
                let (line, col) = offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "`import` statements are not supported in inline scripts",
                    line,
                    col,
                    Some("call host capabilities directly through `tools.*`".into()),
                )
                .into());
            }
            AstKind::ExportNamedDeclaration(decl) => {
                let (line, col) = offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new("`export` declarations are not supported in inline scripts", line, col, None).into());
            }
            AstKind::ExportDefaultDeclaration(decl) => {
                let (line, col) = offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new("`export default` is not supported in inline scripts", line, col, None).into());
            }
            AstKind::ForOfStatement(stmt) if stmt.r#await => {
                let (line, col) = offset_to_line_col(&wrapped, stmt.span.start as usize, line_offset);
                return Err(CompileError::new("`for await..of` is outside the Code Mode subset", line, col, None).into());
            }
            AstKind::NewExpression(new_expr) => {
                if let Expression::Identifier(ident) = &new_expr.callee
                    && ident.name == "Function"
                {
                    let (line, col) = offset_to_line_col(&wrapped, new_expr.span.start as usize, line_offset);
                    return Err(CompileError::new(
                        "`new Function(...)` is not allowed",
                        line,
                        col,
                        None,
                    )
                    .into());
                }
            }
            _ => {}
        }
    }

    let statement_count = if options.implicit_async_body {
        match parsed.program.body.first() {
            Some(Statement::FunctionDeclaration(func)) => func.body.as_ref().map_or(0, |b| b.statements.len()),
            Some(Statement::ExportDefaultDeclaration(_)) => 0,
            _ => parsed.program.body.len(),
        }
    } else {
        parsed
            .program
            .body
            .iter()
            .filter(|stmt| !matches!(stmt, Statement::EmptyStatement(_) | Statement::TSTypeAliasDeclaration(_) | Statement::TSInterfaceDeclaration(_)))
            .filter(|stmt| !matches!(stmt, Statement::ExportNamedDeclaration(_) | Statement::ImportDeclaration(_)))
            .filter(|stmt| !matches!(stmt, Statement::VariableDeclaration(v) if v.declare))
            .filter(|stmt| !matches!(stmt, Statement::FunctionDeclaration(f) if f.declare))
            .filter(|stmt| !matches!(stmt, Statement::TSNamespaceDeclaration(_) | Statement::TSExternalModuleDeclaration(_)))
            .count()
    };

    // Keep Declaration import exercised cleanly for future lowering passes.
    let _ = std::marker::PhantomData::<Declaration<'_>>;

    Ok(Program {
        source: source.to_owned(),
        uses_top_level_await: uses_await,
        has_return,
        statement_count,
        options: options.clone(),
    })
}

fn offset_to_line_col(source: &str, byte_offset: usize, line_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(source.len());
    let prefix = &source[..clamped];
    let raw_line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line = raw_line.saturating_sub(line_offset).max(1);
    let col = match prefix.rfind('\n') {
        Some(nl) => clamped - nl,
        None => clamped + 1,
    };
    (line, col)
}
