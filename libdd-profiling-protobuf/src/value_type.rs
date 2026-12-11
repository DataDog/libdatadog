// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::{OPT_ZERO, Record, StringOffset, Value, WireType};
use std::io::{self, Write};

/// ValueType describes the semantics and measurement units of a value.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, Hash, PartialEq)]
#[cfg_attr(feature = "bolero", derive(bolero::generator::TypeGenerator))]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct ValueType {
    pub r#type: Record<StringOffset, 1, OPT_ZERO>,
    pub unit: Record<StringOffset, 2, OPT_ZERO>,
}

/// # Safety
/// The Default implementation will return all zero-representations.
unsafe impl Value for ValueType {
    const WIRE_TYPE: WireType = WireType::LengthDelimited;

    fn proto_len(&self) -> u64 {
        self.r#type.proto_len() + self.unit.proto_len()
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        self.r#type.encode(writer)?;
        self.unit.encode(writer)
    }
}

#[cfg(feature = "prost_impls")]
impl From<ValueType> for crate::prost_impls::ValueType {
    fn from(value: ValueType) -> Self {
        Self::from(&value)
    }
}

#[cfg(feature = "prost_impls")]
impl From<&ValueType> for crate::prost_impls::ValueType {
    fn from(value: &ValueType) -> Self {
        // If the prost file is regenerated, this may pick up new members.
        #[allow(clippy::needless_update)]
        Self {
            r#type: value.r#type.value.into(),
            unit: value.unit.value.into(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prost_impls;
    use prost::Message;

    fn test(value_type: &ValueType) {
        let prost_value_type = prost_impls::ValueType::from(value_type);
        assert_eq!(i64::from(value_type.r#type.value), prost_value_type.r#type);
        assert_eq!(i64::from(value_type.unit.value), prost_value_type.unit);

        let mut buffer = Vec::with_capacity(value_type.proto_len() as usize);
        prost_value_type.encode(&mut buffer).unwrap();
        value_type.encode(&mut buffer).unwrap();
        let roundtrip = prost_impls::ValueType::decode(buffer.as_slice()).unwrap();
        assert_eq!(prost_value_type, roundtrip);

        let mut buffer2 = Vec::with_capacity(prost_value_type.encoded_len());
        prost_value_type.encode(&mut buffer2).unwrap();
        let roundtrip2 = prost_impls::ValueType::decode(buffer2.as_slice()).unwrap();
        assert_eq!(roundtrip, roundtrip2);
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; safe-code encode plus prost decode")]
    #[test]
    fn roundtrip() {
        bolero::check!().with_type::<ValueType>().for_each(test);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::kani_proofs::check_len_matches_encode;

    /// `ValueType::proto_len` matches the bytes `encode` writes, for every field value, and is 0
    /// exactly for the default value type.
    #[kani::proof]
    #[kani::unwind(11)]
    fn value_type_len_matches_encode() {
        let value_type: ValueType = kani::any();
        check_len_matches_encode(&value_type);
        // Every field is `OPT_ZERO`, so an empty encoding means the default, which lets an
        // `OPT_ZERO` record of it drop it.
        assert_eq!(
            value_type.proto_len() == 0,
            value_type == ValueType::default()
        );
        kani::cover!(value_type == ValueType::default());
        kani::cover!(!value_type.r#type.value.is_zero() && !value_type.unit.value.is_zero());
    }
}
