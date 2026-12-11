// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use super::{OPT_ZERO, Record, StringOffset, Value, WireType};
use std::io::{self, Write};

/// A label includes additional context for this sample. It can include things
/// like a thread id, allocation size, etc.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[cfg_attr(feature = "bolero", derive(bolero::generator::TypeGenerator))]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct Label {
    /// An annotation for a sample, e.g. "allocation_size".
    pub key: Record<StringOffset, 1, OPT_ZERO>,
    /// At most, one of the str and num should be used.
    pub str: Record<StringOffset, 2, OPT_ZERO>,
    /// At most, one of the str and num should be used.
    pub num: Record<i64, 3, OPT_ZERO>,

    // todo: if we don't use num_unit, then we can save 8 bytes--4 from
    //       num_unit plus 4 from padding.
    /// Should only be present when num is present.
    /// Specifies the units of num.
    /// Use arbitrary string (for example, "requests") as a custom count unit.
    /// If no unit is specified, consumer may apply heuristic to deduce it.
    pub num_unit: Record<StringOffset, 4, OPT_ZERO>,
}

/// # Safety
/// The Default implementation will return all zero-representations.
unsafe impl Value for Label {
    const WIRE_TYPE: WireType = WireType::LengthDelimited;

    fn proto_len(&self) -> u64 {
        self.key.proto_len()
            + self.str.proto_len()
            + self.num.proto_len()
            + self.num_unit.proto_len()
    }

    fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        self.key.encode(writer)?;
        self.str.encode(writer)?;
        self.num.encode(writer)?;
        self.num_unit.encode(writer)
    }
}

#[cfg(feature = "prost_impls")]
impl From<Label> for crate::prost_impls::Label {
    fn from(label: Label) -> Self {
        Self::from(&label)
    }
}

#[cfg(feature = "prost_impls")]
impl From<&Label> for crate::prost_impls::Label {
    fn from(label: &Label) -> Self {
        // If the prost file is regenerated, this may pick up new members.
        #[allow(clippy::needless_update)]
        Self {
            key: label.key.value.into(),
            str: label.str.value.into(),
            num: label.num.value,
            num_unit: label.num_unit.value.into(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prost_impls;
    use prost::Message;

    #[cfg_attr(miri, ignore = "no unsafe in path; safe-code encode plus prost decode")]
    #[test]
    fn roundtrip() {
        fn test(label: &Label) {
            let mut buffer = Vec::new();
            let prost_label = prost_impls::Label::from(label);
            assert_eq!(i64::from(label.key.value), prost_label.key);
            assert_eq!(i64::from(label.str.value), prost_label.str);
            assert_eq!(label.num.value, prost_label.num);
            assert_eq!(i64::from(label.num_unit.value), prost_label.num_unit);

            label.encode(&mut buffer).unwrap();
            let roundtrip = prost_impls::Label::decode(buffer.as_slice()).unwrap();
            assert_eq!(prost_label, roundtrip);

            // This doesn't need to strictly be true, but it currently it is
            // true and makes testing easier.
            let mut buffer2 = Vec::new();
            prost_label.encode(&mut buffer2).unwrap();
            let roundtrip2 = prost_impls::Label::decode(buffer2.as_slice()).unwrap();
            assert_eq!(roundtrip, roundtrip2);
        }

        bolero::check!().with_type::<Label>().for_each(test);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::kani_proofs::check_len_matches_encode;

    /// `Label::proto_len` matches the bytes `encode` writes, for every field value, and is 0
    /// exactly for the default label.
    #[kani::proof]
    #[kani::unwind(11)]
    fn label_len_matches_encode() {
        let label: Label = kani::any();
        check_len_matches_encode(&label);
        // Every field is `OPT_ZERO`, so an empty encoding means the default, which lets an
        // `OPT_ZERO` record of it drop it.
        assert_eq!(label.proto_len() == 0, label == Label::default());
        kani::cover!(label == Label::default());
        kani::cover!(
            !label.key.value.is_zero()
                && !label.str.value.is_zero()
                && label.num.value != 0
                && !label.num_unit.value.is_zero()
        );
    }
}
