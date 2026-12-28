//! A server-sent events decoder (the `text/event-stream` format), shared by
//! the providers. Bytes in, `(event, data)` pairs out. Comments, `id:` and
//! `retry:` are ignored. An event larger than [`MAX_EVENT_BYTES`] is a
//! protocol error, so a provider cannot make the decoder grow without bound.

use super::CloudError;

/// Largest single event accepted.
pub const MAX_EVENT_BYTES: usize = 1 << 20;

/// One event: its `event:` name (empty when absent) and its `data:` lines
/// joined with `\n`.
#[derive(Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` field, or empty.
    pub event: String,
    /// The `data:` lines.
    pub data: String,
}

impl std::fmt::Debug for SseEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SseEvent")
            .field("event", &self.event)
            .field("data_len", &self.data.len())
            .finish()
    }
}

/// Incremental decoder.
#[derive(Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
}

impl SseDecoder {
    /// Adds bytes and returns every event they complete.
    ///
    /// # Errors
    ///
    /// [`CloudError::Protocol`] for an event over [`MAX_EVENT_BYTES`] or one
    /// that is not UTF-8.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, CloudError> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some((end, skip)) = boundary(&self.buffer) {
            let raw: Vec<u8> = self.buffer.drain(..end + skip).take(end).collect();
            if let Some(event) = parse(&raw)? {
                events.push(event);
            }
        }
        if self.buffer.len() > MAX_EVENT_BYTES {
            return Err(CloudError::Protocol);
        }
        Ok(events)
    }

    /// The last event when the stream ends without a blank line after it.
    ///
    /// # Errors
    ///
    /// As for [`Self::push`].
    pub fn finish(&mut self) -> Result<Option<SseEvent>, CloudError> {
        let raw = std::mem::take(&mut self.buffer);
        parse(&raw)
    }
}

/// The end of the first event (`\n\n`, `\r\n\r\n` or `\r\r`) and the
/// length of its terminator.
fn boundary(buffer: &[u8]) -> Option<(usize, usize)> {
    let mut index = 0;
    while index < buffer.len() {
        let rest = &buffer[index..];
        if rest.starts_with(b"\r\n\r\n") {
            return Some((index, 4));
        }
        if rest.starts_with(b"\n\n") || rest.starts_with(b"\r\r") {
            return Some((index, 2));
        }
        index += 1;
    }
    None
}

fn parse(raw: &[u8]) -> Result<Option<SseEvent>, CloudError> {
    if raw.len() > MAX_EVENT_BYTES {
        return Err(CloudError::Protocol);
    }
    let text = std::str::from_utf8(raw).map_err(|_| CloudError::Protocol)?;
    let mut event = String::new();
    let mut data: Option<String> = None;
    for line in text.split(['\n', '\r']) {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => value.clone_into(&mut event),
            "data" => match &mut data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => data = Some(value.to_owned()),
            },
            _ => {}
        }
    }
    Ok(data.map(|data| SseEvent { event, data }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_split_across_chunks_and_line_endings() {
        let mut decoder = SseDecoder::default();
        assert_eq!(decoder.push(b"event: a\ndata: {\"x\"").expect("push").len(), 0);
        let events = decoder
            .push(b":1}\n\n: comment\n\nevent: b\r\ndata: one\r\ndata: two\r\n\r\ndata: tail")
            .expect("push");
        assert_eq!(
            events,
            [
                SseEvent { event: "a".into(), data: "{\"x\":1}".into() },
                SseEvent { event: "b".into(), data: "one\ntwo".into() },
            ]
        );
        assert_eq!(
            decoder.finish().expect("finish"),
            Some(SseEvent { event: String::new(), data: "tail".into() })
        );
    }

    #[test]
    fn oversized_or_invalid_events_are_protocol_errors() {
        let mut decoder = SseDecoder::default();
        let big = vec![b'a'; MAX_EVENT_BYTES + 1];
        assert_eq!(decoder.push(&big).err(), Some(CloudError::Protocol));
        let mut decoder = SseDecoder::default();
        assert_eq!(decoder.push(b"data: \xff\n\n").err(), Some(CloudError::Protocol));
    }
}
