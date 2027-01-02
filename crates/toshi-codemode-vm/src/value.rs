//! Copyable execution values. Heap references never escape the VM that owns them.
use crate::{ConsoleLevel, Label};
mod atoms;
mod nanbox;
mod storage;
pub(crate) use nanbox::RawValue;
pub(crate) use storage::{ObjectFields, ValueVec, Values};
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
    Resolver(Id),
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

impl ProtoId {
    pub(crate) const ALL: &[Self] = &[
        Self::Object,
        Self::Array,
        Self::String,
        Self::Number,
        Self::Map,
        Self::Uint8Array,
    ];
}
impl PromiseMethod {
    pub(crate) const ALL: &[Self] = &[
        Self::Then,
        Self::Catch,
        Self::Finally,
        Self::Resolve,
        Self::Reject,
        Self::All,
        Self::AllSettled,
        Self::Race,
        Self::Any,
        Self::WithResolvers,
        Self::Try,
        Self::FromAsync,
    ];
}
impl ConsoleLevel {
    pub(crate) const ALL: &[Self] = &[Self::Log, Self::Info, Self::Warn, Self::Error];
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct InlineStr {
    bytes: [u8; 6],
    len: u8,
}

impl InlineStr {
    pub fn len(self) -> usize {
        self.len as usize
    }
    pub fn push(&mut self, s: &str) {
        let start = self.len as usize;
        self.bytes[start..start + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len() as u8;
    }
    pub fn value(self) -> Value {
        if self.len == 0 {
            Value::atom(Atom::Empty)
        } else {
            Value::new(Kind::Inline(self))
        }
    }
    pub fn as_str(&self) -> &str {
        // Only constructed from complete UTF-8 strings or their raw encoding.
        std::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }
}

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
    Inline(InlineStr),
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
    pub fn inline_str(s: &str) -> Option<Self> {
        if s.is_empty() {
            return Some(Self::atom(Atom::Empty));
        }
        let mut bytes = [0; 6];
        bytes.get_mut(..s.len())?.copy_from_slice(s.as_bytes());
        Some(Self::new(Kind::Inline(InlineStr {
            bytes,
            len: s.len() as u8,
        })))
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
            | Kind::Native(Native::Tool(i) | Native::Server(i) | Native::Resolver(i)) => Some(i),
            _ => None,
        }
    }
    pub fn nullish(self) -> bool {
        matches!(self.kind, Kind::Null | Kind::Undefined)
    }
    pub fn string(self) -> bool {
        matches!(self.kind, Kind::Static(_) | Kind::Inline(_) | Kind::Text(_))
    }
}

#[test]
fn raw_numbers() {
    for n in [
        0.,
        -0.,
        f64::MIN,
        f64::MAX,
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::from_bits(1),
        -f64::from_bits(1),
    ] {
        let raw = RawValue::encode(Kind::Number(Num(n)));
        assert!(raw.is_number());
        assert_eq!(raw.as_number().to_bits(), n.to_bits());
        assert_eq!(raw.id(), None);
    }
    for bits in [
        0x7ff0_0000_0000_0001,
        0xfff0_0000_0000_0001,
        0x7ff8_1234_5678_9abc,
        0xfff8_0000_0000_0000,
        u64::MAX,
    ] {
        let raw = RawValue::number(f64::from_bits(bits));
        assert!(raw.is_number() && raw.as_number().is_nan());
        assert_eq!(raw.as_number().to_bits(), 0x7ff8_0000_0000_0000);
        assert_eq!(raw.id(), None);
    }
}

#[test]
fn raw_tags() {
    fn check(kind: Kind) {
        let raw = RawValue::encode(kind);
        assert!(!raw.is_number());
        assert_eq!(raw.kind(), kind);
        assert_eq!(raw.id(), Value::new(kind).id());
    }
    let id = u32::MAX - 1;
    for kind in [
        Kind::Uninitialized,
        Kind::Hole,
        Kind::Undefined,
        Kind::Null,
        Kind::Bool(false),
        Kind::Native(Native::Console),
        Kind::Native(Native::CodeMode),
        Kind::Native(Native::Define),
        Kind::Native(Native::Promise),
        Kind::Native(Native::Tools),
        Kind::Native(Native::Mcp),
        Kind::Native(Native::Push),
        Kind::Native(Native::Number),
        Kind::Native(Native::String),
        Kind::Native(Native::Boolean),
        Kind::Native(Native::Array),
        #[cfg(feature = "indirect-eval")]
        Kind::Native(Native::Eval),
        Kind::Text(id),
        Kind::Array(id),
        Kind::Object(id),
        Kind::Function(id),
        Kind::Promise(id),
        Kind::Host(id),
        Kind::Map(id),
        Kind::Set(id),
        Kind::RegExp(id),
        Kind::Date(id),
        Kind::Url(id),
        Kind::UrlSearchParams(id),
        Kind::Uint8Array(id),
        Kind::Iterator(id),
        Kind::Native(Native::Server(id)),
        Kind::Native(Native::Tool(id)),
        Kind::Native(Native::Resolver(id)),
        Kind::Bool(true),
    ] {
        check(kind);
    }
    for &v in Atom::ALL {
        check(Kind::Static(v));
    }
    for &v in Bi::ALL {
        check(Kind::Native(Native::Builtin(v)));
    }
    for &v in ProtoId::ALL {
        check(Kind::Native(Native::Prototype(v)));
    }
    for &v in PromiseMethod::ALL {
        check(Kind::Native(Native::PromiseMethod(v)));
    }
    for &v in ConsoleLevel::ALL {
        check(Kind::Native(Native::Log(v)));
    }
    for &v in ErrorKind::ALL {
        check(Kind::Native(Native::Error(v)));
    }
}
