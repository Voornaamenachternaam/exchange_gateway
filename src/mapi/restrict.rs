// src/mapi/restrict.rs
//
// MS-OXCDATA §2.12.3 — the `SRestriction` tree Outlook sends in
// `RopRestrict` (and embedded inside FastTransfer property sets) to filter
// contents tables (unread, flagged, search folders) and as the
// `lpRestriction` parameter of several ROPs.
//
// An `SRestriction` is a discriminated union over `RestrictionType`
// (§2.12.3.2). Each variant carries its typed payload. The codec is
// byte-exact against the spec, bounds-checked, and fail-closed: a truncated
// or self-referential tree is rejected with `DecodeError` rather than
// driving the client into an unbounded recursion.
//
// The decoder uses an explicit recursion budget so an attacker-supplied
// deeply-nested `resAnd`/`resOr` tree cannot blow the stack. The encoder is
// the inverse and round-trips for every variant exercised in the unit tests.

#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

use crate::mapi::data::{PropertyTag, PropertyValue};
use crate::mapi::rops::{Buf, DecodeError};

/// The `RestrictionType` discriminant (MS-OXCDATA §2.12.3.2.1). Each value
/// names an `SRestriction` arm; the wire order is `RestrictionType(1)` then
/// the arm payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RestrictionType {
    /// `resContent` (0x03): content property restriction.
    Content = 0x03,
    /// `resProperty` (0x04): relational property restriction.
    Property = 0x04,
    /// `resPropCompare` (0x05): two-property comparison restriction.
    CompareProperties = 0x05,
    /// `resBitMask` (0x06): bitwise restriction.
    BitMask = 0x06,
    /// `resSize` (0x07): size restriction.
    Size = 0x07,
    /// `resExist` (0x08): property existence restriction.
    Exist = 0x08,
    /// `resSubRestriction` (0x09): sub-object restriction.
    SubRestriction = 0x09,
    /// `resComment` (0x0A): comment restriction.
    Comment = 0x0A,
    /// `resCount` (0x0B): count restriction (used internally / by some
    /// providers; the gateway applies a best-effort interpretation).
    Count = 0x0B,
    /// `resAnd` (0x00): logical AND of child restrictions.
    And = 0x00,
    /// `resOr` (0x01): logical OR of child restrictions.
    Or = 0x01,
    /// `resNot` (0x02): logical NOT of a child restriction.
    Not = 0x02,
}

impl RestrictionType {
    /// Decode the 1-byte discriminant; an unknown value is rejected
    /// (fail-closed) so the parser cannot mis-slice the payload of an
    /// unrecognised arm.
    pub fn from_u8(v: u8) -> Result<Self, DecodeError> {
        Ok(match v {
            0x00 => Self::And,
            0x01 => Self::Or,
            0x02 => Self::Not,
            0x03 => Self::Content,
            0x04 => Self::Property,
            0x05 => Self::CompareProperties,
            0x06 => Self::BitMask,
            0x07 => Self::Size,
            0x08 => Self::Exist,
            0x09 => Self::SubRestriction,
            0x0A => Self::Comment,
            0x0B => Self::Count,
            _ => return Err(DecodeError::InvalidValue),
        })
    }
    pub const fn to_u8(self) -> u8 {
        self as u8
    }
}

/// Relational operator (`relop`, [MS-OXCDATA] §2.12.3.3 / §2.12.3.7.1) used
/// by `ContentRestriction`, `PropertyRestriction` and `SizeRestriction`. The
/// wire values are `LT=0x00, LE=0x01, GT=0x02, GE=0x03, EQ=0x04, NE=0x05`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelOp(pub u8);

impl RelOp {
    /// Less-than (`RELOP_LT`, 0x00).
    pub const LT: Self = Self(0);
    /// Less-than-or-equal (`RELOP_LE`, 0x01).
    pub const LE: Self = Self(1);
    /// Greater-than (`RELOP_GT`, 0x02).
    pub const GT: Self = Self(2);
    /// Greater-than-or-equal (`RELOP_GE`, 0x03).
    pub const GE: Self = Self(3);
    /// Equal (`RELOP_EQ`, 0x04).
    pub const EQ: Self = Self(4);
    /// Not-equal (`RELOP_NE`, 0x05).
    pub const NE: Self = Self(5);
    pub const fn from_u8(v: u8) -> Self {
        Self(v)
    }
    pub const fn to_u8(self) -> u8 {
        self.0
    }
}

/// Bit-mask operator (`BMR`, MS-OXCDATA §2.12.3.6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BitMaskRelOp {
    /// `BMR_EQZ` (0x00): the masked value equals zero.
    EqZero = 0x00,
    /// `BMR_NEZ` (0x01): the masked value is non-zero.
    NonZero = 0x01,
}

impl BitMaskRelOp {
    pub fn from_u8(v: u8) -> Result<Self, DecodeError> {
        Ok(match v {
            0x00 => Self::EqZero,
            0x01 => Self::NonZero,
            _ => return Err(DecodeError::InvalidValue),
        })
    }
    pub const fn to_u8(self) -> u8 {
        self as u8
    }
}

/// Size operator (`relop`, MS-OXCDATA §2.12.3.7.1) reused as the byte value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeRelOp(pub u8);

impl SizeRelOp {
    /// Reinterprets the byte as a `RelOp` (same encoding).
    pub const fn from_u8(v: u8) -> Self {
        Self(v)
    }
    pub const fn to_u8(self) -> u8 {
        self.0
    }
}

/// A content-match mode (`FuzzyLevel`, [MS-OXCDATA] §2.12.3.4.1). The wire
/// carries TWO 16-bit words: `FuzzyLevelLow` selects the match precision
/// (full-string / substring / prefix) and `FuzzyLevelHigh` carries the
/// ignore-case / ignore-nonspace / loose bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FuzzyLevel {
    /// `FuzzyLevelLow`: `FL_FULLSTRING` (0), `FL_SUBSTRING` (1) or
    /// `FL_PREFIX` (2).
    pub low: u16,
    /// `FuzzyLevelHigh`: a bitwise OR of `FL_IGNORECASE` (0x0001),
    /// `FL_IGNORENONSPACE` (0x0002) and `FL_LOOSE` (0x0004).
    pub high: u16,
}

impl FuzzyLevel {
    /// Full-string match (no flag bits).
    pub const FL_FULLSTRING: u16 = 0x0000;
    /// Substring match (FuzzyLevelLow bit 0x0001).
    pub const FL_SUBSTRING: u16 = 0x0001;
    /// Prefix match (FuzzyLevelLow bit 0x0002).
    pub const FL_PREFIX: u16 = 0x0002;
    /// Ignore case (FuzzyLevelHigh bit 0x0001).
    pub const FL_IGNORECASE: u16 = 0x0001;
    /// Ignore nonspacing characters (FuzzyLevelHigh bit 0x0002).
    pub const FL_IGNORENONSPACE: u16 = 0x0002;
    /// Loose match (FuzzyLevelHigh bit 0x0004).
    pub const FL_LOOSE: u16 = 0x0004;

    /// Build a level from the LOW word alone (the HIGH word is zero).
    pub const fn from_u16(v: u16) -> Self {
        Self { low: v, high: 0 }
    }
    /// Build a level from the two wire words.
    pub const fn from_wire(low: u16, high: u16) -> Self {
        Self { low, high }
    }
    /// The LOW word (match precision).
    pub const fn to_u16(self) -> u16 {
        self.low
    }
    /// Both wire words, in order.
    pub const fn to_wire(self) -> (u16, u16) {
        (self.low, self.high)
    }
}

/// Why an `SRestriction` could not be re-encoded in a requested string encoding
/// ([MS-OXCROPS] §2.2.4.5.1 `UseUnicode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestrictionEncodeError {
    /// A Unicode predicate value is not pure ASCII, so `UseUnicode = 0`
    /// (`PtypString8`/ASCII) cannot represent it without changing it.
    NotAsciiRepresentable,
}

/// An `SRestriction` tree (MS-OXCDATA §2.12.3). The discriminant `rt`
/// selects the arm; the matching payload carries the typed fields. Variable
/// arms hold an owned `Vec<SRestriction>` for the child list (AND/OR), a
/// single boxed child (NOT/Comment/SubRestriction), and a `PropertyValue`
/// for the comparison target.
#[derive(Debug, Clone, PartialEq)]
pub enum SRestriction {
    /// `resAnd` (§2.12.3.1): logical AND. Wire: `RestrictionType(1)=0x00`,
    /// `cRes(2 LE)` then `cRes` child `SRestriction`s.
    And(Vec<SRestriction>),
    /// `resOr` (§2.12.3.1): logical OR. Identical wire shape to AND with
    /// `RestrictionType=0x01`.
    Or(Vec<SRestriction>),
    /// `resNot` (§2.12.3.1): logical NOT. Wire: `RestrictionType(1)=0x02`,
    /// `cRes(2 LE)` reserved as `1`, then one child `SRestriction`.
    Not(Box<SRestriction>),
    /// `resContent` (§2.12.3.4): content match. Wire: `RestrictionType(1)=0x03`,
    /// `FuzzyLevelLow(2 LE)`, `FuzzyLevelHigh(2 LE)`, `PropertyTagContent(4)`
    /// (the tag to match against), `PropertyTagProperty(4)` (the TaggedValue's
    /// own tag; its id is ignored and its type MUST match the content tag),
    /// then the typed `PropertyValue` (propValue) decoded against the
    /// TaggedValue's tag.
    Content {
        fuzzy_level: FuzzyLevel,
        content_tag: PropertyTag,
        property_tag: PropertyTag,
        value: PropertyValue,
    },
    /// `resProperty` (§2.12.3.5): relational compare against a constant.
    /// Wire: `RestrictionType(1)=0x04`, `RelOp(1)`, `PropertyTag(4)`, then a
    /// `TaggedValue` — its own `PropertyTag(4)` (id ignored, type MUST match)
    /// followed by the typed `PropertyValue`.
    Property {
        relop: RelOp,
        tag: PropertyTag,
        value: PropertyValue,
    },
    /// `resPropCompare` (§2.12.3.6): compare two tags. Wire:
    /// `RestrictionType(1)=0x05`, `RelOp(1)`, `PropertyTagA(4)`,
    /// `PropertyTagB(4)`.
    CompareProperties {
        relop: RelOp,
        tag_a: PropertyTag,
        tag_b: PropertyTag,
    },
    /// `resBitMask` (§2.12.3.6.1): bitwise compare. Wire:
    /// `RestrictionType(1)=0x06`, `BitMaskRelOp(1)`, `PropertyTag(4)`,
    /// `Mask(4 LE)`.
    BitMask {
        rel_op: BitMaskRelOp,
        tag: PropertyTag,
        mask: u32,
    },
    /// `resSize` (§2.12.3.7): size compare. Wire: `RestrictionType(1)=0x07`,
    /// `SizeRelOp(1) + Reserved(3)`, `PropertyTag(4)`, `cb(4 LE)`.
    Size {
        relop: SizeRelOp,
        tag: PropertyTag,
        size: u32,
    },
    /// `resExist` (§2.12.3.8): existence. Wire: `RestrictionType(1)=0x08`,
    /// `Reserved(1+1)`, `PropertyTag(4)`.
    Exist { tag: PropertyTag },
    /// `resSubRestriction` (§2.12.3.9): sub-object restriction. Wire:
    /// `RestrictionType(1)=0x09`, `SubObject(1)` (0x0 = message, 0x1 = recips)
    /// , `PropertyTag(4)`, then the child `SRestriction`.
    SubRestriction {
        sub_object: u8,
        tag: PropertyTag,
        child: Box<SRestriction>,
    },
    /// `resComment` (§2.12.3.10): comment with optional restrictions.
    /// Wire: `RestrictionType(1)=0x0A`, `cValues(2 LE)` reserved, `cRes(2 LE)`,
    /// then `cRes` child `SRestriction`s.
    Comment { children: Vec<SRestriction> },
    /// `resCount` (§2.12.3.11): count restriction. Wire:
    /// `RestrictionType(1)=0x0B`, `Reserved(1+1)`, `PropertiesCount(4 LE)`,
    /// `PropertyCount(4 LE)`. Interpreted best-effort as a top-N; the
    /// gateway applies it to limit the matched row set.
    Count { count: u32 },
}

/// Max nesting depth for the recursive decoder. §2.12.3 trees are shallow in
/// practice (Outlook rarely nests AND/OR more than ~4 deep); a cap of 64 is
/// generous and bounds the stack a malicious client could force.
pub const MAX_RESTRICTION_DEPTH: u8 = 64;

/// The empty restriction — an `resAnd` over zero children — which trivially
/// matches every row. Used as the default state of a Table handle (no
/// restriction applied) so the matcher short-circuits to "all rows".
impl Default for SRestriction {
    fn default() -> Self {
        Self::And(Vec::new())
    }
}

/// Collect the property tags a restriction references, so a matcher applied
/// before `RopSetColumns` can still materialise the cells it needs. Recurses
/// into AND/OR/NOT/Sub/Comment. De-duplicated, preserving first-seen order.
/// The `default()` (empty `And`) references no tags, which the caller treats
/// as "match all rows".
pub fn restriction_referenced_tags(r: &SRestriction) -> Vec<PropertyTag> {
    fn go(r: &SRestriction, out: &mut Vec<PropertyTag>) {
        let push = |out: &mut Vec<PropertyTag>, tag: PropertyTag| {
            if !out.iter().any(|t| t.property_id == tag.property_id) {
                out.push(tag);
            }
        };
        match r {
            SRestriction::And(cs)
            | SRestriction::Or(cs)
            | SRestriction::Comment { children: cs } => {
                for c in cs {
                    go(c, out);
                }
            }
            SRestriction::Not(c) => go(c, out),
            SRestriction::Content { content_tag, .. } => push(out, *content_tag),
            SRestriction::Property { tag, .. } => push(out, *tag),
            SRestriction::CompareProperties { tag_a, tag_b, .. } => {
                push(out, *tag_a);
                push(out, *tag_b);
            }
            SRestriction::BitMask { tag, .. } | SRestriction::Size { tag, .. } => push(out, *tag),
            SRestriction::Exist { tag } => push(out, *tag),
            SRestriction::SubRestriction { tag, child, .. } => {
                push(out, *tag);
                go(child, out);
            }
            SRestriction::Count { .. } => {}
        }
    }
    let mut out = Vec::new();
    go(r, &mut out);
    out
}

/// `MultivalueFlag`: set in a property type when the property is an array
/// ([MS-OXCDATA] §2.11.1). A restriction's outer tag may be multivalue while
/// its TaggedValue carries the scalar base type (§2.12.5.1).
const MV_FLAG: u16 = 0x1000;
/// [MS-OXCDATA] §2.12.5.1 forbids the `MV_INSTANCE` (0x2000) marker on either
/// tag of a Property/Content restriction; it is NOT covered by `MV_FLAG`.
const MV_INSTANCE: u16 = 0x2000;

fn scalar_base_tag(tag: crate::mapi::data::PropertyTag) -> crate::mapi::data::PropertyTag {
    let raw = tag.property_type.to_u16();
    if raw & MV_FLAG != 0 {
        crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::from_u16(raw & !MV_FLAG),
            tag.property_id,
        )
    } else {
        tag
    }
}

/// §2.12.5.1: only the TYPE portion of the TaggedValue's tag is used (its
/// property id is ignored), and the two types MUST be equal after masking off
/// the MultivalueFlag. A mismatched pair made the decoder read the value with
/// the wrong width, so it is refused instead of producing a garbage value.
fn tagged_value_compatible(
    outer: crate::mapi::data::PropertyTag,
    inner: crate::mapi::data::PropertyTag,
) -> bool {
    let masked = |tag: crate::mapi::data::PropertyTag| {
        crate::mapi::data::PropertyType::from_u16(tag.property_type.to_u16() & !MV_FLAG)
    };
    masked(outer) == masked(inner)
}

impl SRestriction {
    /// Decode an `SRestriction` tree from the cursor, enforcing the recursion
    /// budget so a deeply-nested attacker tree fails closed.
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        Self::decode_depth(cur, MAX_RESTRICTION_DEPTH)
    }

    fn decode_depth(cur: &mut Buf<'_>, depth: u8) -> Result<Self, DecodeError> {
        if depth == 0 {
            return Err(DecodeError::InvalidValue);
        }
        let rt = RestrictionType::from_u8(cur.take_u8()?)?;
        Ok(match rt {
            RestrictionType::And | RestrictionType::Or => {
                let count = usize::from(cur.take_u16_le()?);
                let mut children = Vec::with_capacity(count.min(64));
                for _ in 0..count {
                    children.push(Self::decode_depth(cur, depth.saturating_sub(1))?);
                }
                if rt == RestrictionType::And {
                    Self::And(children)
                } else {
                    Self::Or(children)
                }
            }
            RestrictionType::Not => {
                let _cres = cur.take_u16_le()?;
                let child = Self::decode_depth(cur, depth.saturating_sub(1))?;
                Self::Not(Box::new(child))
            }
            RestrictionType::Content => {
                let low = cur.take_u16_le()?;
                let high = cur.take_u16_le()?;
                // [MS-OXCDATA] §2.12.4.1: `FuzzyLevelLow` is exactly
                // FL_FULLSTRING (0), FL_SUBSTRING (1) or FL_PREFIX (2). Any
                // other value is undefined; falling through to FULLSTRING
                // would silently select a different set than the client
                // asked for, so reject it at decode time.
                if low > FuzzyLevel::FL_PREFIX {
                    return Err(DecodeError::InvalidValue);
                }
                let fuzzy_level = FuzzyLevel::from_wire(low, high);
                let content_tag = PropertyTag::decode(cur)?;
                let property_tag = PropertyTag::decode(cur)?;
                if !tagged_value_compatible(content_tag, property_tag) {
                    return Err(DecodeError::InvalidValue);
                }
                // [MS-OXCDATA] §2.12.4.1: a multi-valued TaggedValue is not a
                // supported operand (the wire would carry an array count where
                // the scalar value begins).
                if property_tag.property_type.to_u16() & (MV_FLAG | MV_INSTANCE) != 0 {
                    return Err(DecodeError::InvalidValue);
                }
                // [MS-OXCDATA] §2.12.3.4.1: the value is typed by the
                // TaggedValue's OWN tag; the outer tag names the column.
                let value = PropertyValue::decode_row(cur, &property_tag)?;
                Self::Content {
                    fuzzy_level,
                    content_tag,
                    property_tag,
                    value,
                }
            }
            RestrictionType::Property => {
                let relop = RelOp::from_u8(cur.take_u8()?);
                let tag = PropertyTag::decode(cur)?;
                // The TaggedValue carries its own PropertyTag; only its TYPE
                // is used and it must match the outer type with the
                // MultivalueFlag masked off (§2.12.5.1).
                let tagged_tag = PropertyTag::decode(cur)?;
                if !tagged_value_compatible(tag, tagged_tag) {
                    return Err(DecodeError::InvalidValue);
                }
                // [MS-OXCDATA] §2.12.5.1: a multi-valued TaggedValue is NOT a
                // supported operand. Only a multi-valued PropTag compared to a
                // SINGLE-valued constant is supported; accepting the array
                // form made the encoder write a scalar tag in front of the
                // array count, which the client then read as the value.
                if tagged_tag.property_type.to_u16() & (MV_FLAG | MV_INSTANCE) != 0 {
                    return Err(DecodeError::InvalidValue);
                }
                let value = PropertyValue::decode_row(cur, &tagged_tag)?;
                Self::Property { relop, tag, value }
            }
            RestrictionType::CompareProperties => {
                let relop = RelOp::from_u8(cur.take_u8()?);
                let tag_a = PropertyTag::decode(cur)?;
                let tag_b = PropertyTag::decode(cur)?;
                Self::CompareProperties {
                    relop,
                    tag_a,
                    tag_b,
                }
            }
            RestrictionType::BitMask => {
                let rel_op = BitMaskRelOp::from_u8(cur.take_u8()?)?;
                let tag = PropertyTag::decode(cur)?;
                let mask = cur.take_u32_le()?;
                Self::BitMask { rel_op, tag, mask }
            }
            RestrictionType::Size => {
                let relop = SizeRelOp::from_u8(cur.take_u8()?);
                cur.take_bytes(3)?; // reserved
                let tag = PropertyTag::decode(cur)?;
                let size = cur.take_u32_le()?;
                Self::Size { relop, tag, size }
            }
            RestrictionType::Exist => {
                cur.take_u8()?; // reserved
                cur.take_u8()?; // reserved
                let tag = PropertyTag::decode(cur)?;
                Self::Exist { tag }
            }
            RestrictionType::SubRestriction => {
                let sub_object = cur.take_u8()?;
                let _reserved = cur.take_u8()?;
                let tag = PropertyTag::decode(cur)?;
                let child = Self::decode_depth(cur, depth.saturating_sub(1))?;
                Self::SubRestriction {
                    sub_object,
                    tag,
                    child: Box::new(child),
                }
            }
            RestrictionType::Comment => {
                let _cvalues = cur.take_u16_le()?;
                let count = usize::from(cur.take_u16_le()?);
                let mut children = Vec::with_capacity(count.min(64));
                for _ in 0..count {
                    children.push(Self::decode_depth(cur, depth.saturating_sub(1))?);
                }
                Self::Comment { children }
            }
            RestrictionType::Count => {
                cur.take_u8()?; // reserved
                cur.take_u8()?; // reserved
                let _props_count = cur.take_u32_le()?;
                let count = cur.take_u32_le()?;
                Self::Count { count }
            }
        })
    }

    /// Encode an `SRestriction` tree back to the wire form. Inverse of
    /// `decode`; round-trips for every arm exercised in tests.
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::And(children) => {
                out.push(RestrictionType::And.to_u8());
                let n = u16::try_from(children.len()).unwrap_or(u16::MAX);
                out.extend_from_slice(&n.to_le_bytes());
                for c in children {
                    c.encode(out);
                }
            }
            Self::Or(children) => {
                out.push(RestrictionType::Or.to_u8());
                let n = u16::try_from(children.len()).unwrap_or(u16::MAX);
                out.extend_from_slice(&n.to_le_bytes());
                for c in children {
                    c.encode(out);
                }
            }
            Self::Not(child) => {
                out.push(RestrictionType::Not.to_u8());
                out.extend_from_slice(&1u16.to_le_bytes());
                child.encode(out);
            }
            Self::Content {
                fuzzy_level,
                content_tag,
                property_tag,
                value,
            } => {
                out.push(RestrictionType::Content.to_u8());
                let (low, high) = fuzzy_level.to_wire();
                out.extend_from_slice(&low.to_le_bytes());
                out.extend_from_slice(&high.to_le_bytes());
                content_tag.encode(out);
                property_tag.encode(out);
                value.encode(out);
            }
            Self::Property { relop, tag, value } => {
                out.push(RestrictionType::Property.to_u8());
                out.push(relop.to_u8());
                tag.encode(out);
                // §2.12.3.5: the TaggedValue repeats the property id with the
                // SCALAR type. Writing the outer multivalue tag here made the
                // client read an array count where the value begins.
                scalar_base_tag(*tag).encode(out);
                value.encode(out);
            }
            Self::CompareProperties {
                relop,
                tag_a,
                tag_b,
            } => {
                out.push(RestrictionType::CompareProperties.to_u8());
                out.push(relop.to_u8());
                tag_a.encode(out);
                tag_b.encode(out);
            }
            Self::BitMask { rel_op, tag, mask } => {
                out.push(RestrictionType::BitMask.to_u8());
                out.push(rel_op.to_u8());
                tag.encode(out);
                out.extend_from_slice(&mask.to_le_bytes());
            }
            Self::Size { relop, tag, size } => {
                out.push(RestrictionType::Size.to_u8());
                out.push(relop.to_u8());
                out.extend_from_slice(&[0u8, 0u8, 0u8]); // reserved
                tag.encode(out);
                out.extend_from_slice(&size.to_le_bytes());
            }
            Self::Exist { tag } => {
                out.push(RestrictionType::Exist.to_u8());
                out.push(0u8); // reserved
                out.push(0u8); // reserved
                tag.encode(out);
            }
            Self::SubRestriction {
                sub_object,
                tag,
                child,
            } => {
                out.push(RestrictionType::SubRestriction.to_u8());
                out.push(*sub_object);
                out.push(0u8); // reserved
                tag.encode(out);
                child.encode(out);
            }
            Self::Comment { children } => {
                out.push(RestrictionType::Comment.to_u8());
                out.extend_from_slice(&0u16.to_le_bytes()); // cValues reserved
                let n = u16::try_from(children.len()).unwrap_or(u16::MAX);
                out.extend_from_slice(&n.to_le_bytes());
                for c in children {
                    c.encode(out);
                }
            }
            Self::Count { count } => {
                out.push(RestrictionType::Count.to_u8());
                out.push(0u8); // reserved
                out.push(0u8); // reserved
                out.extend_from_slice(&0u32.to_le_bytes()); // properties count
                out.extend_from_slice(&count.to_le_bytes());
            }
        }
    }

    /// Re-encode the tree in the string encoding the client asked for
    /// ([MS-OXCROPS] §2.2.4.5.1 `UseUnicode`): `true` selects `PtypString`
    /// (UTF-16), `false` selects `PtypString8` (ASCII). A restriction parsed
    /// from the opposite encoding is rewritten tag-for-tag and value-for-value
    /// so the returned `RestrictionData` matches the flag instead of echoing
    /// the bytes the client happened to send in `RopSetSearchCriteria`.
    pub fn encode_in_encoding(
        &self,
        out: &mut Vec<u8>,
        unicode: bool,
    ) -> Result<(), RestrictionEncodeError> {
        // [MS-OXCROPS] §2.2.4.5.1: `UseUnicode = 0` asks for ASCII strings. A
        // Unicode predicate that is not pure ASCII cannot be represented
        // without changing it, so refuse rather than emit invalid ASCII.
        if !unicode && !self.is_ascii_representable() {
            return Err(RestrictionEncodeError::NotAsciiRepresentable);
        }
        self.with_string_encoding(unicode).encode(out);
        Ok(())
    }

    /// True when every Unicode string value in the tree is pure ASCII, so the
    /// `UseUnicode = 0` (PtypString8/ASCII) response can represent it.
    fn is_ascii_representable(&self) -> bool {
        match self {
            Self::And(cs) | Self::Or(cs) => cs.iter().all(Self::is_ascii_representable),
            Self::Not(c) => c.is_ascii_representable(),
            Self::Content { value, .. } | Self::Property { value, .. } => match value {
                // Both string carriers must be pure ASCII: a `String8` value
                // the client sent can itself hold non-ASCII bytes, which a
                // PtypString8 (ASCII) response cannot represent.
                PropertyValue::String(s) | PropertyValue::String8(s) => s.is_ascii(),
                _ => true,
            },
            Self::SubRestriction { child, .. } => child.is_ascii_representable(),
            Self::Comment { children } => children.iter().all(Self::is_ascii_representable),
            _ => true,
        }
    }

    fn with_string_encoding(&self, unicode: bool) -> Self {
        use crate::mapi::data::PropertyType as T;
        let tag = |t: crate::mapi::data::PropertyTag| {
            let raw = t.property_type.to_u16();
            let base = raw & !MV_FLAG;
            let is_string = base == T::PTYP_STRING.to_u16() || base == T::PTYP_STRING8.to_u16();
            if is_string {
                // Preserve the multivalue flag: converting only the scalar form
                // left an outer 0x101E beside a Unicode inner value, a type
                // mismatch (§2.12.4.1).
                let converted = if unicode {
                    T::PTYP_STRING.to_u16()
                } else {
                    T::PTYP_STRING8.to_u16()
                };
                crate::mapi::data::PropertyTag::new(
                    crate::mapi::data::PropertyType::from_u16(converted | (raw & MV_FLAG)),
                    t.property_id,
                )
            } else {
                t
            }
        };
        let value = |v: &PropertyValue| match v {
            PropertyValue::String(s) if !unicode => PropertyValue::String8(s.clone()),
            PropertyValue::String8(s) if unicode => PropertyValue::String(s.clone()),
            other => other.clone(),
        };
        match self {
            Self::And(cs) => {
                Self::And(cs.iter().map(|c| c.with_string_encoding(unicode)).collect())
            }
            Self::Or(cs) => Self::Or(cs.iter().map(|c| c.with_string_encoding(unicode)).collect()),
            Self::Not(c) => Self::Not(Box::new(c.with_string_encoding(unicode))),
            Self::Content {
                fuzzy_level,
                content_tag,
                property_tag,
                value: v,
            } => Self::Content {
                fuzzy_level: *fuzzy_level,
                content_tag: tag(*content_tag),
                property_tag: tag(*property_tag),
                value: value(v),
            },
            Self::Property {
                relop,
                tag: t,
                value: v,
            } => Self::Property {
                relop: *relop,
                tag: tag(*t),
                value: value(v),
            },
            Self::CompareProperties {
                relop,
                tag_a,
                tag_b,
            } => Self::CompareProperties {
                relop: *relop,
                tag_a: tag(*tag_a),
                tag_b: tag(*tag_b),
            },
            Self::BitMask {
                rel_op,
                tag: t,
                mask,
            } => Self::BitMask {
                rel_op: *rel_op,
                tag: tag(*t),
                mask: *mask,
            },
            Self::Size {
                relop,
                tag: t,
                size,
            } => Self::Size {
                relop: *relop,
                tag: tag(*t),
                size: *size,
            },
            Self::Exist { tag: t } => Self::Exist { tag: tag(*t) },
            Self::SubRestriction {
                sub_object,
                tag: t,
                child,
            } => Self::SubRestriction {
                sub_object: *sub_object,
                tag: tag(*t),
                child: Box::new(child.with_string_encoding(unicode)),
            },
            Self::Comment { children } => Self::Comment {
                children: children
                    .iter()
                    .map(|c| c.with_string_encoding(unicode))
                    .collect(),
            },
            Self::Count { count } => Self::Count { count: *count },
        }
    }
}

/// A view the matcher consumes: a row of `(PropertyTag, PropertyValue)` cells
/// already materialised for a table's column set. The matcher does not fetch
/// properties — the dispatcher supplies the row's resolved cells (and the
/// per-well-known-tag fallback values) so matching is pure and async-free.
/// In tests this is spelled `CellForMatcher` to keep construction ergonomic.
pub struct CellForMatcher {
    pub tag: PropertyTag,
    pub value: PropertyValue,
    /// `Exist` presence, which is NOT the same as "carries a non-NULL value":
    /// `PR_ATTACH_DATA_BIN` can be arbitrarily large, so the converters put a
    /// typed NULL placeholder in the row and the bytes are read with
    /// `OpenStream`. That placeholder means "present, stream it", not "absent".
    pub present: bool,
}

impl CellForMatcher {
    /// A cell whose presence follows its value: a typed NULL is the absent
    /// marker the row builder emits for a property the converter could not
    /// answer.
    pub fn new(tag: PropertyTag, value: PropertyValue) -> Self {
        Self {
            present: !matches!(value, PropertyValue::Null),
            tag,
            value,
        }
    }

    /// A cell whose property EXISTS although its bytes are not materialised
    /// (streamable properties such as `PR_ATTACH_DATA_BIN`).
    pub fn streamed(tag: PropertyTag, value: PropertyValue) -> Self {
        Self {
            present: true,
            tag,
            value,
        }
    }
}

impl SRestriction {
    /// Evaluate the restriction against a row of materialised cells.
    /// Properties the row does not carry are treated as **absent** (Exist
    /// → false, Property/Content/BitMask/Size → false, CompareProperties →
    /// false): the gateway returns no rows for a restriction over a property
    /// the backend cannot serve, mirroring MAPI's "no value ⇒ match false"
    /// semantics. A materialised `PropertyValue::Null` cell IS that marker:
    /// the row builder emits one per tag the converter could not answer, so
    /// `Exist` tests [`CellForMatcher::present`], not merely the tag's
    /// presence in the column set (a restriction applied over a union column
    /// set always carries its own tag). Presence and value are separate for
    /// STREAMABLE properties: `PR_ATTACH_DATA_BIN` carries a typed NULL
    /// placeholder because the bytes are read with `OpenStream`, and
    /// [`CellForMatcher::streamed`] marks it present. The matcher is total: it
    /// never panics on a novel `PropertyValue::Opaque` payload — opaque bytes
    /// are compared by length only for the relational arms.
    pub fn matches(&self, row: &[CellForMatcher]) -> bool {
        match self {
            Self::And(children) => children.iter().all(|c| c.matches(row)),
            Self::Or(children) => children.iter().any(|c| c.matches(row)),
            Self::Not(child) => !child.matches(row),
            Self::Exist { tag } => row.iter().any(|c| c.present && c.tag.exist_compatible(tag)),
            Self::Property { relop, tag, value } => row
                .iter()
                .find(|c| c.tag.equivalent(tag))
                .is_some_and(|c| compare_relop(*relop, &c.value, value)),
            Self::Content {
                fuzzy_level,
                content_tag,
                value,
                ..
            } => row
                .iter()
                .find(|c| c.tag.equivalent(content_tag))
                .is_some_and(|c| content_match(fuzzy_level, &c.value, value)),
            Self::BitMask { rel_op, tag, mask } => row
                .iter()
                .find(|c| c.tag.equivalent(tag))
                .is_some_and(|c| bitmask_match(*rel_op, &c.value, *mask)),
            Self::Size { relop, tag, size } => row
                .iter()
                .find(|c| c.tag.equivalent(tag))
                .is_some_and(|c| size_match(relop, &c.value, *size)),
            // CompareProperties compares two of the ROW's own cells (not a
            // row vs a constant), so it is fully evaluable here.
            Self::CompareProperties {
                relop,
                tag_a,
                tag_b,
            } => {
                let a = row.iter().find(|c| c.tag.equivalent(tag_a));
                let b = row.iter().find(|c| c.tag.equivalent(tag_b));
                match (a, b) {
                    (Some(x), Some(y)) => compare_relop(*relop, &x.value, &y.value),
                    // an absent operand is not comparable, so no match (fail closed).
                    _ => false,
                }
            }
            // A Comment restriction wraps zero or more child restrictions
            // that MUST be applied (MS-OXCDATA 2.12.3.10): evaluate them with
            // AND semantics. The earlier "match all rows" branch silently
            // discarded the wrapped restrictions, so an Outlook search
            // folder carrying its predicate inside a Comment returned every row.
            Self::Comment { children } => children.iter().all(|c| c.matches(row)),
            // SubRestriction scopes a child to a message/recipient sub-object
            // the gateway does not separately materialise; we evaluate the
            // child against the flat row as a defensive best-effort (better
            // than match-all, which would over-include on a NOT child).
            Self::SubRestriction { child, .. } => child.matches(row),
            // Count is a top-N cardinality restriction the ROP-by-ROP path
            // cannot honour without a sort key; match-all keeps it non-empty
            // (a reject would empty the table for any restriction nesting a
            // Count, which Outlook does for search folders).
            Self::Count { .. } => true,
        }
    }
}

impl PropertyTag {
    /// Two tags name the same property when their ids are EQUAL.
    ///
    /// Property ids are exact: `0x0001..=0x7FFF` are the fixed `PidTag*` ids
    /// and `0x8000..=0xFFFE` are named-property LIDs, where the `0x8000` bit is
    /// PART of the id ([MS-OXPROPS] §1.3; see `mapi::namedprops`). Masking the
    /// high bit — the previous behaviour — made `PidLidHasPicture` (0x8015)
    /// indistinguishable from the unrelated `PidTag*` 0x0015 and let a
    /// restriction over a named property match a different, fixed-id property.
    /// Property type mismatch does NOT fail the match because Outlook issues
    /// `Exist`/`Property` restrictions with `PtypUnspecified`.
    fn equivalent(self, other: &Self) -> bool {
        self.property_id == other.property_id
    }

    /// Whether `self` (a restriction tag) may test `other` (a row cell) for
    /// EXISTENCE: same property id, and the types are compatible. A
    /// `PtypUnspecified` restriction (what Outlook sends for `Exist`) matches
    /// any type; two EXPLICIT tags must agree. This separates
    /// `PR_ATTACH_DATA_BIN (0x3701 PtypBinary)` from
    /// `PR_ATTACH_DATA_OBJ (0x3701 PtypObject)`, which share id 0x3701 and are
    /// told apart only by type — a contact photo is binary and must not answer
    /// an embedded-object existence query.
    fn exist_compatible(self, other: &Self) -> bool {
        use crate::mapi::data::PropertyType as PT;
        if self.property_id != other.property_id {
            return false;
        }
        let (st, ot) = (self.property_type, other.property_type);
        if st == PT::PTYP_UNSPECIFIED || ot == PT::PTYP_UNSPECIFIED || st == ot {
            return true;
        }
        // A string property is the SAME property whether it is read as Unicode
        // or ANSI: an `Exist` told to test `PtypString` must still match a cell
        // `SetColumns` projected as `PtypString8` (and vice versa). Without
        // this an EXISTING filename/photo would report absent purely because
        // the projected column type differs. `PtypBinary` and `PtypObject`
        // (which share id 0x3701) stay DISTINCT.
        let is_string = |t: PT| t == PT::PTYP_STRING || t == PT::PTYP_STRING8;
        is_string(st) && is_string(ot)
    }
}

/// `FuzzyLevelHigh` bit that requests a case-insensitive comparison
/// ([MS-OXCDATA] §2.12.3.4.1). It lives in the HIGH word, not the low one.
const FL_IGNORECASE: u16 = FuzzyLevel::FL_IGNORECASE;
const FL_IGNORENONSPACE: u16 = FuzzyLevel::FL_IGNORENONSPACE;
const FL_LOOSE: u16 = FuzzyLevel::FL_LOOSE;

fn fuzzy_ignore_case(fl: FuzzyLevel) -> bool {
    // FL_LOOSE implies case-insensitivity ([MS-OXCDATA] §2.12.4.1).
    fl.high & (FL_IGNORECASE | FL_LOOSE) != 0
}

pub(crate) fn fuzzy_ignore_nonspace(fl: FuzzyLevel) -> bool {
    fl.high & (FL_IGNORENONSPACE | FL_LOOSE) != 0
}

/// Decompose and drop combining marks so an accented letter matches its base
/// letter under FL_IGNORENONSPACE/FL_LOOSE.
fn fold_nonspace(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    s.nfd()
        .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
        .collect()
}

fn fuzzy_substring(fl: FuzzyLevel) -> bool {
    (fl.to_u16() & 0x0003) == FuzzyLevel::FL_SUBSTRING
}

fn fuzzy_prefix(fl: FuzzyLevel) -> bool {
    (fl.to_u16() & 0x0003) == FuzzyLevel::FL_PREFIX
}

fn compare_relop(relop: RelOp, lhs: &PropertyValue, rhs: &PropertyValue) -> bool {
    // Ordering is over the comparable scalar projections: i64 (Integer16/32/64,
    // Currency), f64 (Floating32/64, Time as FILETIME), bool (Boolean), and
    // string ord (String/String8). Time compares as i64 ticks. A type
    // mismatch between lhs and rhs ⇒ not comparable ⇒ false.
    let ord = scalar_ord(lhs, rhs);
    match relop.to_u8() {
        0 => ord.is_some_and(|o| o.is_lt()),
        1 => ord.is_some_and(|o| o.is_le()),
        2 => ord.is_some_and(|o| o.is_gt()),
        3 => ord.is_some_and(|o| o.is_ge()),
        4 => ord.is_some_and(|o| o.is_eq()),
        // NE must be fail-closed: a non-comparable pair (mismatched scalar
        // families or unordered NaN) does NOT match, even though the values
        // differ. The earlier `is_none_or` form returned true for every
        // incomparable pair, which over-inclusive-filtered (a PtypBoolean NE
        // a PtypInteger32 would match every row).
        5 => ord.is_some_and(|o| !o.is_eq()),
        _ => false,
    }
}

/// Three-way ordering among two scalar values. `None` means the values are
/// not comparable (different scalar families). Time (`PropertyValue::Time`)
/// is compared by its `u64` ticks so a Time vs Time restriction orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarOrd {
    Lt,
    Eq,
    Gt,
}

impl ScalarOrd {
    const fn is_lt(self) -> bool {
        matches!(self, Self::Lt)
    }
    const fn is_eq(self) -> bool {
        matches!(self, Self::Eq)
    }
    const fn is_gt(self) -> bool {
        matches!(self, Self::Gt)
    }
    const fn is_le(self) -> bool {
        matches!(self, Self::Lt | Self::Eq)
    }
    const fn is_ge(self) -> bool {
        matches!(self, Self::Gt | Self::Eq)
    }
}

pub fn scalar_ord(lhs: &PropertyValue, rhs: &PropertyValue) -> Option<ScalarOrd> {
    scalar_ord_impl(lhs, rhs)
}

/// Same comparison as [`scalar_ord`] but returning a standard
/// [`std::cmp::Ordering`], for sort callers that need to map incomparable
/// pairs to [`std::cmp::Ordering::Equal`]. Exposed so the table-sort path
/// (handler) does not duplicate the type-pair matrix that lives here.
pub fn scalar_ordering(lhs: &PropertyValue, rhs: &PropertyValue) -> Option<std::cmp::Ordering> {
    scalar_ord_impl(lhs, rhs).map(|o| match o {
        ScalarOrd::Lt => std::cmp::Ordering::Less,
        ScalarOrd::Eq => std::cmp::Ordering::Equal,
        ScalarOrd::Gt => std::cmp::Ordering::Greater,
    })
}

fn scalar_ord_impl(lhs: &PropertyValue, rhs: &PropertyValue) -> Option<ScalarOrd> {
    use PropertyValue as V;
    let ord = match (lhs, rhs) {
        (V::Integer16(a), V::Integer16(b)) => i64::from(*a).cmp(&i64::from(*b)),
        (V::Integer32(a), V::Integer32(b)) => i64::from(*a).cmp(&i64::from(*b)),
        (V::Integer64(a), V::Integer64(b)) => a.cmp(b),
        (V::Currency(a), V::Currency(b)) => a.cmp(b),
        (V::Boolean(a), V::Boolean(b)) => a.cmp(b),
        (V::Floating32(a), V::Floating32(b)) => a.partial_cmp(b)?,
        (V::Floating64(a), V::Floating64(b)) => a.partial_cmp(b)?,
        (V::Time(a), V::Time(b)) => a.cmp(b),
        (V::String(a), V::String(b)) => a.cmp(b),
        (V::String8(a), V::String8(b)) => a.cmp(b),
        // Mixed integer scalars flatten to i64 for comparison so a PtypInteger32
        // left side and PtypInteger64 right side still order.
        (V::Integer16(a), V::Integer32(b)) => i64::from(*a).cmp(&i64::from(*b)),
        (V::Integer32(a), V::Integer16(b)) => i64::from(*a).cmp(&i64::from(*b)),
        (V::Integer16(a), V::Integer64(b)) => i64::from(*a).cmp(b),
        (V::Integer64(a), V::Integer16(b)) => a.cmp(&i64::from(*b)),
        (V::Integer32(a), V::Integer64(b)) => i64::from(*a).cmp(b),
        (V::Integer64(a), V::Integer32(b)) => a.cmp(&i64::from(*b)),
        // String vs String8: compare as str, LEFT to RIGHT. A single
        // combined pattern bound the operands differently per alternative,
        // so the String8-on-the-left case compared rhs to lhs and reversed
        // LT/LE/GT/GE (EQ was unaffected).
        (V::String(a), V::String8(b)) => a.as_str().cmp(b.as_str()),
        (V::String8(a), V::String(b)) => a.as_str().cmp(b.as_str()),
        _ => return None,
    };
    Some(match ord {
        std::cmp::Ordering::Less => ScalarOrd::Lt,
        std::cmp::Ordering::Equal => ScalarOrd::Eq,
        std::cmp::Ordering::Greater => ScalarOrd::Gt,
    })
}

fn content_match(fl: &FuzzyLevel, lhs: &PropertyValue, rhs: &PropertyValue) -> bool {
    use PropertyValue as V;
    // [MS-OXCDATA] §2.12.4.1: `FuzzyLevelLow` (FULLSTRING/SUBSTRING/PREFIX)
    // applies to BINARY properties too — only the high-word modifiers are
    // string-only. Byte equality/prefix/substring, no case folding.
    if let (V::Binary(a), V::Binary(b)) = (lhs, rhs) {
        if fuzzy_substring(*fl) {
            return bytes_contains(a, b);
        }
        if fuzzy_prefix(*fl) {
            return a.starts_with(b);
        }
        return a == b;
    }
    let (lh, rh) = match (lhs, rhs) {
        (V::String(a), V::String(b)) => (a.clone(), b.clone()),
        (V::String8(a), V::String8(b)) => (a.clone(), b.clone()),
        (V::String(a), V::String8(b)) => (a.clone(), b.clone()),
        (V::String8(a), V::String(b)) => (a.clone(), b.clone()),
        _ => return false,
    };
    let ignore = fuzzy_ignore_case(*fl);
    let (lh, rh) = if fuzzy_ignore_nonspace(*fl) {
        (fold_nonspace(&lh), fold_nonspace(&rh))
    } else {
        (lh, rh)
    };
    if fuzzy_substring(*fl) {
        return str_contains(&lh, &rh, ignore);
    }
    if fuzzy_prefix(*fl) {
        return str_starts_with(&lh, &rh, ignore);
    }
    // FL_FULLSTRING (default)
    str_eq(&lh, &rh, ignore)
}

fn str_eq(a: &str, b: &str, ignore: bool) -> bool {
    if ignore {
        // Unicode-aware case folding (str::to_lowercase) so a FL_IGNORECASE
        // match folds non-ASCII letters ("cafe" == "CAFÉ"). MAPI/JMAP strings
        // are UTF-8/SMP, so ASCII-only folding would miss accents.
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

fn str_contains(haystack: &str, needle: &str, ignore: bool) -> bool {
    if needle.is_empty() {
        return true;
    }
    if ignore {
        haystack.to_lowercase().contains(&needle.to_lowercase())
    } else {
        haystack.contains(needle)
    }
}

fn str_starts_with(haystack: &str, needle: &str, ignore: bool) -> bool {
    if ignore {
        haystack.to_lowercase().starts_with(&needle.to_lowercase())
    } else {
        haystack.starts_with(needle)
    }
}

/// Byte-substring test for a BINARY `ContentRestriction`
/// ([MS-OXCDATA] §2.12.4.1). Uses a linear-time substring search so a large
/// needle against a large cell cannot be driven quadratic.
fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    // A linear-time (Two-Way) substring search. The previous Horspool scan
    // compared the whole needle at every offset whose LAST byte matched, which
    // an attacker-chosen calendar UID (all `a`, needle `a…ab`) can arrange to
    // be O(haystack * needle) per row. `memmem` bounds it to O(haystack +
    // needle) and allocates nothing.
    memchr::memmem::find(haystack, needle).is_some()
}

fn bitmask_match(rel_op: BitMaskRelOp, lhs: &PropertyValue, mask: u32) -> bool {
    let v = match lhs {
        PropertyValue::Integer32(v) => u32::from_ne_bytes(v.to_ne_bytes()),
        PropertyValue::Integer64(v) => u32::try_from(v & 0xFFFF_FFFF).unwrap_or_default(),
        PropertyValue::Integer16(v) => u32::from_ne_bytes(i32::from(*v).to_ne_bytes()),
        PropertyValue::Boolean(b) => u32::from(*b),
        _ => return false,
    };
    let masked = v & mask;
    match rel_op {
        BitMaskRelOp::EqZero => masked == 0,
        BitMaskRelOp::NonZero => masked != 0,
    }
}

fn property_wire_size(v: &PropertyValue) -> Option<u64> {
    use PropertyValue as V;
    Some(match v {
        V::Null => 0,
        V::Boolean(_) => 1,
        V::Integer16(_) => 2,
        V::Integer32(_) | V::Floating32(_) => 4,
        // A PtypErrorCode is the SERIALIZATION error for a property the server
        // cannot return (a streamed attachment payload is `NotEnoughMemory`),
        // NOT the property's value: its four bytes say nothing about the real
        // size, so the size is UNKNOWN and must never satisfy a Size
        // restriction (a 10 KiB attachment would otherwise match `Size EQ 4`).
        V::ErrorCode(_) => return None,
        V::Integer64(_) | V::Time(_) | V::Currency(_) | V::Floating64(_) => 8,
        V::Guid(_) => 16,
        V::Binary(b) => b.len() as u64,
        // PtypString wires as a NUL(0x0000)-terminated UTF-16 stream: the
        // on-wire size is the UTF-16 byte count plus the 2-byte terminator.
        V::String(s) => u64::try_from(s.encode_utf16().count())
            .unwrap_or(u64::MAX)
            .saturating_mul(2)
            .saturating_add(2),
        // PtypString8 wires as a NUL-byte-terminated byte stream.
        V::String8(s) => u64::try_from(s.len()).unwrap_or(u64::MAX).saturating_add(1),
        // Opaque payloads and multivalue rows are not size-comparable here.
        _ => return None,
    })
}

fn size_match(relop: &SizeRelOp, lhs: &PropertyValue, size: u32) -> bool {
    let Some(v) = property_wire_size(lhs) else {
        return false;
    };
    // The byte-relop discriminant is the RelOp encoding from §2.12.3.3:
    // 0=LT, 1=LE, 2=GT, 3=GE, 4=EQ, 5=NE.
    // resSize compares the property's serialized WIRE size, not its scalar
    // value, so `Size EQ 4` matches every PtypInteger32 regardless of the
    // integer it holds (MS-OXDATA 2.12.3.7).
    match relop.to_u8() {
        0 => v < u64::from(size),  // LT
        1 => v <= u64::from(size), // LE
        2 => v > u64::from(size),  // GT
        3 => v >= u64::from(size), // GE
        4 => v == u64::from(size), // EQ
        5 => v != u64::from(size), // NE
        _ => false,
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]
mod tests;
