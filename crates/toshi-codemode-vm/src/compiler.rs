//! `oxc_parser` + `oxc_semantic` JS/TS frontend and subset validator.

use crate::bytecode::Chunk;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, Statement};
use oxc_ast::ast_kind::AstKind;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;

use crate::error::{CompileError, VmError};
use std::sync::Arc;

mod cache;
mod check_tools;
mod lower;
pub(crate) use cache::CompileCache;

/// Default maximum source script size (64 KiB).
pub const DEFAULT_MAX_SCRIPT_BYTES: usize = 64 * 1024;

/// Wrapper prefix injected when compiling implicit async Code Mode bodies.
const ASYNC_WRAP_PREFIX: &str = "async function __codemode_main__() {\n";
const ASYNC_WRAP_SUFFIX: &str = "\n}\n";
const MAX_REUSED_ARENA_BYTES: usize = 1024 * 1024;
thread_local! {
    static PARSE_ARENA: std::cell::RefCell<Allocator> = std::cell::RefCell::new(Allocator::default());
}
fn with_parse_arena<R>(f: impl FnOnce(&Allocator) -> R) -> R {
    PARSE_ARENA.with(|cell| {
        if let Ok(mut arena) = cell.try_borrow_mut() {
            let out = f(&arena);
            if arena.capacity() > MAX_REUSED_ARENA_BYTES { *arena = Allocator::default(); } else { arena.reset(); }
            out
        } else {
            f(&Allocator::default())
        }
    })
}

/// Compilation options for [`compile_script`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CompileOptions {
    /// Wrap the script as an implicit `async` function body (enables top-level `await` & `return`).
    pub implicit_async_body: bool,
    /// Allow erasable TypeScript syntax (`const x: string = ...`, `as T`, `interface`, `type`).
    pub typescript: bool,
    /// Maximum source size in bytes.
    pub max_script_bytes: usize,
    /// Maximum bytes for owned buffers during bytecode lowering.
    pub max_heap_bytes: usize,
    /// Optional host tool names (e.g. `read`, `mcp.server.search`) for static checks.
    pub known_tools: Option<Vec<String>>,
}

impl Default for CompileOptions {
    fn default() -> Self {
        Self {
            implicit_async_body: true,
            typescript: true,
            max_script_bytes: DEFAULT_MAX_SCRIPT_BYTES,
            max_heap_bytes: crate::budget::DEFAULT_MAX_HEAP_BYTES,
            known_tools: None,
        }
    }
}

/// Default maximum number of compiled programs cached on one [`crate::BaseImage`].
pub const DEFAULT_COMPILE_CACHE_ENTRIES: usize = 64;
/// Default maximum total cached source bytes on one [`crate::BaseImage`].
pub const DEFAULT_COMPILE_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// Shared payload of a compiled [`Program`]. Field access also works through
/// `Program`'s `Deref` impl.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct ProgramInner {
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
    pub(crate) chunk: Chunk,
}

/// A parsed, semantically validated program with owned executable bytecode.
/// Cloning is an `Arc` bump; the bytecode chunk is copied on write only when a
/// run links helpers or indirect `eval` expressions.
#[derive(Debug, Clone)]
pub struct Program {
    inner: Arc<ProgramInner>,
}

impl std::ops::Deref for Program {
    type Target = ProgramInner;
    fn deref(&self) -> &ProgramInner {
        &self.inner
    }
}

impl Program {
    pub(crate) fn chunk_mut(&mut self) -> &mut Chunk {
        &mut Arc::make_mut(&mut self.inner).chunk
    }
    pub(crate) fn into_chunk(self) -> Chunk {
        Arc::unwrap_or_clone(self.inner).chunk
    }
}



/// Parses and validates a JavaScript or erasable TypeScript script via `oxc_parser` and `oxc_semantic`.
pub fn compile_script(source: &str, options: &CompileOptions) -> Result<Program, VmError> {
    let max = options
        .max_script_bytes
        .min((u32::MAX as usize).saturating_sub(128));
    if source.len() > max {
        return Err(VmError::ScriptTooLarge {
            size: source.len(),
            max,
        });
    }

    // Oxc walks syntax recursively, including flat left-associative expression
    // chains. Bound syntactic nesting depth and non-string structural complexity
    // *before* parsing, independently of the JS call-depth limit. Do not rely
    // on the embedding thread's stack.
    let SyntaxStats {
        max_depth,
        max_chain,
        complexity,
    } = scan_syntax(source);
    if max_depth > MAX_SYNTAX_DEPTH {
        return Err(CompileError::new(
            "source exceeds syntax nesting limit",
            1,
            1,
            Some("split the script into smaller functions or scripts".into()),
        )
        .into());
    }
    if max_chain > MAX_SYNTAX_CHAIN || complexity > MAX_SYNTAX_COMPLEXITY {
        return Err(CompileError::new(
            "source exceeds syntax complexity limit",
            1,
            1,
            Some("split the script into smaller functions or scripts".into()),
        )
        .into());
    }
    // Wide, shallow scripts do not need an auxiliary stack.
    #[cfg(not(target_arch = "wasm32"))]
    if max_depth > 48 || max_chain > 48 {
        const STACK: usize = 8 * 1024 * 1024;
        return std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(STACK)
                .spawn_scoped(scope, || compile_inner(source, options))
                .map_err(|_| VmError::OutOfMemory {
                    requested: STACK,
                    used: 0,
                    limit: STACK,
                })?
                .join()
                .map_err(|_| CompileError::new("frontend failed to process script", 1, 1, None))?
        });
    }
    compile_inner(source, options)
}

fn compile_inner(source: &str, options: &CompileOptions) -> Result<Program, VmError> {
    let (wrapped, line_offset) = if options.implicit_async_body {
        let mut buf = String::new();
        let total = ASYNC_WRAP_PREFIX.len() + source.len() + ASYNC_WRAP_SUFFIX.len();
        crate::ByteBudget::new(total).try_reserve_string(&mut buf, total)?;
        buf.push_str(ASYNC_WRAP_PREFIX);
        buf.push_str(source);
        buf.push_str(ASYNC_WRAP_SUFFIX);
        (buf, 1usize)
    } else {
        (
            crate::ByteBudget::new(options.max_script_bytes).copy(source)?,
            0usize,
        )
    };

    let source_type = if options.typescript {
        SourceType::ts()
    } else {
        SourceType::mjs()
    };
    let (chunk, uses_await, has_return, statement_count) = with_parse_arena(|allocator| {
    let parsed = Parser::new(allocator, &wrapped, source_type).parse();
    if let Some(diag) = parsed.diagnostics.first() {
        let offset = diag
            .labels
            .first()
            .map_or(0, |label| label.offset() as usize);
        let (line, column) = offset_to_line_col(&wrapped, offset, line_offset);
        return Err(CompileError::new(diag.message.to_string(), line, column, None).into());
    }

    let semantic_ret = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_check_syntax_error(true)
        .build(&parsed.program);
    if let Some(diag) = semantic_ret.diagnostics.first() {
        let offset = diag
            .labels
            .first()
            .map_or(0, |label| label.offset() as usize);
        let (line, column) = offset_to_line_col(&wrapped, offset, line_offset);
        return Err(CompileError::new(diag.message.to_string(), line, column, None).into());
    }

    if let Some(known) = &options.known_tools {
        check_tools::check(
            &semantic_ret.semantic,
            &wrapped,
            line_offset,
            known,
            options.max_heap_bytes,
        )?;
    }

    let mut uses_await = false;
    let mut has_return = false;

    for node in semantic_ret.semantic.nodes().iter() {
        match node.kind() {
            AstKind::AwaitExpression(_) => uses_await = true,
            AstKind::ReturnStatement(_) => has_return = true,
            AstKind::WithStatement(stmt) => {
                let (line, col) =
                    offset_to_line_col(&wrapped, stmt.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "`with` statements are not supported in strict Code Mode",
                    line,
                    col,
                    Some("destructure or reference object properties explicitly".into()),
                )
                .into());
            }
            AstKind::DebuggerStatement(stmt) => {
                let (line, col) =
                    offset_to_line_col(&wrapped, stmt.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "`debugger` statements are not supported",
                    line,
                    col,
                    None,
                )
                .into());
            }
            AstKind::Class(class) => {
                let (line, col) =
                    offset_to_line_col(&wrapped, class.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "`class` declarations/expressions are outside the Code Mode subset",
                    line,
                    col,
                    Some("use plain object literals or factory functions instead".into()),
                )
                .into());
            }
            AstKind::Function(func) if func.generator => {
                let (line, col) =
                    offset_to_line_col(&wrapped, func.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "generator functions (`function*`) are outside the Code Mode subset",
                    line,
                    col,
                    Some("return an array or use async/await instead".into()),
                )
                .into());
            }
            AstKind::TSEnumDeclaration(decl) => {
                let (line, col) =
                    offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "non-erasable TypeScript `enum` is not supported",
                    line,
                    col,
                    Some("use a `const` object or string literal union type instead".into()),
                )
                .into());
            }
            AstKind::TSNamespaceDeclaration(decl) => {
                let (line, col) =
                    offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "non-erasable TypeScript `namespace` is not supported",
                    line,
                    col,
                    None,
                )
                .into());
            }
            AstKind::TSExternalModuleDeclaration(decl) => {
                let (line, col) =
                    offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "non-erasable TypeScript `module` declaration is not supported",
                    line,
                    col,
                    None,
                )
                .into());
            }
            AstKind::Decorator(dec) => {
                let (line, col) =
                    offset_to_line_col(&wrapped, dec.span.start as usize, line_offset);
                return Err(
                    CompileError::new("decorators are not supported", line, col, None).into(),
                );
            }
            AstKind::BigIntLiteral(lit) => {
                let (line, col) =
                    offset_to_line_col(&wrapped, lit.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "`BigInt` literals are outside the Code Mode subset",
                    line,
                    col,
                    None,
                )
                .into());
            }
            AstKind::ImportDeclaration(decl) => {
                let (line, col) =
                    offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "`import` statements are not supported in inline scripts",
                    line,
                    col,
                    Some("call host capabilities directly through `tools.*`".into()),
                )
                .into());
            }
            AstKind::ExportNamedDeclaration(decl) => {
                let (line, col) =
                    offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "`export` declarations are not supported in inline scripts",
                    line,
                    col,
                    None,
                )
                .into());
            }
            AstKind::ExportDefaultDeclaration(decl) => {
                let (line, col) =
                    offset_to_line_col(&wrapped, decl.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "`export default` is not supported in inline scripts",
                    line,
                    col,
                    None,
                )
                .into());
            }
            AstKind::ForOfStatement(stmt) if stmt.r#await => {
                let (line, col) =
                    offset_to_line_col(&wrapped, stmt.span.start as usize, line_offset);
                return Err(CompileError::new(
                    "`for await..of` is outside the Code Mode subset",
                    line,
                    col,
                    None,
                )
                .into());
            }
            AstKind::NewExpression(new_expr) => {
                if let Expression::Identifier(ident) = &new_expr.callee
                    && ident.name == "Function"
                {
                    let (line, col) =
                        offset_to_line_col(&wrapped, new_expr.span.start as usize, line_offset);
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
            Some(Statement::FunctionDeclaration(func)) => {
                func.body.as_ref().map_or(0, |b| b.statements.len())
            }
            Some(Statement::ExportDefaultDeclaration(_)) => 0,
            _ => parsed.program.body.len(),
        }
    } else {
        parsed
            .program
            .body
            .iter()
            .filter(|stmt| {
                !matches!(
                    stmt,
                    Statement::EmptyStatement(_)
                        | Statement::TSTypeAliasDeclaration(_)
                        | Statement::TSInterfaceDeclaration(_)
                )
            })
            .filter(|stmt| {
                !matches!(
                    stmt,
                    Statement::ExportNamedDeclaration(_) | Statement::ImportDeclaration(_)
                )
            })
            .filter(|stmt| !matches!(stmt, Statement::VariableDeclaration(v) if v.declare))
            .filter(|stmt| !matches!(stmt, Statement::FunctionDeclaration(f) if f.declare))
            .filter(|stmt| {
                !matches!(
                    stmt,
                    Statement::TSNamespaceDeclaration(_)
                        | Statement::TSExternalModuleDeclaration(_)
                )
            })
            .count()
    };

    let (scope, body) = if options.implicit_async_body {
        let [Statement::FunctionDeclaration(func)] = parsed.program.body.as_slice() else {
            return Err(CompileError::new("invalid script body", 1, 1, None).into());
        };
        let body = func
            .body
            .as_ref()
            .ok_or_else(|| CompileError::new("missing body", 1, 1, None))?;
        (func.scope_id.get(), body.statements.as_slice())
    } else {
        (
            parsed.program.scope_id.get(),
            parsed.program.body.as_slice(),
        )
    };
    let chunk = lower::compile(
        semantic_ret.semantic.scoping(),
        scope,
        body,
        &wrapped,
        line_offset,
        options.max_heap_bytes,
    )?;
    Ok::<_, VmError>((chunk, uses_await, has_return, statement_count))
    })?;
    Ok(Program {
        inner: Arc::new(ProgramInner {
            chunk,
            source: crate::ByteBudget::new(options.max_script_bytes).copy(source)?,
            uses_top_level_await: uses_await,
            has_return,
            statement_count,
            options: options.clone(),
        }),
    })
}

fn offset_to_line_col(source: &str, byte_offset: usize, line_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(source.len());
    let prefix = source.get(..clamped).unwrap_or_default();
    let raw_line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line = raw_line.saturating_sub(line_offset).max(1);
    let col = match prefix.rfind('\n') {
        Some(nl) => clamped - nl,
        None => clamped + 1,
    };
    (line, col)
}
/// Maximum nested `(`, `[`, `{`, template `${`, and regex `(` depth allowed
/// before invoking `oxc_parser`.
const MAX_SYNTAX_DEPTH: usize = 256;

/// Maximum unbroken expression-operator chain length allowed per nesting frame.
const MAX_SYNTAX_CHAIN: usize = 256;

/// Maximum non-string, non-comment structural token count allowed before
/// invoking `oxc_parser`.
const MAX_SYNTAX_COMPLEXITY: usize = 32_768;

#[derive(Debug, Clone, Copy)]
struct SyntaxStats {
    max_depth: usize,
    max_chain: usize,
    complexity: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delim {
    Paren,
    ControlParen,
    Bracket,
    Brace,
    TemplateExpr,
}

#[derive(Debug, Clone, Copy)]
struct Frame {
    delim: Delim,
    chain_ops: usize,
}

fn is_unary_keyword(word: &[u8]) -> bool {
    matches!(word, b"typeof" | b"void" | b"await" | b"delete")
}

fn is_ident_start_or_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn keyword_allows_regex(word: &[u8]) -> bool {
    matches!(
        word,
        b"return"
            | b"throw"
            | b"case"
            | b"delete"
            | b"void"
            | b"typeof"
            | b"yield"
            | b"await"
            | b"in"
            | b"instanceof"
            | b"new"
            | b"of"
            | b"do"
            | b"else"
    )
}

fn skip_template_text(bytes: &[u8], i: &mut usize) -> bool {
    while let Some(&b) = bytes.get(*i) {
        *i += 1;
        match b {
            b'\\' => {
                if *i < bytes.len() {
                    *i += 1;
                }
            }
            b'`' => return false,
            b'$' if bytes.get(*i) == Some(&b'{') => {
                *i += 1;
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Linear-time JS/TS lexical pre-scanner that skips comments, string/template
/// literal text, and regex interiors while bounding syntactic nesting depth and
/// non-string structural complexity.
fn scan_regex(bytes: &[u8], mut j: usize, base_depth: usize) -> Option<(usize, usize)> {
    let mut in_class = false;
    let mut re_depth = 0usize;
    let mut max_re = 0usize;
    while let Some(&c) = bytes.get(j) {
        j += 1;
        match c {
            b'\\' => {
                let &next = bytes.get(j)?;
                if next == b'\n' || next == b'\r' {
                    return None;
                }
                j += 1;
            }
            b'[' => in_class = true,
            b']' => in_class = false,
            b'(' if !in_class => {
                re_depth += 1;
                max_re = max_re.max(re_depth);
                if base_depth + max_re > MAX_SYNTAX_DEPTH {
                    return Some((j, max_re));
                }
            }
            b')' if !in_class => re_depth = re_depth.saturating_sub(1),
            b'/' if !in_class => {
                while bytes.get(j).is_some_and(|&f| is_ident_start_or_cont(f) && f < 0x80) {
                    j += 1;
                }
                return Some((j, max_re));
            }
            b'\n' | b'\r' => return None,
            _ => {}
        }
    }
    None
}

fn scan_syntax(source: &str) -> SyntaxStats {
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut complexity = 0usize;
    let mut max_depth = 0usize;
    let mut max_chain = 0usize;
    let mut top_chain = 0usize;
    let mut unary_run = 0usize;
    let mut stack: Vec<Frame> = Vec::new();
    let mut regex_allowed = true;
    let mut prev_was_dot = false;
    let mut control_head = false;
    let mut prev_was_op = false;

    let bump_chain = |stack: &mut [Frame], top_chain: &mut usize, max_chain: &mut usize| {
        let slot = stack.last_mut().map_or(top_chain, |f| &mut f.chain_ops);
        *slot += 1;
        *max_chain = (*max_chain).max(*slot);
    };
    let reset_chain = |stack: &mut [Frame], top_chain: &mut usize| {
        let slot = stack.last_mut().map_or(top_chain, |f| &mut f.chain_ops);
        *slot = 0;
    };

    while max_depth <= MAX_SYNTAX_DEPTH
        && max_chain <= MAX_SYNTAX_CHAIN
        && complexity <= MAX_SYNTAX_COMPLEXITY
    {
        let Some(&b) = bytes.get(i) else { break };
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment: // ...
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while let Some(&c) = bytes.get(i) {
                i += 1;
                if c == b'\n' || c == b'\r' {
                    break;
                }
            }
            continue;
        }
        // Block comment: /* ... */
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while let Some(&c) = bytes.get(i) {
                if c == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Comments and whitespace do not separate a control keyword from
        // its header. Only its matching ')' starts a statement, not a call's.
        let control = std::mem::take(&mut control_head);
        let was_dot = prev_was_dot;
        let was_op = prev_was_op;
        let allow_re = regex_allowed;
        prev_was_dot = false;
        prev_was_op = false;
        regex_allowed = false;

        if b == b'\'' || b == b'"' {
            i += 1;
            while let Some(&c) = bytes.get(i) {
                i += 1;
                if c == b'\\' {
                    let crlf = bytes.get(i) == Some(&b'\r') && bytes.get(i + 1) == Some(&b'\n');
                    i = (i + if crlf { 2 } else { 1 }).min(bytes.len());
                } else if c == b || c == b'\n' || c == b'\r' {
                    break;
                }
            }
            complexity += 1;
            unary_run = 0;
        } else if b == b'`' {
            i += 1;
            complexity += 1;
            unary_run = 0;
            if skip_template_text(bytes, &mut i) {
                stack.push(Frame { delim: Delim::TemplateExpr, chain_ops: 0 });
                max_depth = max_depth.max(stack.len());
                regex_allowed = true;
            }
        } else if b == b'/' && allow_re && let Some((end, re_depth)) = scan_regex(bytes, i + 1, stack.len()) {
            max_depth = max_depth.max(stack.len() + re_depth);
            i = end;
            complexity += 1;
            unary_run = 0;
        } else if is_ident_start_or_cont(b) {
            let start = i;
            i += 1;
            while bytes.get(i).is_some_and(|&c| is_ident_start_or_cont(c)) {
                i += 1;
            }
            let word = bytes.get(start..i).unwrap_or_default();
            complexity += 1;
            unary_run = if !was_dot && is_unary_keyword(word) { unary_run + 1 } else { 0 };
            max_depth = max_depth.max(stack.len() + unary_run);
            control_head = !was_dot
                && (matches!(word, b"if" | b"while" | b"for" | b"with")
                    || (control && word == b"await"));
            regex_allowed = !was_dot && keyword_allows_regex(word);
        } else if matches!(b, b'(' | b'[' | b'{') {
            let delim = match b {
                b'(' if control => Delim::ControlParen,
                b'(' => Delim::Paren,
                b'[' => Delim::Bracket,
                _ => Delim::Brace,
            };
            i += 1;
            if matches!(b, b'(' | b'[') && !allow_re {
                bump_chain(&mut stack, &mut top_chain, &mut max_chain);
            }
            stack.push(Frame { delim, chain_ops: 0 });
            max_depth = max_depth.max(stack.len() + unary_run);
            complexity += 1;
            unary_run = 0;
            regex_allowed = true;
        } else if matches!(b, b')' | b']' | b'}') {
            i += 1;
            complexity += 1;
            unary_run = 0;
            let after_control =
                b == b')' && stack.last().is_some_and(|f| f.delim == Delim::ControlParen);
            let resume = if b == b'}' && stack.last().map(|f| f.delim) == Some(Delim::TemplateExpr)
            {
                stack.pop();
                true
            } else {
                let want = match b {
                    b')' => Delim::Paren,
                    b']' => Delim::Bracket,
                    _ => Delim::Brace,
                };
                if after_control || stack.last().map(|f| f.delim) == Some(want) {
                    stack.pop();
                }
                if b == b'}' {
                    reset_chain(&mut stack, &mut top_chain);
                }
                false
            };
            if resume && skip_template_text(bytes, &mut i) {
                stack.push(Frame { delim: Delim::TemplateExpr, chain_ops: 0 });
                max_depth = max_depth.max(stack.len());
                regex_allowed = true;
            } else {
                regex_allowed = after_control || (!resume && b == b'}');
            }
        } else if (b == b'+' || b == b'-') && bytes.get(i + 1) == Some(&b) {
            i += 2;
            complexity += 1;
            unary_run = 0;
        } else {
            i += 1;
            if b.is_ascii_punctuation() {
                complexity += 1;
                if matches!(b, b';' | b',') {
                    unary_run = 0;
                    reset_chain(&mut stack, &mut top_chain);
                } else if matches!(b, b'!' | b'~' | b'+' | b'-') && allow_re {
                    unary_run += 1;
                    max_depth = max_depth.max(stack.len() + unary_run);
                } else {
                    unary_run = 0;
                    if !was_op {
                        bump_chain(&mut stack, &mut top_chain, &mut max_chain);
                    }
                    prev_was_op = b != b'.';
                }
                prev_was_dot = b == b'.';
                regex_allowed = b != b'.';
            } else {
                prev_was_dot = was_dot;
                prev_was_op = was_op;
                regex_allowed = allow_re;
            }
        }
    }

    SyntaxStats {
        max_depth,
        max_chain,
        complexity,
    }
}
