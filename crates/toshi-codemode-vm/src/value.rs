//! Copyable execution values. Heap references never escape the VM that owns them.
use crate::{ConsoleLevel, Label};
pub(crate) type Id = u32;

#[derive(Debug, Clone, Copy, PartialEq, Hash)]
pub(crate) enum Native {
    Console,
    CodeMode,
    Define,
    #[cfg(feature = "indirect-eval")]
    Eval,
    Builtin(&'static str),
    Prototype(&'static str),
    Promise,
    PromiseMethod(&'static str),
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
    Error(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Uninitialized,
    Hole,
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    Static(&'static str),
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

impl Value {
    pub const UNDEFINED: Self = Self::new(Kind::Undefined);
    pub const fn new(kind: Kind) -> Self {
        Self {
            kind,
            label: Label::TRUSTED_LOCAL,
        }
    }
    pub fn number(n: f64) -> Self {
        Self::new(Kind::Number(n))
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
