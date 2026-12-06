//! Minimal incremental Server-Sent-Events decoder.

use std::{borrow::Cow, ops::Range};

use bytes::{Bytes, BytesMut};

#[derive(Debug, Clone, Default)]
pub struct SseEvent {
    #[cfg_attr(not(test), allow(dead_code))]
    pub event: Option<String>,
    pub data: String,
}

#[derive(Debug, Clone, Default)]
pub struct ByteEvent {
    pub event: Option<Cow<'static, str>>,
    pub data: Bytes,
}

impl From<ByteEvent> for SseEvent {
    fn from(event: ByteEvent) -> Self {
        Self {
            data: String::from_utf8(event.data.into()).expect("validated SSE"),
            event: event.event.map(Cow::into_owned),
        }
    }
}

impl ByteEvent {
    pub fn data_str(&self) -> &str {
        std::str::from_utf8(&self.data).expect("SSE lines were validated")
    }
}

pub const LIMIT_ERROR: &str = "upstream SSE event exceeds configured stream limit";

pub struct SseDecoder {
    buf: Vec<u8>,
    limit: usize,
    failed: bool,
    event: Option<Cow<'static, str>>,
    data: Option<Data>,
}

enum Data {
    Single(Bytes),
    Multiple(BytesMut),
}

impl Data {
    fn len(&self) -> usize {
        match self {
            Self::Single(data) => data.len(),
            Self::Multiple(data) => data.len(),
        }
    }

    fn finish(self) -> Bytes {
        match self {
            Self::Single(data) => data,
            Self::Multiple(data) => data.freeze(),
        }
    }
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::with_limit(16 << 20)
    }
}

impl SseDecoder {
    pub fn with_limit(limit: usize) -> Self {
        Self { buf: Vec::new(), limit, failed: false, event: None, data: None }
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    fn fail(&mut self) {
        self.failed = true;
        self.buf = Vec::new();
        self.data = None;
        self.event = None;
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut out = Vec::new();
        self.push_chunk(chunk, None, &mut out);
        out.into_iter().map(SseEvent::from).collect()
    }

    pub fn push_bytes(&mut self, chunk: &Bytes) -> Vec<ByteEvent> {
        let mut out = Vec::new();
        self.push_chunk(chunk, Some(chunk), &mut out);
        out
    }

    pub fn push_bytes_into(&mut self, chunk: &Bytes, out: &mut Vec<ByteEvent>) {
        self.push_chunk(chunk, Some(chunk), out);
    }

    fn push_chunk(&mut self, chunk: &[u8], backing: Option<&Bytes>, out: &mut Vec<ByteEvent>) {
        if self.failed {
            return;
        }
        let base = out.len();
        let text =
            if self.buf.is_empty() && chunk.len() <= self.limit { std::str::from_utf8(chunk).ok() } else { None };
        let mut offset = 0;
        let mut sliced = 0;
        while offset < chunk.len() {
            let rest = &chunk[offset..];
            let newline = match text {
                Some(text) => text[offset..].find('\n'),
                None => rest.iter().position(|&b| b == b'\n'),
            };
            let consumed = newline.map_or(rest.len(), |n| n + 1);
            if self.buf.len().saturating_add(consumed) > self.limit {
                self.fail();
                break;
            }
            let Some(newline) = newline else {
                self.buf.extend_from_slice(rest);
                break;
            };
            let (line, source) = if let Some(text) = text {
                (Cow::Borrowed(&text[offset..offset + newline]), backing.map(|bytes| (bytes, offset)))
            } else if self.buf.is_empty() {
                let line = String::from_utf8_lossy(&rest[..newline]);
                let source = backing.filter(|_| matches!(line, Cow::Borrowed(_))).map(|bytes| (bytes, offset));
                (line, source)
            } else {
                self.buf.extend_from_slice(&rest[..newline]);
                (String::from_utf8_lossy(&self.buf), None)
            };
            if self.data.as_ref().map_or(0, Data::len).saturating_add(line.len()) > self.limit {
                self.fail();
                break;
            }
            sliced += Self::line(&mut self.event, &mut self.data, line.trim_end_matches('\r'), source, out);
            self.buf.clear();
            offset += consumed;
        }
        // Long comment lines can make a tiny delta pin a mostly unrelated chunk
        // in continuation history. Detach slices from sparse chunks.
        if sliced != 0 && sliced < chunk.len() / 4 {
            let start = chunk.as_ptr() as usize;
            let source = start..start + chunk.len();
            let detach = |data: &mut Bytes| {
                if !data.is_empty() && source.contains(&(data.as_ptr() as usize)) {
                    *data = Bytes::copy_from_slice(data);
                }
            };
            for event in &mut out[base..] {
                detach(&mut event.data);
            }
            if let Some(Data::Single(data)) = &mut self.data {
                detach(data);
            }
        }
    }

    pub fn finish(&mut self) -> Vec<SseEvent> {
        self.finish_bytes().into_iter().map(SseEvent::from).collect()
    }

    /// Flush a trailing event without a terminating blank line.
    pub fn finish_bytes(&mut self) -> Vec<ByteEvent> {
        let mut out = Vec::new();
        self.finish_bytes_into(&mut out);
        out
    }

    pub fn finish_bytes_into(&mut self, out: &mut Vec<ByteEvent>) {
        if self.failed {
            return;
        }
        if self.data.as_ref().map_or(0, Data::len).saturating_add(self.buf.len()) > self.limit {
            self.fail();
            return;
        }
        if !self.buf.is_empty() {
            let line = String::from_utf8_lossy(&self.buf);
            Self::line(&mut self.event, &mut self.data, line.trim_end_matches('\r'), None, out);
            self.buf.clear();
        }
        Self::dispatch(&mut self.event, &mut self.data, out);
    }

    fn line(
        event: &mut Option<Cow<'static, str>>,
        data: &mut Option<Data>,
        line: &str,
        source: Option<(&Bytes, usize)>,
        out: &mut Vec<ByteEvent>,
    ) -> usize {
        if line.is_empty() {
            Self::dispatch(event, data, out);
        } else if let Some(value) = line.strip_prefix("data:").or_else(|| (line == "data").then_some("")) {
            let value = value.strip_prefix(' ').unwrap_or(value);
            let value_bytes = value.as_bytes();
            match data.take() {
                None => {
                    let bytes = source.map_or_else(
                        || Bytes::copy_from_slice(value_bytes),
                        |(chunk, offset)| {
                            let end = offset + line.len();
                            chunk.slice(Range { start: end - value.len(), end })
                        },
                    );
                    *data = Some(Data::Single(bytes));
                    return source.map_or(0, |_| value_bytes.len());
                }
                Some(previous) => {
                    let mut joined = match previous {
                        Data::Single(first) => {
                            let mut joined = BytesMut::with_capacity(first.len() + 1 + value_bytes.len());
                            joined.extend_from_slice(&first);
                            joined
                        }
                        Data::Multiple(joined) => joined,
                    };
                    joined.extend_from_slice(b"\n");
                    joined.extend_from_slice(value_bytes);
                    *data = Some(Data::Multiple(joined));
                }
            }
        } else if let Some(value) = line.strip_prefix("event:").or_else(|| (line == "event").then_some("")) {
            *event = Some(event_name(value.strip_prefix(' ').unwrap_or(value)));
        }
        0
    }

    fn dispatch(event: &mut Option<Cow<'static, str>>, data: &mut Option<Data>, out: &mut Vec<ByteEvent>) {
        let event = event.take();
        if let Some(data) = data.take() {
            out.push(ByteEvent { event, data: data.finish() });
        }
    }
}

fn event_name(name: &str) -> Cow<'static, str> {
    Cow::Borrowed(match name {
        "response.output_text.delta" => "response.output_text.delta",
        "response.created" => "response.created",
        "response.completed" => "response.completed",
        "response.output_item.done" => "response.output_item.done",
        "response.output_item.added" => "response.output_item.added",
        "response.content_part.added" => "response.content_part.added",
        "response.content_part.done" => "response.content_part.done",
        "content_block_delta" => "content_block_delta",
        "content_block_start" => "content_block_start",
        "content_block_stop" => "content_block_stop",
        "message_start" => "message_start",
        "message_delta" => "message_delta",
        "message_stop" => "message_stop",
        "ping" => "ping",
        _ => return Cow::Owned(name.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_event_slices_the_chunk_and_interns_the_name() {
        let raw =
            Bytes::from(b"event: content_block_delta\r\ndata: {\"delta\":\"some complete text\"}\r\n\r\n".to_vec());
        let offset = raw.iter().position(|&b| b == b'{').unwrap();
        let events = SseDecoder::default().push_bytes(&raw);
        assert!(matches!(events[0].event, Some(Cow::Borrowed("content_block_delta"))));
        assert_eq!(events[0].data.as_ptr(), raw[offset..].as_ptr());
        assert_eq!(events[0].data_str(), r#"{"delta":"some complete text"}"#);
    }

    #[test]
    fn fragmented_lossy_events_check_expanded_lengths_before_emitting() {
        let wire = b"data: a\n\ndata: \xff\xff\xff\n\n";
        for size in 1..=wire.len() {
            let mut decoder = SseDecoder::with_limit(12);
            let mut seen = Vec::new();
            for chunk in wire.chunks(size) {
                seen.extend(decoder.push_bytes(&Bytes::copy_from_slice(chunk)));
            }
            seen.extend(decoder.finish_bytes());
            assert!(decoder.failed());
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].data_str(), "a");
        }
    }

    #[test]
    fn decodes_split_chunks() {
        let mut d = SseDecoder::default();
        assert!(d.push(b"event: a\nda").is_empty());
        let evs = d.push(b"ta: {\"x\":1}\n\ndata: two\r\n\r\n");
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].event.as_deref(), Some("a"));
        assert_eq!(evs[0].data, "{\"x\":1}");
        assert_eq!(evs[1].event, None);
        assert_eq!(evs[1].data, "two");
    }

    #[test]
    fn flushes_trailing_event() {
        let mut d = SseDecoder::default();
        assert!(d.push(b"data: tail").is_empty());
        let evs = d.finish();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, "tail");
    }

    #[test]
    fn every_fragment_boundary_preserves_multiline_unicode_and_empty_data() {
        let wire = ": keepalive\r\nevent: ignored\r\n\r\nevent: answer\r\ndata: café 🦀\r\ndata:\r\ndata:  spaced\r\n\r\ndata:\n\ndata: tail";
        for chunk_size in 1..=wire.len() {
            let mut decoder = SseDecoder::default();
            let mut events = Vec::new();
            for chunk in wire.as_bytes().chunks(chunk_size) {
                events.extend(decoder.push(chunk));
            }
            events.extend(decoder.finish());
            assert_eq!(events.len(), 3, "chunk size {chunk_size}");
            assert_eq!(events[0].event.as_deref(), Some("answer"));
            assert_eq!(events[0].data, "café 🦀\n\n spaced");
            assert_eq!(events[1].event, None);
            assert_eq!(events[1].data, "");
            assert_eq!(events[2].data, "tail");
            assert!(decoder.finish().is_empty());
            assert_eq!(decoder.push(b"data: reused\n\n")[0].data, "reused");
        }
    }

    #[test]
    fn limits_are_identical_for_complete_and_fragmented_lines() {
        for wire in [
            &b"data: kept\n\ndata: 12345678901234567890123456789012\n\n"[..],
            &b"data: kept\n\ndata: 1234567890\ndata: 12345678901234567\n\n"[..],
        ] {
            for chunk_size in 1..=wire.len() {
                let mut decoder = SseDecoder::with_limit(32);
                let mut events = Vec::new();
                for chunk in wire.chunks(chunk_size) {
                    events.extend(decoder.push(chunk));
                }
                events.extend(decoder.finish());
                assert!(decoder.failed(), "chunk size {chunk_size}");
                assert_eq!(events.len(), 1, "chunk size {chunk_size}");
                assert_eq!(events[0].data, "kept");
            }
        }
    }

    #[test]
    fn large_fragmented_event_and_lossy_utf8_preserve_data() {
        let data = "x".repeat(4 << 20);
        let mut decoder = SseDecoder::default();
        assert!(decoder.push(b"data: ").is_empty());
        for chunk in data.as_bytes().chunks(1024) {
            assert!(decoder.push(chunk).is_empty());
        }
        let events = decoder.push(b"\n\ndata: \xff\n\n");
        assert_eq!(events[0].data, data);
        assert_eq!(events[1].data, "\u{fffd}");
    }
}
