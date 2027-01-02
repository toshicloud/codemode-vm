//! Negative quiet NaNs are reserved for tagged values. Only this module
//! constructs the bits; no enum discriminant is reinterpreted as memory.
use super::*;

const NEG_QNAN_BASE: u64 = 0xfff8_0000_0000_0000;
const SHIFT: u32 = 44;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawValue(u64);
const _: () = assert!(size_of::<RawValue>() == 8);

impl RawValue {
    #[inline]
    pub fn number(n: f64) -> Self {
        Self(if n.is_nan() {
            0x7ff8_0000_0000_0000
        } else {
            n.to_bits()
        })
    }

    #[inline]
    pub fn is_number(self) -> bool {
        self.0 < NEG_QNAN_BASE
    }

    #[inline]
    pub fn as_number(self) -> f64 {
        f64::from_bits(self.0)
    }

    // All arena references occupy the top contiguous band of tags.
    #[inline]
    pub fn id(self) -> Option<Id> {
        (self.0 >= Self::tag(64, 0).0).then_some(self.0 as Id)
    }

    #[inline]
    pub fn object(self) -> Option<Id> {
        (self.0 >> SHIFT == Self::tag(66, 0).0 >> SHIFT).then_some(self.0 as Id)
    }

    #[inline]
    pub fn array(self) -> Option<Id> {
        (self.0 >> SHIFT == Self::tag(65, 0).0 >> SHIFT).then_some(self.0 as Id)
    }

    #[inline]
    pub fn function(self) -> Option<Id> {
        (self.0 >> SHIFT == Self::tag(67, 0).0 >> SHIFT).then_some(self.0 as Id)
    }

    const fn tag(tag: u64, payload: u32) -> Self {
        Self(NEG_QNAN_BASE | (tag << SHIFT) | payload as u64)
    }

    pub const UNINITIALIZED: Self = Self::tag(0, 0);
    pub const HOLE: Self = Self::tag(1, 0);

    #[inline]
    pub fn encode(kind: Kind) -> Self {
        match kind {
            Kind::Number(Num(n)) => Self::number(n),
            Kind::Uninitialized => Self::tag(0, 0),
            Kind::Hole => Self::HOLE,
            Kind::Undefined => Self::tag(2, 0),
            Kind::Null => Self::tag(3, 0),
            Kind::Bool(v) => Self::tag(4, v as u32),
            Kind::Static(v) => Self::tag(5, v as u32),
            Kind::Inline(InlineStr {
                bytes: [a, b, c, d, e, f],
                len,
            }) => {
                // Six bytes overlap the low tag nibble, so reserve tags 32..=47.
                let tag = if len == 6 { 32 } else { 23 + u64::from(len) };
                Self(Self::tag(tag, 0).0 | u64::from_le_bytes([a, b, c, d, e, f, 0, 0]))
            }
            Kind::Native(native) => Self::native(native),
            Kind::Text(v) => Self::tag(64, v),
            Kind::Array(v) => Self::tag(65, v),
            Kind::Object(v) => Self::tag(66, v),
            Kind::Function(v) => Self::tag(67, v),
            Kind::Promise(v) => Self::tag(68, v),
            Kind::Host(v) => Self::tag(69, v),
            Kind::Map(v) => Self::tag(70, v),
            Kind::Set(v) => Self::tag(71, v),
            Kind::RegExp(v) => Self::tag(72, v),
            Kind::Date(v) => Self::tag(73, v),
            Kind::Url(v) => Self::tag(74, v),
            Kind::UrlSearchParams(v) => Self::tag(75, v),
            Kind::Uint8Array(v) => Self::tag(76, v),
            Kind::Iterator(v) => Self::tag(77, v),
        }
    }

    #[inline]
    fn native(native: Native) -> Self {
        match native {
            Native::Console => Self::tag(6, 0),
            Native::CodeMode => Self::tag(7, 0),
            Native::Define => Self::tag(8, 0),
            Native::Promise => Self::tag(9, 0),
            Native::Tools => Self::tag(10, 0),
            Native::Mcp => Self::tag(11, 0),
            Native::Push => Self::tag(12, 0),
            Native::Number => Self::tag(13, 0),
            Native::String => Self::tag(14, 0),
            Native::Boolean => Self::tag(15, 0),
            Native::Array => Self::tag(16, 0),
            #[cfg(feature = "indirect-eval")]
            Native::Eval => Self::tag(17, 0),
            Native::Builtin(v) => Self::tag(18, v as u32),
            Native::Prototype(v) => Self::tag(19, v as u32),
            Native::PromiseMethod(v) => Self::tag(20, v as u32),
            Native::Log(v) => Self::tag(21, v as u32),
            Native::Error(v) => Self::tag(22, v as u32),
            Native::Server(v) => Self::tag(80, v),
            Native::Tool(v) => Self::tag(81, v),
            Native::Resolver(v) => Self::tag(82, v),
        }
    }
    #[inline]
    pub fn kind(self) -> Kind {
        if self.is_number() {
            return Kind::Number(Num(self.as_number()));
        }
        self.tagged_kind()
    }

    #[inline]
    fn tagged_kind(self) -> Kind {
        let id = self.0 as Id;
        match (self.0 >> SHIFT) & 127 {
            0 => Kind::Uninitialized,
            1 => Kind::Hole,
            2 => Kind::Undefined,
            3 => Kind::Null,
            4 => Kind::Bool(id != 0),
            5 => Kind::Static(Atom::ALL[id as usize]),
            6 => Kind::Native(Native::Console),
            7 => Kind::Native(Native::CodeMode),
            8 => Kind::Native(Native::Define),
            9 => Kind::Native(Native::Promise),
            10 => Kind::Native(Native::Tools),
            11 => Kind::Native(Native::Mcp),
            12 => Kind::Native(Native::Push),
            13 => Kind::Native(Native::Number),
            14 => Kind::Native(Native::String),
            15 => Kind::Native(Native::Boolean),
            16 => Kind::Native(Native::Array),
            #[cfg(feature = "indirect-eval")]
            17 => Kind::Native(Native::Eval),
            18 => Kind::Native(Native::Builtin(Bi::ALL[id as usize])),
            19 => Kind::Native(Native::Prototype(ProtoId::ALL[id as usize])),
            20 => Kind::Native(Native::PromiseMethod(PromiseMethod::ALL[id as usize])),
            21 => Kind::Native(Native::Log(ConsoleLevel::ALL[id as usize])),
            22 => Kind::Native(Native::Error(ErrorKind::ALL[id as usize])),
            tag @ (24..=28 | 32..=47) => {
                let [a, b, c, d, e, f, _, _] = self.0.to_le_bytes();
                let (len, last) = if tag >= 32 {
                    (6, f)
                } else {
                    (tag as u8 - 23, 0)
                };
                Kind::Inline(InlineStr {
                    bytes: [a, b, c, d, e, last],
                    len,
                })
            }
            64 => Kind::Text(id),
            65 => Kind::Array(id),
            66 => Kind::Object(id),
            67 => Kind::Function(id),
            68 => Kind::Promise(id),
            69 => Kind::Host(id),
            70 => Kind::Map(id),
            71 => Kind::Set(id),
            72 => Kind::RegExp(id),
            73 => Kind::Date(id),
            74 => Kind::Url(id),
            75 => Kind::UrlSearchParams(id),
            76 => Kind::Uint8Array(id),
            77 => Kind::Iterator(id),
            80 => Kind::Native(Native::Server(id)),
            81 => Kind::Native(Native::Tool(id)),
            82 => Kind::Native(Native::Resolver(id)),
            _ => unreachable!("invalid internal value tag"),
        }
    }
}

#[test]
fn inline_payload_does_not_overlap_reference_tags() {
    for s in ["a", "ab", "abc", "abcd", "abcde", "abcdef", "ééé", "ab😀"] {
        let v = Value::inline_str(s).unwrap();
        let raw = RawValue::encode(v.kind);
        let mut payload = [0; 8];
        payload[..s.len()].copy_from_slice(s.as_bytes());
        let tag = if s.len() == 6 {
            2 << 48
        } else {
            (23 + s.len() as u64) << SHIFT
        };
        assert_eq!(raw.0, NEG_QNAN_BASE | tag | u64::from_le_bytes(payload));
        assert_eq!(raw.kind(), v.kind);
        assert!(raw.id().is_none());
    }
    assert!(Value::inline_str("1234567").is_none());
}
