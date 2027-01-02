//! Copyable execution values. Heap references never escape the VM that owns them.
use crate::{ConsoleLevel, Label};
mod atoms;
mod builtins;
pub(crate) use atoms::{Atom, ErrorKind};
pub(crate) use builtins::{BuiltinId as Bi, Family};

pub(crate) type Id = u32;

#[derive(Debug, Clone, Copy, PartialEq, Hash)]
pub(crate) enum Native {
    Console,
    CodeMode,
    Define,
    #[cfg(feature = "indirect-eval")]
    Eval,
    Builtin(Bi),
    Prototype(ProtoId),
    Promise,
    PromiseMethod(PromiseMethod),
    PromiseResolve(Id, u32),
    PromiseReject(Id, u32),
    Tools,
    Mcp,
    Server(Id),
    Tool(Id),
    Log(ConsoleLevel),
    Push,
    Number,
    String,
    Boolean,
    Array,
    Error(ErrorKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ProtoId {
    Object,
    Array,
    String,
    Number,
    Map,
    Uint8Array,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PromiseMethod {
    Then,
    Catch,
    Finally,
    Resolve,
    Reject,
    All,
    AllSettled,
    Race,
    Any,
    WithResolvers,
    Try,
    // Internal aggregation mode, not exposed as a Promise property.
    FromAsync,
}

// Keep the full IEEE-754 value, but require only the alignment of an arena ID.
// This lets Kind fit in three words and leaves a fourth for provenance.
// Destructure by value: never take a reference to the packed field.
#[repr(Rust, packed(4))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Num(pub f64);

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Uninitialized,
    Hole,
    Undefined,
    Null,
    Bool(bool),
    Number(Num),
    Static(Atom),
    Text(Id),
    Array(Id),
    Object(Id),
    Function(Id),
    Promise(Id),
    Host(Id),
    Map(Id),
    Set(Id),
    RegExp(Id),
    Date(Id),
    Url(Id),
    UrlSearchParams(Id),
    Uint8Array(Id),
    Iterator(Id),
    Native(Native),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Value {
    pub kind: Kind,
    pub label: Label,
}

const _: () = assert!(size_of::<Value>() == 16);
const _: () = assert!(size_of::<Native>() <= 12);

impl Value {
    pub const UNDEFINED: Self = Self::new(Kind::Undefined);
    pub const fn new(kind: Kind) -> Self {
        Self {
            kind,
            label: Label::TRUSTED_LOCAL,
        }
    }
    pub const fn atom(atom: Atom) -> Self {
        Self::new(Kind::Static(atom))
    }
    pub fn number(n: f64) -> Self {
        Self::new(Kind::Number(Num(n)))
    }
    pub fn tagged(mut self, label: Label) -> Self {
        self.label = self.label.join(label);
        self
    }
    pub fn id(self) -> Option<Id> {
        match self.kind {
            Kind::Host(i)
            | Kind::Iterator(i)
            | Kind::Map(i)
            | Kind::Set(i)
            | Kind::RegExp(i)
            | Kind::Date(i)
            | Kind::Url(i)
            | Kind::UrlSearchParams(i)
            | Kind::Uint8Array(i)
            | Kind::Text(i)
            | Kind::Array(i)
            | Kind::Object(i)
            | Kind::Function(i)
            | Kind::Promise(i)
            | Kind::Native(
                Native::Tool(i)
                | Native::Server(i)
                | Native::PromiseResolve(i, _)
                | Native::PromiseReject(i, _),
            ) => Some(i),
            _ => None,
        }
    }
    pub fn nullish(self) -> bool {
        matches!(self.kind, Kind::Null | Kind::Undefined)
    }
    pub fn string(self) -> bool {
        matches!(self.kind, Kind::Static(_) | Kind::Text(_))
    }
}

#[test]
fn tagging_preserves_full_width_payloads() {
    let label = Label::SECRET.join(Label::UNTRUSTED_EXTERNAL);
    for bits in [(-0.0_f64).to_bits(), 0x7ff8_1234_5678_9abc, u64::MAX] {
        let value = Value::number(f64::from_bits(bits)).tagged(label);
        let Kind::Number(Num(n)) = value.kind else {
            panic!()
        };
        assert_eq!(n.to_bits(), bits);
        assert_eq!(value.label, label);
    }
    let id = u32::MAX - 1;
    for native in [
        Native::PromiseResolve(id, u32::MAX),
        Native::PromiseReject(id, u32::MAX),
    ] {
        let value = Value::new(Kind::Native(native)).tagged(label);
        assert_eq!(value.kind, Kind::Native(native));
        assert_eq!(value.id(), Some(id));
        assert_eq!(value.label, label);
    }
}
