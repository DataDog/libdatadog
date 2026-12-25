// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! HTTP response type for `libdd-http-client`.

/// An HTTP response received from the server.
#[derive(Debug)]
pub struct HttpResponse {
    /// HTTP status code (e.g. 200, 404, 503).
    pub(crate) status_code: u16,
    /// Response headers as a list of (name, value) pairs.
    pub(crate) headers: Vec<(String, String)>,
    /// Response body bytes.
    pub(crate) body: bytes::Bytes,
}

impl HttpResponse {
    /// Returns the HTTP status code.
    #[inline]
    pub fn status_code(&self) -> u16 {
        self.status_code
    }

    /// Returns the response headers as a slice of (name, value) pairs.
    ///
    /// Values are decoded as UTF-8; invalid UTF-8 bytes are replaced with U+FFFD.
    #[inline]
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// Returns the response body bytes.
    #[inline]
    pub fn body(&self) -> &bytes::Bytes {
        &self.body
    }
}

/// Decodes a response header value as documented on [`HttpResponse::headers`].
pub(crate) fn decode_header_value(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore = "no unsafe in path; pure response struct field checks")]
    #[test]
    fn fields_accessible() {
        let resp = HttpResponse {
            status_code: 200,
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: bytes::Bytes::from_static(b"{\"ok\":true}"),
        };
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.headers.len(), 1);
        assert_eq!(resp.headers[0].0, "content-type");
        assert_eq!(resp.headers[0].1, "application/json");
        assert_eq!(resp.body.as_ref(), b"{\"ok\":true}");
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure response struct field checks")]
    #[test]
    fn empty_response() {
        let resp = HttpResponse {
            status_code: 204,
            headers: vec![],
            body: bytes::Bytes::new(),
        };
        assert_eq!(resp.status_code, 204);
        assert!(resp.headers.is_empty());
        assert!(resp.body.is_empty());
    }

    #[cfg_attr(miri, ignore = "no unsafe in path; pure debug formatting check")]
    #[test]
    fn debug_includes_status() {
        let resp = HttpResponse {
            status_code: 404,
            headers: vec![],
            body: bytes::Bytes::new(),
        };
        assert!(format!("{resp:?}").contains("404"));
    }
}
