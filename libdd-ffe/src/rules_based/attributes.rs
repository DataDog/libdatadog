// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::{borrow::Cow, fmt::Write, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::rules_based::Str;

/// Attribute for evaluation context. See `From` implementations for initialization.
#[derive(Debug, Clone, PartialEq, PartialOrd, derive_more::From, Serialize, Deserialize)]
#[from(f64, bool, Str, String, &str, Arc<str>, Arc<String>, Cow<'_, str>)]
pub struct Attribute(AttributeImpl);
#[derive(Debug, Clone, PartialEq, PartialOrd, Serialize, Deserialize, derive_more::From)]
#[serde(untagged)]
enum AttributeImpl {
    #[from]
    Number(f64),
    #[from(forward)]
    String(Str),
    #[from]
    Boolean(bool),
    #[from(ignore)]
    Null,
}

impl Attribute {
    pub(crate) fn is_null(&self) -> bool {
        self == &Attribute(AttributeImpl::Null)
    }

    /// Try coercing attribute to a number.
    ///
    /// Number attributes are returned as is. For string attributes, we try to parse them into a
    /// number.
    pub(crate) fn coerce_to_number(&self) -> Option<f64> {
        match &self.0 {
            AttributeImpl::Number(v) => Some(*v),
            AttributeImpl::String(s) => s.parse().ok(),
            _ => None,
        }
    }

    /// Try coercing attribute to a string.
    ///
    /// String attributes are returned as is. Number and boolean attributes are converted to string.
    pub(crate) fn coerce_to_string(&self) -> Option<Cow<'_, str>> {
        match &self.0 {
            AttributeImpl::String(s) => Some(Cow::Borrowed(s)),
            AttributeImpl::Number(v) => Some(Cow::Owned(v.to_string())),
            AttributeImpl::Boolean(v) => Some(Cow::Borrowed(if *v { "true" } else { "false" })),
            AttributeImpl::Null => None,
        }
    }

    /// Calls `f` with the string that [`Self::coerce_to_string`] returns, without allocating for
    /// a number whose string fits [`NUMBER_BUFFER_LEN`] bytes.
    pub(crate) fn with_coerced_string<R>(&self, f: impl FnOnce(&str) -> R) -> Option<R> {
        match &self.0 {
            AttributeImpl::Number(v) => {
                let mut buffer = NumberBuffer::default();
                match write!(buffer, "{v}") {
                    Ok(()) => Some(f(buffer.as_str())),
                    Err(_) => Some(f(&v.to_string())),
                }
            }
            _ => self.coerce_to_string().map(|s| f(&s)),
        }
    }

    pub(crate) fn as_str(&self) -> Option<&Str> {
        match self {
            Attribute(AttributeImpl::String(s)) => Some(s),
            _ => None,
        }
    }
}

/// Holds the decimal string of integers up to 2^53 and of most numbers with a fraction; longer
/// strings (such as `1e300`, which `Display` writes without an exponent) are allocated.
const NUMBER_BUFFER_LEN: usize = 32;

#[derive(Default)]
struct NumberBuffer {
    bytes: [u8; NUMBER_BUFFER_LEN],
    len: usize,
}

impl NumberBuffer {
    fn as_str(&self) -> &str {
        // `write_str` only appends whole `&str`s, so the bytes are valid UTF-8.
        self.bytes
            .get(..self.len)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }
}

impl std::fmt::Write for NumberBuffer {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(std::fmt::Error)?;
        self.bytes
            .get_mut(self.len..end)
            .ok_or(std::fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

#[cfg(feature = "pyo3")]
mod pyo3_impl {
    use super::*;

    use pyo3::{
        Borrowed,
        exceptions::PyTypeError,
        prelude::*,
        types::{PyBool, PyFloat, PyInt, PyString},
    };

    /// Convert Python value to Attribute.
    ///
    /// The following types are currently supported:
    /// - `str`
    /// - `int`
    /// - `float`
    /// - `bool`
    /// - `NoneType`
    ///
    /// Note that nesting is not currently supported and will throw an error.
    impl<'a, 'py> FromPyObject<'a, 'py> for Attribute {
        type Error = PyErr;

        #[inline]
        fn extract(value: Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
            if let Ok(s) = value.cast::<PyString>() {
                return Ok(Attribute(AttributeImpl::String(s.to_cow()?.into())));
            }
            // In Python, Bool inherits from Int, so it must be checked first here.
            if let Ok(s) = value.cast::<PyBool>() {
                return Ok(Attribute(AttributeImpl::Boolean(s.is_true())));
            }
            if let Ok(s) = value.cast::<PyFloat>() {
                return Ok(Attribute(AttributeImpl::Number(s.value())));
            }
            if let Ok(s) = value.cast::<PyInt>() {
                return Ok(Attribute(AttributeImpl::Number(s.extract::<f64>()?)));
            }
            if value.is_none() {
                return Ok(Attribute(AttributeImpl::Null));
            }
            Err(PyTypeError::new_err("invalid type for attribute"))
        }
    }
}
