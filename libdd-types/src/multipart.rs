// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use bytes::Bytes;

/// A single part in a multipart form-data payload.
#[derive(Debug, Clone)]
pub struct MultipartPart {
    /// The field name for this part.
    pub name: String,
    /// The part's data.
    pub data: Bytes,
    /// Optional filename for this part.
    pub filename: Option<String>,
    /// Optional MIME content type (e.g. `"application/json"`).
    pub content_type: Option<String>,
}

impl MultipartPart {
    /// Create a new multipart part with the given field name and data.
    pub fn new(name: impl Into<String>, data: impl Into<Bytes>) -> Self {
        Self {
            name: name.into(),
            data: data.into(),
            filename: None,
            content_type: None,
        }
    }

    /// Set the filename for this part.
    pub fn filename(mut self, filename: impl Into<String>) -> Self {
        self.filename = Some(filename.into());
        self
    }

    /// Set the MIME content type for this part.
    pub fn content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = Some(content_type.into());
        self
    }
}

const BOUNDARY: &str = "------------------------dd_multipart_boundary";

/// Encoded multipart form-data payload ready for use as an HTTP request body.
///
/// Stored as framing chunks interleaved with the parts' data, which is shared rather than copied.
/// Sending the chunks in order yields the encoded payload.
#[derive(Debug)]
pub struct MultipartFormData {
    chunks: Vec<Bytes>,
    len: usize,
}

impl MultipartFormData {
    /// Encode the given parts into a multipart form-data payload.
    pub fn encode(parts: Vec<MultipartPart>) -> Self {
        let mut chunks = Vec::with_capacity(parts.len().saturating_mul(2).saturating_add(1));
        // A part's closing CRLF shares a chunk with the next part's framing.
        let mut framing: Vec<u8> = Vec::new();
        let mut len = 0usize;

        for part in parts {
            framing.extend_from_slice(b"--");
            framing.extend_from_slice(BOUNDARY.as_bytes());
            framing.extend_from_slice(b"\r\n");

            // Content-Disposition header
            framing.extend_from_slice(b"Content-Disposition: form-data; name=\"");
            framing.extend_from_slice(part.name.as_bytes());
            framing.extend_from_slice(b"\"");
            if let Some(filename) = &part.filename {
                framing.extend_from_slice(b"; filename=\"");
                framing.extend_from_slice(filename.as_bytes());
                framing.extend_from_slice(b"\"");
            }
            framing.extend_from_slice(b"\r\n");

            // Content-Type header (if specified)
            if let Some(ct) = &part.content_type {
                framing.extend_from_slice(b"Content-Type: ");
                framing.extend_from_slice(ct.as_bytes());
                framing.extend_from_slice(b"\r\n");
            }

            // Blank line separating headers from body
            framing.extend_from_slice(b"\r\n");

            len = len.saturating_add(framing.len());
            chunks.push(Bytes::from(core::mem::take(&mut framing)));

            if !part.data.is_empty() {
                len = len.saturating_add(part.data.len());
                chunks.push(part.data);
            }
            framing.extend_from_slice(b"\r\n");
        }

        // Final boundary
        framing.extend_from_slice(b"--");
        framing.extend_from_slice(BOUNDARY.as_bytes());
        framing.extend_from_slice(b"--\r\n");
        len = len.saturating_add(framing.len());
        chunks.push(Bytes::from(framing));

        Self { chunks, len }
    }

    /// The Content-Type header value for this multipart payload.
    pub fn content_type(&self) -> String {
        format!("multipart/form-data; boundary={BOUNDARY}")
    }

    /// Total length in bytes of the encoded payload.
    pub fn content_length(&self) -> usize {
        self.len
    }

    /// The chunks of the encoded payload, in order.
    pub fn chunks(&self) -> &[Bytes] {
        &self.chunks
    }

    /// Consume this payload and return its chunks, in order.
    pub fn into_chunks(self) -> Vec<Bytes> {
        self.chunks
    }

    /// Consume this payload and return the encoded body as one contiguous buffer, copying every
    /// part's data. Prefer [`MultipartFormData::into_chunks`] for large payloads.
    pub fn into_body(self) -> Vec<u8> {
        let mut body = Vec::with_capacity(self.len);
        for chunk in &self.chunks {
            body.extend_from_slice(chunk);
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore = "pure multipart body formatting; no unsafe in path")]
    #[test]
    fn encode_single_text_field() {
        let form = MultipartFormData::encode(vec![MultipartPart::new("field", b"value".to_vec())]);

        let body = String::from_utf8(form.into_body()).unwrap();
        assert!(body.contains("Content-Disposition: form-data; name=\"field\""));
        assert!(body.contains("value"));
        assert!(body.contains(&format!("--{BOUNDARY}--")));
    }

    #[cfg_attr(miri, ignore = "pure multipart body formatting; no unsafe in path")]
    #[test]
    fn encode_with_filename_and_content_type() {
        let form = MultipartFormData::encode(vec![
            MultipartPart::new("file", b"data".to_vec())
                .filename("test.bin")
                .content_type("application/octet-stream"),
        ]);

        let body = String::from_utf8(form.into_body()).unwrap();
        assert!(body.contains("filename=\"test.bin\""));
        assert!(body.contains("Content-Type: application/octet-stream"));
    }

    #[cfg_attr(miri, ignore = "pure multipart body formatting; no unsafe in path")]
    #[test]
    fn encode_multiple_parts() {
        let form = MultipartFormData::encode(vec![
            MultipartPart::new("metadata", br#"{"id":"123"}"#.to_vec())
                .content_type("application/json"),
            MultipartPart::new("file", vec![0xDE, 0xAD, 0xBE, 0xEF])
                .filename("data.bin")
                .content_type("application/octet-stream"),
        ]);

        let body = form.into_body();
        let body_str = String::from_utf8_lossy(&body);

        // Both parts present
        assert!(body_str.contains("name=\"metadata\""));
        assert!(body_str.contains("name=\"file\""));
        assert!(body_str.contains("filename=\"data.bin\""));
    }

    /// The previous, contiguous encoder.
    fn reference_encode(parts: &[MultipartPart]) -> Vec<u8> {
        let mut body = Vec::new();
        for part in parts {
            body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
            body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{}\"", part.name).as_bytes(),
            );
            if let Some(filename) = &part.filename {
                body.extend_from_slice(format!("; filename=\"{filename}\"").as_bytes());
            }
            body.extend_from_slice(b"\r\n");
            if let Some(ct) = &part.content_type {
                body.extend_from_slice(format!("Content-Type: {ct}\r\n").as_bytes());
            }
            body.extend_from_slice(b"\r\n");
            body.extend_from_slice(&part.data);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
        body
    }

    fn sample_parts() -> Vec<Vec<MultipartPart>> {
        vec![
            vec![],
            vec![MultipartPart::new("a", &b"x"[..])],
            vec![MultipartPart::new("empty", Vec::new())],
            vec![
                MultipartPart::new("f", vec![0u8, 1, 2, 255])
                    .filename("data.bin")
                    .content_type("application/octet-stream"),
            ],
            vec![
                MultipartPart::new("metadata", &br#"{"id":"123"}"#[..])
                    .content_type("application/json"),
                MultipartPart::new("empty-between", Bytes::new()).filename("e"),
                MultipartPart::new("file", vec![7u8; 10_000]).filename("big.bin"),
            ],
        ]
    }

    #[cfg_attr(miri, ignore = "pure multipart body formatting; no unsafe in path")]
    #[test]
    fn chunked_encoding_matches_the_contiguous_encoding_byte_for_byte() {
        for parts in sample_parts() {
            let expected = reference_encode(&parts);
            let form = MultipartFormData::encode(parts);
            assert_eq!(form.content_length(), expected.len());
            let concatenated: Vec<u8> = form.chunks().iter().flat_map(|c| c.to_vec()).collect();
            assert_eq!(concatenated, expected);
            assert_eq!(form.into_body(), expected);
        }
    }

    #[cfg_attr(miri, ignore = "pure multipart body formatting; no unsafe in path")]
    #[test]
    fn part_data_is_shared_not_copied() {
        let data = Bytes::from(vec![9u8; 4096]);
        let form = MultipartFormData::encode(vec![MultipartPart::new("f", data.clone())]);
        assert!(
            form.chunks()
                .iter()
                .any(|c| core::ptr::eq(c.as_ptr(), data.as_ptr()) && c.len() == data.len())
        );
        // Framing chunks stay small, whatever the payload size.
        assert!(
            form.chunks()
                .iter()
                .filter(|c| c.len() != data.len())
                .all(|c| c.len() < 256)
        );
    }

    #[cfg_attr(miri, ignore = "pure multipart body formatting; no unsafe in path")]
    #[test]
    fn content_type_includes_boundary() {
        let form = MultipartFormData::encode(vec![]);
        assert_eq!(
            form.content_type(),
            format!("multipart/form-data; boundary={BOUNDARY}")
        );
    }
}
