//! Live streaming frame assembly for Steery's plugin door (`PluginFrame::Live`,
//! PROTOCOL.md §4.4): buffers assistant and thought text deltas, tracks Unicode scalar
//! offsets (`LivePart.from`), throttles emissions to [`LIVE_EVERY_MS`], and flushes
//! immediately on the first chunk and on message end.

use std::time::{Duration, Instant};

use steery_sdk::wire::door::{LIVE_EVERY_MS, Live, LiveEnd, LivePart, LiveStop, PluginFrame};
use steery_sdk::wire::harness::Voice;

/// Minimum interval between consecutive mid-message `live` frames.
pub const FLUSH_EVERY: Duration = Duration::from_millis(LIVE_EVERY_MS);

#[derive(Default)]
struct Buffer {
    text: String,
    sent_bytes: usize,
    sent_chars: u32,
}

impl Buffer {
    fn push(&mut self, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        self.text.push_str(delta);
        true
    }

    fn take_part(&mut self, voice: Voice) -> Option<LivePart> {
        if self.sent_bytes >= self.text.len() {
            return None;
        }
        let delta = &self.text[self.sent_bytes..];
        let from = self.sent_chars;
        let added_chars = u32::try_from(delta.chars().count()).unwrap_or(u32::MAX);
        self.sent_bytes = self.text.len();
        self.sent_chars = self.sent_chars.saturating_add(added_chars);
        Some(LivePart {
            voice,
            from,
            text: delta.to_owned(),
        })
    }

    fn has_unsent(&self) -> bool {
        self.sent_bytes < self.text.len()
    }
}

/// Stateful per-message live frame builder shared by kept door copies.
pub struct LiveStream {
    message: String,
    first_at: Option<u64>,
    agent: Buffer,
    thought: Buffer,
    last_flush: Option<Instant>,
    ended: bool,
}

impl LiveStream {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            first_at: None,
            agent: Buffer::default(),
            thought: Buffer::default(),
            last_flush: None,
            ended: false,
        }
    }

    /// Update the message key before the first frame goes out (for harnesses that announce
    /// the transcript message id on `message_start` or `item/started`).
    pub fn set_message(&mut self, message: impl Into<String>) {
        if self.first_at.is_none() {
            self.message = message.into();
        }
    }

    /// Append a delta to `voice`. Returns a frame immediately when this is the first chunk
    /// or [`FLUSH_EVERY`] has elapsed since the previous flush.
    pub fn push(&mut self, voice: Voice, delta: &str, now_ms: u64, now: Instant) -> Option<PluginFrame> {
        if self.ended {
            return None;
        }
        let added = match voice {
            Voice::Agent => self.agent.push(delta),
            Voice::Thought => self.thought.push(delta),
            Voice::Person | Voice::Tool | Voice::Summary => return None,
        };
        if !added {
            return None;
        }
        let due = self
            .last_flush
            .is_none_or(|at| now.saturating_duration_since(at) >= FLUSH_EVERY);
        if due {
            self.flush(now_ms, now)
        } else {
            None
        }
    }

    /// When buffered unsent chunks are next due to flush, for `tokio::select!`.
    pub fn next_flush_at(&self) -> Option<Instant> {
        if self.ended || !self.has_unsent() {
            return None;
        }
        Some(match self.last_flush {
            Some(at) => at + FLUSH_EVERY,
            None => Instant::now(),
        })
    }

    /// Whether unsent text is waiting for the next flush tick.
    pub fn has_unsent(&self) -> bool {
        self.agent.has_unsent() || self.thought.has_unsent()
    }

    /// Flush any unsent deltas now without ending the message.
    pub fn flush(&mut self, now_ms: u64, now: Instant) -> Option<PluginFrame> {
        if self.ended || !self.has_unsent() {
            return None;
        }
        let first_at = *self.first_at.get_or_insert(now_ms);
        let parts = self.take_parts();
        if parts.is_empty() {
            return None;
        }
        self.last_flush = Some(now);
        Some(PluginFrame::Live(Live {
            message: self.message.clone(),
            at: now_ms,
            first_at,
            parts,
            forming: None,
            end: None,
        }))
    }

    /// Flush any remaining deltas and emit the closing `LiveEnd` frame once.
    /// Returns `None` if nothing was ever streamed and `stop` is not an error/abort.
    pub fn finish(&mut self, stop: LiveStop, now_ms: u64, now: Instant) -> Option<PluginFrame> {
        if self.ended {
            return None;
        }
        self.ended = true;
        let parts = self.take_parts();
        if self.first_at.is_none() && parts.is_empty() {
            return None;
        }
        let first_at = *self.first_at.get_or_insert(now_ms);
        self.last_flush = Some(now);
        Some(PluginFrame::Live(Live {
            message: self.message.clone(),
            at: now_ms,
            first_at,
            parts,
            forming: None,
            end: Some(LiveEnd { stop }),
        }))
    }

    fn take_parts(&mut self) -> Vec<LivePart> {
        let mut parts = Vec::new();
        if let Some(part) = self.thought.take_part(Voice::Thought) {
            parts.push(part);
        }
        if let Some(part) = self.agent.take_part(Voice::Agent) {
            parts.push(part);
        }
        parts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_unicode_scalar_offsets_with_throttle_and_clean_end() {
        let mut stream = LiveStream::new("msg-1");
        let t0 = Instant::now();

        // First chunk flushes immediately with offset 0.
        let frame = stream.push(Voice::Agent, "hi → ", 1000, t0).unwrap();
        let PluginFrame::Live(live) = frame else {
            panic!("expected live frame");
        };
        assert_eq!(live.message, "msg-1");
        assert_eq!(live.first_at, 1000);
        assert_eq!(live.parts.len(), 1);
        assert_eq!(live.parts[0].from, 0);
        assert_eq!(live.parts[0].text, "hi → ");
        assert!(live.end.is_none());

        // Second chunk within 16ms is buffered.
        assert!(stream.push(Voice::Agent, "box ", 1005, t0 + Duration::from_millis(5)).is_none());
        assert!(stream.has_unsent());
        assert!(stream.next_flush_at().is_some());

        // Third chunk after 16ms flushes both buffered deltas at Unicode scalar offset 5.
        let frame = stream
            .push(Voice::Agent, "ok", 1020, t0 + Duration::from_millis(20))
            .unwrap();
        let PluginFrame::Live(live) = frame else {
            panic!("expected live frame");
        };
        assert_eq!(live.parts[0].from, 5);
        assert_eq!(live.parts[0].text, "box ok");

        // Final trailing text + end flushes cleanly once.
        assert!(stream.push(Voice::Agent, "\n", 1025, t0 + Duration::from_millis(25)).is_none());
        let done = stream
            .finish(LiveStop::Stop, 1030, t0 + Duration::from_millis(30))
            .unwrap();
        let PluginFrame::Live(live) = done else {
            panic!("expected live frame");
        };
        assert_eq!(live.parts[0].from, 11);
        assert_eq!(live.parts[0].text, "\n");
        assert_eq!(live.end, Some(LiveEnd { stop: LiveStop::Stop }));
        assert!(stream.finish(LiveStop::Stop, 1035, t0 + Duration::from_millis(35)).is_none());
    }

    #[test]
    fn silent_stream_emits_no_empty_end_frame() {
        let mut stream = LiveStream::new("empty");
        assert!(stream.finish(LiveStop::Stop, 1000, Instant::now()).is_none());
    }
}
