use bytes::Bytes;
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

/// Metadata only. Never persist credentials, URL query strings or message bodies.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RequestRecord {
    pub id: String,
    pub started_at: i64,
    pub platform_id: String,
    pub model: String,
    pub key_id: Option<String>,
    pub endpoint: String,
    pub status: u16,
    pub upstream_status: Option<u16>,
    pub attempts: u32,
    pub streaming: bool,
    pub interrupted: bool,
    pub first_ms: Option<u64>,
    pub duration_ms: u64,
    pub input_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

impl RequestRecord {
    fn usage(&mut self, usage: &Value) {
        let count = |field: &str| usage.get(field).and_then(Value::as_u64);
        let input = count("prompt_tokens")
            .or_else(|| count("input_tokens"))
            .or_else(|| count("promptTokenCount"));
        let output = count("completion_tokens")
            .or_else(|| count("output_tokens"))
            .or_else(|| count("candidatesTokenCount"));
        let cached = usage.pointer("/prompt_tokens_details/cached_tokens")
            .or_else(|| usage.pointer("/input_tokens_details/cached_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| count("prompt_cache_hit_tokens"))
            .or_else(|| count("cachedContentTokenCount"))
            .or_else(|| count("cache_read_input_tokens"));
        // Anthropic reports cache reads/writes separately from uncached input.
        if let Some(n) = input {
            self.input_tokens = Some(n.saturating_add(count("cache_read_input_tokens").unwrap_or(0))
                .saturating_add(count("cache_creation_input_tokens").unwrap_or(0)));
        }
        self.cached_tokens = cached.or(self.cached_tokens);
        self.output_tokens = output.or(self.output_tokens);
        self.total_tokens = count("total_tokens").or_else(|| count("totalTokenCount"))
            .or_else(|| self.input_tokens.zip(self.output_tokens).map(|(i,o)| i.saturating_add(o)))
            .or(self.total_tokens);
    }

    fn observe_json(&mut self, json: &Value, elapsed: u64) {
        if let Some(usage) = json.get("usage").filter(|v| v.is_object())
            .or_else(|| json.pointer("/response/usage"))
            .or_else(|| json.pointer("/message/usage"))
            .or_else(|| json.get("usageMetadata"))
        {
            self.usage(usage);
        }
        let event = json.get("type").and_then(Value::as_str).unwrap_or_default();
        if matches!(event, "error" | "response.failed" | "response.incomplete")
            || json.get("error").is_some_and(|e| !e.is_null())
        {
            self.interrupted = true;
        }
        if self.streaming && self.first_ms.is_none() {
            let has_text = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
            let text = ["/choices/0/delta/content", "/choices/0/text", "/delta/text",
                        "/candidates/0/content/parts/0/text"]
                .iter().any(|p| json.pointer(p).is_some_and(has_text))
                || (event == "response.output_text.delta" && json.get("delta").is_some_and(has_text));
            if text {
                self.first_ms = Some(elapsed);
            }
        }
    }
}

/// One guard spans key rotation, the upstream response and downstream consumption.
pub struct Trace {
    start: Instant,
    pub record: RequestRecord,
    complete: bool,
}

impl Trace {
    pub fn new(start: Instant, platform_id: &str, model: &str, path: &str) -> Self {
        let endpoint = ["chat/completions", "responses", "messages", "completions", "embeddings"]
            .into_iter().find(|name| path.ends_with(name)).unwrap_or("other");
        Self {
            start,
            complete: false,
            record: RequestRecord {
                id: uuid::Uuid::new_v4().to_string(),
                started_at: chrono::Utc::now().timestamp_millis() - start.elapsed().as_millis() as i64,
                platform_id: platform_id.to_owned(),
                model: model.chars().take(256).collect(),
                endpoint: endpoint.to_owned(),
                status: 499,
                ..RequestRecord::default()
            },
        }
    }

    pub fn finish(&mut self, status: u16) {
        self.record.status = status;
        self.complete = true;
    }

    pub fn json(&mut self, body: &[u8]) {
        if let Ok(value) = serde_json::from_slice(body) {
            self.record.observe_json(&value, self.start.elapsed().as_millis() as u64);
        }
    }
}

impl Drop for Trace {
    fn drop(&mut self) {
        self.record.duration_ms = self.start.elapsed().as_millis() as u64;
        self.record.interrupted |= !self.complete;
        super::token_stats::record(self.record.clone());
    }
}

// Bound parsing memory independently of the response body. Large events still pass through.
const MAX_EVENT: usize = 256 * 1024;

#[derive(Default)]
struct Events {
    line: Vec<u8>,
    data: Vec<u8>,
    skip: bool,
    terminal: bool,
}

impl Events {
    fn push(&mut self, bytes: &[u8], record: &mut RequestRecord, elapsed: u64) {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            let newline = part.ends_with(b"\n");
            if self.line.len() + part.len() > MAX_EVENT {
                self.skip = true;
                self.line.clear();
                // Keep a sentinel through the end of the oversized line.
                self.line.push(b'!');
            } else {
                self.line.extend_from_slice(part);
            }
            if !newline { continue; }
            let line = self.line.trim_ascii_end();
            if line.is_empty() {
                if !self.skip && !self.data.is_empty() {
                    if self.data == b"[DONE]" {
                        self.terminal = true;
                    } else if let Ok(value) = serde_json::from_slice::<Value>(&self.data) {
                        self.terminal |= matches!(value["type"].as_str(), Some("response.completed" | "message_stop"));
                        record.observe_json(&value, elapsed);
                    }
                }
                self.data.clear();
                self.skip = false;
            } else if let Some(data) = line.strip_prefix(b"data:") {
                if self.data.len() + data.len() >= MAX_EVENT {
                    self.skip = true;
                } else if !self.skip {
                    if !self.data.is_empty() { self.data.push(b'\n'); }
                    self.data.extend_from_slice(data.trim_ascii_start());
                }
            }
            self.line.clear();
        }
    }
}

pub struct Observed<S> {
    inner: S,
    trace: Option<Trace>,
    events: Events,
}

impl<S> Observed<S> {
    pub fn new(inner: S, mut trace: Option<Trace>, status: u16, streaming: bool) -> Self {
        if let Some(t) = &mut trace {
            t.record.status = status;
            t.record.streaming = streaming;
        }
        Self { inner, trace, events: Events::default() }
    }
}

impl<S, E> Stream for Observed<S>
where S: Stream<Item = Result<Bytes, E>> + Unpin {
    type Item = Result<Bytes, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let next = Pin::new(&mut this.inner).poll_next(cx);
        if let Some(t) = &mut this.trace {
            let elapsed = t.start.elapsed().as_millis() as u64;
            match &next {
                Poll::Ready(Some(Ok(bytes))) if t.record.streaming => {
                    this.events.push(bytes, &mut t.record, elapsed);
                    t.complete = this.events.terminal;
                }
                Poll::Ready(Some(Err(_))) => {
                    t.record.interrupted = true;
                    this.trace.take();
                }
                Poll::Ready(None) => {
                    if t.record.streaming { this.events.push(b"\n\n", &mut t.record, elapsed); }
                    t.complete = true;
                    this.trace.take();
                }
                _ => {}
            }
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_events_ignore_metadata_and_keep_first_text_time() {
        let mut events = Events::default();
        let mut row = RequestRecord { streaming: true, ..Default::default() };
        events.push(b": ping\n\ndata: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\r\n\r\n", &mut row, 24);
        events.push(b"data: {\"choices\":[{\"delta\":{\"content\":", &mut row, 56);
        assert_eq!(row.first_ms, None);
        events.push(b"\"ok\"}}]}\r\n\r\n", &mut row, 9700);
        events.push(b"data: {\"choices\":[{\"delta\":{\"content\":\"!\"}}]}\n\ndata: [DONE]\n\n", &mut row, 10000);
        assert_eq!(row.first_ms, Some(9700));
        assert!(events.terminal);
        assert_eq!(row.output_tokens, None);
    }

    #[test]
    fn anthropic_snapshots_are_not_summed_twice() {
        let mut row = RequestRecord::default();
        row.observe_json(&serde_json::json!({"message":{"usage":{
            "input_tokens":4, "cache_read_input_tokens":12, "cache_creation_input_tokens":2, "output_tokens":1
        }}}), 10);
        row.observe_json(&serde_json::json!({"usage":{"output_tokens":10}}), 100);
        assert_eq!(row.input_tokens, Some(18));
        assert_eq!(row.cached_tokens, Some(12));
        assert_eq!(row.total_tokens, Some(28));
        assert_eq!(row.first_ms, None);
    }

    #[test]
    fn oversized_event_does_not_poison_the_following_usage() {
        let mut row = RequestRecord::default();
        let mut events = Events::default();
        events.push(&vec![b'x'; MAX_EVENT + 1], &mut row, 1);
        events.push(b"\n\ndata: {\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":0}}\n\n", &mut row, 2);
        assert_eq!(row.total_tokens, Some(12));
        assert_eq!(row.output_tokens, Some(0));
    }
}
