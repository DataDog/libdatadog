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
const DASHES: &[u8] = b"--";
const CRLF: &[u8] = b"\r\n";
const QUOTE: &[u8] = b"\"";
const DISPOSITION_PREFIX: &[u8] = b"Content-Disposition: form-data; name=\"";
const FILENAME_PREFIX: &[u8] = b"; filename=\"";
const CONTENT_TYPE_PREFIX: &[u8] = b"Content-Type: ";

/// Initial room reserved in the framing buffer per part (delimiter and typical headers). Only an
/// estimate: the buffer grows if a part needs more.
const FRAMING_ESTIMATE_PER_PART: usize = 128;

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
        // All the framing (delimiters and part headers) is written into one buffer, and the
        // chunks between the parts' data are cheap slices of it: one allocation for the framing
        // whatever the number of parts.
        // `parts` is in memory, so `parts.len()` is far below `usize::MAX / 128`: no overflow.
        let mut framing: Vec<u8> =
            Vec::with_capacity((parts.len() + 1) * FRAMING_ESTIMATE_PER_PART);
        // For each part, the range of `framing` that precedes its data, and the data.
        let mut pieces: Vec<(core::ops::Range<usize>, Bytes)> = Vec::with_capacity(parts.len());
        let mut data_len = 0usize;

        for (index, part) in parts.into_iter().enumerate() {
            let start = framing.len();
            // The previous part's closing CRLF shares a chunk with this part's framing.
            if index > 0 {
                framing.extend_from_slice(CRLF);
            }
            framing.extend_from_slice(DASHES);
            framing.extend_from_slice(BOUNDARY.as_bytes());
            framing.extend_from_slice(CRLF);

            // Content-Disposition header
            framing.extend_from_slice(DISPOSITION_PREFIX);
            framing.extend_from_slice(part.name.as_bytes());
            framing.extend_from_slice(QUOTE);
            if let Some(filename) = &part.filename {
                framing.extend_from_slice(FILENAME_PREFIX);
                framing.extend_from_slice(filename.as_bytes());
                framing.extend_from_slice(QUOTE);
            }
            framing.extend_from_slice(CRLF);

            // Content-Type header (if specified)
            if let Some(ct) = &part.content_type {
                framing.extend_from_slice(CONTENT_TYPE_PREFIX);
                framing.extend_from_slice(ct.as_bytes());
                framing.extend_from_slice(CRLF);
            }

            // Blank line separating headers from body
            framing.extend_from_slice(CRLF);

            data_len += part.data.len();
            pieces.push((start..framing.len(), part.data));
        }

        // Closing CRLF of the last part (if any), then the final boundary.
        let final_start = framing.len();
        if !pieces.is_empty() {
            framing.extend_from_slice(CRLF);
        }
        framing.extend_from_slice(DASHES);
        framing.extend_from_slice(BOUNDARY.as_bytes());
        framing.extend_from_slice(DASHES);
        framing.extend_from_slice(CRLF);

        let len = framing.len() + data_len;
        let framing = Bytes::from(framing);

        let mut chunks = Vec::with_capacity(pieces.len() * 2 + 1);
        for (range, data) in pieces {
            chunks.push(framing.slice(range));
            if !data.is_empty() {
                chunks.push(data);
            }
        }
        chunks.push(framing.slice(final_start..));

        Self { chunks, len }
    }

    /// The Content-Type header value for this multipart payload.
    #[inline]
    pub fn content_type(&self) -> String {
        format!("multipart/form-data; boundary={BOUNDARY}")
    }

    /// Total length in bytes of the encoded payload.
    #[inline]
    pub fn content_length(&self) -> usize {
        self.len
    }

    /// The chunks of the encoded payload, in order.
    #[inline]
    pub fn chunks(&self) -> &[Bytes] {
        &self.chunks
    }

    /// Consume this payload and return its chunks, in order.
    #[inline]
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
    fn framing_chunks_are_slices_of_a_single_buffer() {
        let form = MultipartFormData::encode(vec![
            MultipartPart::new("a", vec![1u8; 1000]),
            MultipartPart::new("b", vec![2u8; 1001]).filename("b.bin"),
            MultipartPart::new("c", vec![3u8; 1002]).content_type("text/plain"),
        ]);
        // Parts' data is 1000+ bytes; every other chunk is framing.
        let framing: Vec<&Bytes> = form.chunks().iter().filter(|c| c.len() < 512).collect();
        assert_eq!(framing.len(), 4); // three part headers and the final boundary
        for pair in framing.windows(2) {
            let end_of_first = pair[0].as_ptr().wrapping_add(pair[0].len());
            assert!(
                core::ptr::eq(end_of_first, pair[1].as_ptr()),
                "framing chunks are not adjacent in one buffer"
            );
        }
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
