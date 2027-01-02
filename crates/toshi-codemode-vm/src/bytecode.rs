//! Stack bytecode. Branches and function entries use absolute instruction offsets.
use oxc_ast::ast::{BinaryOperator, UnaryOperator};
mod link;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Location {
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Clone)]
pub(crate) enum Constant {
    Text(String),
    Number(f64),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Function {
    pub entry: u32,
    pub source: u32,
    pub arrow: bool,
    pub asynchronous: bool,
    pub name: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Test {
    Truthy,
    Falsy,
    Present,
    Defined,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Store {
    Init,
    Assign,
    Const,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PropSite {
    pub key: u32,
    pub ic: u32,
}

/// Original instruction count and peak stack growth for a numeric local update.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Update {
    Compound,
    Prefix,
    Postfix,
}

impl Update {
    pub fn steps(self, discard: bool) -> u32 {
        (match self {
            Self::Compound => 4,
            Self::Prefix => 5,
            Self::Postfix => 7,
        }) + u32::from(discard)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Op {
    Constant(u32),
    Undefined,
    Null,
    Boolean(bool),
    Hole,
    Global(u32, bool),
    Unbound,
    This,
    Callee,
    Closure(u32),
    Argument(u32),
    Rest(u32),
    /// Script entry. Standalone helper validation expects this before the jump.
    Enter,
    /// Function or linked script entry, relative to the frame base.
    Locals(u16),
    ClearLocals(u16, u16),
    InitVar(u16),
    GetLocal(u16),
    // Each replaces only the first GetLocal; the original tail remains
    // executable when the VM has to single-step through a boundary.
    AddLocalI8(u16, i8, Update, bool),
    AddLocals(u16, u16),
    GetLocal2(u16, u16),
    LessLocalJump(u16, u16, u32),
    LessLocalConstJump(u16, u32, u32),
    GetPropLocal(u16, PropSite),
    SetLocal(u16, Store),
    Capture(bool),
    Exit,
    /// Copy the current lexical environment; update the loop's continue root when active.
    Fork(bool),
    Declare(bool),
    /// Address a captured binding by parent hops and environment slot.
    Read(u16, u16),
    Write(u16, u16, Store),
    MissingBinding,
    Pop,
    Dup,
    Swap,
    DropPair,
    Unary(UnaryOperator),
    Binary(BinaryOperator),
    Stringify,
    Array,
    Append,
    Spread,
    Object,
    ObjectCap(u16),
    Merge,
    Define,
    /// Like SetProp, but leave the object rather than the assigned value.
    DefineProp(PropSite),
    Get,
    /// Retain base and key below the value for a compound assignment.
    GetKeep,
    GetMethod,
    GetProp(PropSite),
    GetMethodProp(PropSite),
    SetProp(PropSite),
    SaveOldProp,
    Set,
    Delete,
    TemplateRaw,
    /// Move the third operand to the top for a destructuring store.
    Rotate,
    /// Preserve the original value below the reference for a postfix update.
    SaveOld,
    /// Read a destructured field and exclude the key from the rest copy.
    Take,
    Slice(u32),
    Iterable,
    RequireObject,
    Call,
    /// Receiver and callee followed by this many stack arguments.
    CallN(u16),
    Return,
    Throw,
    Jump(u32),
    Branch(Test, u32),
    Guard(bool, u32),
    Loop(u32, u32),
    EndLoop,
    Next(u32),
    Break(u32),
    Continue(u32),
    Catch(u32),
    Finally(u32),
    Leave,
    RunFinally(u32),
    Resume,
    Await,
    Construct,
    ConstructN(u16),
    Tick(u32),
    Constructor(Option<u32>),
}

const _: () = assert!(size_of::<Op>() <= 12);

#[derive(Debug, Clone, Default)]
pub(crate) struct Chunk {
    pub locals: u16,
    pub prop_sites: u32,
    pub code: Vec<Op>,
    /// Start PC of each run of identical source positions.
    pub locations: Vec<(u32, Location)>,
    pub pool: Vec<Constant>,
    pub functions: Vec<Function>,
}
