// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

/// Implements the raw-discriminant conversions for a fieldless C-ABI enum
/// received by value across the FFI boundary.
///
/// A C caller can pass any bit pattern as an enum argument, and a discriminant
/// that is not a declared variant is undefined behavior in Rust as soon as the
/// value crosses the boundary typed as the enum. FFI entry points therefore
/// take a raw `u32` instead and validate it with the generated [`TryFrom`]
/// before constructing the enum; the generated [`From`] turns a variant back
/// into its raw value (tests, constructors that set tag fields).
///
/// Every variant must be a unit variant; explicit and non-contiguous
/// discriminants are supported because each arm compares against the
/// variant's own converted value rather than a literal.
///
/// ```
/// # use libdd_common_ffi::impl_c_enum_conversions;
/// #[repr(C)]
/// #[derive(Debug, PartialEq)]
/// pub enum Example {
///     A = 0,
///     B = 3,
/// }
/// impl_c_enum_conversions!(Example: A, B);
///
/// assert_eq!(Example::try_from(0), Ok(Example::A));
/// assert_eq!(Example::try_from(3), Ok(Example::B));
/// assert_eq!(Example::try_from(1), Err(1));
/// ```
#[macro_export]
macro_rules! impl_c_enum_conversions {
    ($enum_ty:ident : $($variant:ident),+ $(,)?) => {
        impl From<$enum_ty> for u32 {
            fn from(value: $enum_ty) -> u32 {
                value as u32
            }
        }

        impl TryFrom<u32> for $enum_ty {
            type Error = u32;

            fn try_from(value: u32) -> core::result::Result<Self, Self::Error> {
                Ok(match value {
                    $(v if v == u32::from(Self::$variant) => Self::$variant,)+
                    v => return Err(v),
                })
            }
        }
    };
}
