//! Minimal Server-Sent Events line decoder.
//!
//! Handles arbitrary read boundaries: a network chunk may split a line in the
//! middle, may contain several events, or may end mid-event. Blank lines
//! dispatch the pending event. Comments (`:` prefix) are ignored. `data:`
//! lines are accumulated with `\n`. Bare `\n` or `\r\n` line endings are both
//! accepted, as is the (rare) bare `\r`.

/// A single dispatched SSE event.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    /// `event:` field (empty when the stream did not set one).
    pub event: String,
    /// Joined `data:` payload (multi-line payloads joined with `\n`).
    pub data: String,
    /// Optional `id:` field.
    pub id: Option<String>,
    /// Optional `retry:` field in milliseconds.
    pub retry: Option<u64>,
}

impl SseEvent {
    /// Parse `self.data` as JSON. Returns `None` for empty payloads.
    pub fn json(&self) -> Option<serde_json::Value> {
        let trimmed = self.data.trim();
        if trimmed.is_empty() {
            None
        } else {
            serde_json::from_str(trimmed).ok()
        }
    }

    /// True when the payload is the conventional `[DONE]` sentinel.
    pub fn is_done_sentinel(&self) -> bool {
        self.data.trim() == "[DONE]"
    }
}

/// Incremental SSE decoder. Feed it decoded text chunks with
/// [`SseDecoder::push`]; it returns whatever events were completed.
#[derive(Debug, Clone, Default)]
pub struct SseDecoder {
    /// Incomplete line carried over from the previous chunk.
    partial_line: String,
    /// Pending event being assembled.
    pending_data: Vec<String>,
    pending_event: String,
    pending_id: Option<String>,
    pending_retry: Option<u64>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of text. Returns every event completed by this chunk.
    pub fn push(&mut self, chunk: &str) -> Vec<SseEvent> {
        let mut events = Vec::new();
        let mut rest = chunk;

        // If we have a carried-over partial line, the first newline finishes it.
        if !self.partial_line.is_empty() {
            if let Some(pos) = find_line_end(rest) {
                let (line, remainder) = split_at_line_end(rest, pos);
                let mut full = std::mem::take(&mut self.partial_line);
                full.push_str(line);
                self.process_line(&full, &mut events);
                rest = remainder;
            } else {
                self.partial_line.push_str(rest);
                return events;
            }
        }

        while let Some(pos) = find_line_end(rest) {
            let (line, remainder) = split_at_line_end(rest, pos);
            if line.is_empty() {
                // Blank line: dispatch.
                self.dispatch(&mut events);
            } else if !self.partial_line.is_empty() {
                let mut full = std::mem::take(&mut self.partial_line);
                full.push_str(line);
                self.process_line(&full, &mut events);
            } else {
                self.process_line(line, &mut events);
            }
            rest = remainder;
        }

        if !rest.is_empty() {
            self.partial_line.push_str(rest);
        }
        events
    }

    /// Flush any pending event / partial line at end of stream.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.partial_line.is_empty() {
            let line = std::mem::take(&mut self.partial_line);
            if !line.is_empty() {
                self.process_line(&line, &mut events);
            }
        }
        self.dispatch(&mut events);
        events
    }

    fn process_line(&mut self, line: &str, events: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.dispatch(events);
            return;
        }
        if line.starts_with(':') {
            // Comment / keep-alive.
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "data" => self.pending_data.push(value.to_string()),
            "event" => self.pending_event = value.to_string(),
            "id" => self.pending_id = Some(value.to_string()),
            "retry" => {
                if let Ok(ms) = value.trim().parse::<u64>() {
                    self.pending_retry = Some(ms);
                }
            }
            // Unknown fields are ignored per the SSE spec.
            _ => {}
        }
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        if self.pending_data.is_empty() && self.pending_event.is_empty() {
            // Nothing meaningful pending; keep any lingering id around? Reset
            // the lightweight fields to avoid leaking into the next event.
            self.pending_id = None;
            self.pending_retry = None;
            return;
        }
        let data = if self.pending_data.len() == 1 {
            self.pending_data.pop().unwrap_or_default()
        } else {
            let joined = self.pending_data.join("\n");
            self.pending_data.clear();
            joined
        };
        let event = SseEvent {
            event: std::mem::take(&mut self.pending_event),
            data,
            id: self.pending_id.take(),
            retry: self.pending_retry.take(),
        };
        events.push(event);
    }
}

/// Byte offset of the next line terminator, if any.
fn find_line_end(s: &str) -> Option<usize> {
    s.find(['\n', '\r'])
}

/// Split at a line terminator, consuming `\r\n` as a single break.
fn split_at_line_end(s: &str, pos: usize) -> (&str, &str) {
    let bytes = s.as_bytes();
    let mut next = pos + 1;
    if bytes.get(pos) == Some(&b'\r') && bytes.get(pos + 1) == Some(&b'\n') {
        next = pos + 2;
    }
    (&s[..pos], &s[next..])
}

/// Convenience: decode a complete SSE body in one shot.
pub fn decode_sse(body: &str) -> Vec<SseEvent> {
    let mut decoder = SseDecoder::new();
    let mut events = decoder.push(body);
    events.extend(decoder.finish());
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_events() {
        let body = "event: message_start\ndata: {\"a\":1}\n\ndata: {\"b\":2}\n\n";
        let events = decode_sse(body);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "message_start");
        assert_eq!(events[0].data, "{\"a\":1}");
        assert_eq!(events[1].event, "");
        assert_eq!(events[1].data, "{\"b\":2}");
        assert_eq!(events[1].json().unwrap()["b"], 2);
    }

    #[test]
    fn multibyte_data_fields_join_with_newline() {
        let body = "data: line one\ndata: line two\n\n";
        let events = decode_sse(body);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line one\nline two");
    }

    #[test]
    fn comments_and_unknown_fields_ignored() {
        let body = ": keepalive\nfoo: bar\nevent: ping\ndata: {}\n\n";
        let events = decode_sse(body);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "ping");
    }

    #[test]
    fn done_sentinel_detected() {
        let events = decode_sse("data: [DONE]\n\n");
        assert_eq!(events.len(), 1);
        assert!(events[0].is_done_sentinel());
        assert!(events[0].json().is_none());
    }

    #[test]
    fn crlf_line_endings() {
        let events = decode_sse("event: x\r\ndata: 1\r\n\r\ndata: 2\r\n\r\n");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "x");
        assert_eq!(events[0].data, "1");
        assert_eq!(events[1].data, "2");
    }

    #[test]
    fn split_chunks_anywhere() {
        let body = "event: a\ndata: {\"x\":1}\n\nevent: b\ndata: {\"y\":2}\n\n";
        for split in 0..body.len() {
            let mut decoder = SseDecoder::new();
            let mut events = decoder.push(&body[..split]);
            events.extend(decoder.push(&body[split..]));
            events.extend(decoder.finish());
            assert_eq!(events.len(), 2, "split at {split}");
            assert_eq!(events[0].event, "a");
            assert_eq!(events[0].data, "{\"x\":1}");
            assert_eq!(events[1].event, "b");
            assert_eq!(events[1].data, "{\"y\":2}");
        }
    }

    #[test]
    fn byte_by_byte_feed_matches_whole_body() {
        let body = "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"héllo\"}}\n\n";
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        for ch in body.chars() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            events.extend(decoder.push(s));
        }
        events.extend(decoder.finish());
        assert_eq!(events.len(), 1);
        let json = events[0].json().unwrap();
        assert_eq!(json["delta"]["text"], "héllo");
    }

    #[test]
    fn chunk_boundary_in_the_middle_of_a_utf8_char_is_safe_at_str_level() {
        // The HTTP layer decodes bytes to str per chunk; the decoder must never
        // see invalid UTF-8 because `push` takes &str. Verify a multi-byte char
        // split across a chunk produces the same result as the whole body.
        let body = "data: {\"t\":\"日本語\"}\n\n";
        let chars: Vec<&str> = body.split_inclusive("日").collect();
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        for c in chars {
            events.extend(decoder.push(c));
        }
        events.extend(decoder.finish());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].json().unwrap()["t"], "日本語");
    }

    #[test]
    fn trailing_event_without_blank_line_is_flushed() {
        let mut decoder = SseDecoder::new();
        let mut events = decoder.push("data: {\"z\":9}\n");
        assert!(events.is_empty());
        events.extend(decoder.finish());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].json().unwrap()["z"], 9);
    }
}
