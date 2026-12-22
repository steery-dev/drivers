//! Live streaming frame assembly for Steery's plugin door (`PluginFrame::Live`,
//! PROTOCOL.md §4.4): buffers assistant and thought text deltas, tracks Unicode scalar
//! offsets (`LivePart.from`), tracks `forming` tool names, throttles emissions to
//! [`LIVE_EVERY_MS`], caps each frame to [`LIVE_FRAME_MAX`], and flushes immediately on the
//! first chunk, forming change, and message end.

use std::time::{Duration, Instant};

use steery_sdk::wire::door::{
    LIVE_EVERY_MS, LIVE_FRAME_MAX, Live, LiveEnd, LivePart, LiveStop, PluginFrame,
};
use steery_sdk::wire::harness::Voice;

/// Minimum interval between consecutive mid-message `live` frames.
pub const FLUSH_EVERY: Duration = Duration::from_millis(LIVE_EVERY_MS);

/// Overhead reserved per `PluginFrame::Live` for JSON envelope keys and metadata.
const FRAME_OVERHEAD: usize = 1024;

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

    fn ensure_separator(&mut self, sep: &str) {
        if !self.text.is_empty() && !self.text.ends_with(sep) {
            self.text.push_str(sep);
        }
    }

    fn take_part(&mut self, voice: Voice, max_bytes: usize) -> Option<LivePart> {
        if self.sent_bytes >= self.text.len() || max_bytes == 0 {
            return None;
        }
        let remaining = &self.text[self.sent_bytes..];
        // Reserve a conservative 2x factor for JSON string escaping when slicing large bursts.
        let budget = (max_bytes / 2).max(1);
        let mut take = remaining.len().min(budget);
        while take > 0 && !remaining.is_char_boundary(take) {
            take -= 1;
        }
        if take == 0 {
            // Single multi-byte scalar larger than budget: always make forward progress.
            take = remaining
                .chars()
                .next()
                .map_or(0, char::len_utf8);
        }
        let delta = &remaining[..take];
        let from = self.sent_chars;
        let added_chars = u32::try_from(delta.chars().count()).unwrap_or(u32::MAX);
        self.sent_bytes += take;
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
    forming: Option<String>,
    forming_dirty: bool,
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
            forming: None,
            forming_dirty: false,
            last_flush: None,
            ended: false,
        }
    }

    /// Current message id key for this stream.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Update the message key before the first frame goes out (for harnesses that announce
    /// the transcript message id on `message_start` or `item/started`).
    pub fn set_message(&mut self, message: impl Into<String>) {
        if self.first_at.is_none() {
            self.message = message.into();
        }
    }

    /// Whether this stream has received or sent any text or forming tool yet.
    pub fn has_activity(&self) -> bool {
        self.first_at.is_some()
            || !self.agent.text.is_empty()
            || !self.thought.text.is_empty()
            || self.forming.is_some()
    }

    /// Insert a block separator (such as `"\n"` or `"\n\n"`) before a new content block of
    /// `voice` when that voice already holds text, matching how stored replies join blocks.
    pub fn separate(&mut self, voice: Voice, sep: &str) {
        if self.ended {
            return;
        }
        match voice {
            Voice::Agent => self.agent.ensure_separator(sep),
            Voice::Thought => self.thought.ensure_separator(sep),
            Voice::Person | Voice::Tool | Voice::Summary => {}
        }
    }

    /// Update the tool name currently being formed before its arguments complete. Flushes
    /// immediately so the UI shows what tool the model is composing without waiting for
    /// `FLUSH_EVERY`.
    pub fn set_forming(
        &mut self,
        tool: Option<String>,
        now_ms: u64,
        now: Instant,
    ) -> Option<PluginFrame> {
        if self.ended || self.forming == tool {
            return None;
        }
        self.forming = tool;
        self.forming_dirty = true;
        self.flush(now_ms, now)
    }

    /// Append a delta to `voice`. Returns a frame immediately when this is the first chunk
    /// or [`FLUSH_EVERY`] has elapsed since the previous flush.
    pub fn push(
        &mut self,
        voice: Voice,
        delta: &str,
        now_ms: u64,
        now: Instant,
    ) -> Option<PluginFrame> {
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

    /// Whether unsent text or a forming update is waiting for the next flush tick.
    pub fn has_unsent(&self) -> bool {
        self.agent.has_unsent() || self.thought.has_unsent() || self.forming_dirty
    }

    /// Flush any unsent deltas (capped to [`LIVE_FRAME_MAX`]) now without ending the message.
    pub fn flush(&mut self, now_ms: u64, now: Instant) -> Option<PluginFrame> {
        if self.ended || !self.has_unsent() {
            return None;
        }
        let first_at = *self.first_at.get_or_insert(now_ms);
        let parts = self.take_parts();
        if parts.is_empty() && !self.forming_dirty {
            return None;
        }
        self.forming_dirty = false;
        self.last_flush = Some(now);
        Some(PluginFrame::Live(Live {
            message: self.message.clone(),
            at: now_ms,
            first_at,
            parts,
            forming: self.forming.clone(),
            end: None,
        }))
    }

    /// Flush all remaining deltas in one or more [`LIVE_FRAME_MAX`]-bounded frames, with
    /// `LiveEnd` attached to the last frame. Returns an empty `Vec` if nothing was ever
    /// streamed.
    pub fn finish_all(&mut self, stop: LiveStop, now_ms: u64, now: Instant) -> Vec<PluginFrame> {
        if self.ended {
            return Vec::new();
        }
        self.ended = true;
        self.forming = None;
        self.forming_dirty = false;
        if self.first_at.is_none() && !self.agent.has_unsent() && !self.thought.has_unsent() {
            return Vec::new();
        }
        let first_at = *self.first_at.get_or_insert(now_ms);
        self.last_flush = Some(now);
        let mut frames = Vec::new();
        loop {
            let parts = self.take_parts();
            let more = self.agent.has_unsent() || self.thought.has_unsent();
            frames.push(PluginFrame::Live(Live {
                message: self.message.clone(),
                at: now_ms,
                first_at,
                parts,
                forming: None,
                end: (!more).then_some(LiveEnd { stop }),
            }));
            if !more {
                break;
            }
        }
        frames
    }

    /// Flush remaining deltas and emit a single closing `LiveEnd` frame (keeping backward
    /// ergonomics for callers expecting `Option<PluginFrame>`; emits the last frame if multi).
    pub fn finish(&mut self, stop: LiveStop, now_ms: u64, now: Instant) -> Option<PluginFrame> {
        self.finish_all(stop, now_ms, now).pop()
    }

    fn take_parts(&mut self) -> Vec<LivePart> {
        let mut room = LIVE_FRAME_MAX.saturating_sub(FRAME_OVERHEAD);
        let mut parts = Vec::new();
        if let Some(part) = self.thought.take_part(Voice::Thought, room) {
            room = room.saturating_sub(part.text.len() * 2 + 64);
            parts.push(part);
        }
        if let Some(part) = self.agent.take_part(Voice::Agent, room) {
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

        assert!(stream
            .push(Voice::Agent, "box ", 1005, t0 + Duration::from_millis(5))
            .is_none());
        assert!(stream.has_unsent());
        assert!(stream.next_flush_at().is_some());

        let frame = stream
            .push(Voice::Agent, "ok", 1020, t0 + Duration::from_millis(20))
            .unwrap();
        let PluginFrame::Live(live) = frame else {
            panic!("expected live frame");
        };
        assert_eq!(live.parts[0].from, 5);
        assert_eq!(live.parts[0].text, "box ok");

        assert!(stream
            .push(Voice::Agent, "\n", 1025, t0 + Duration::from_millis(25))
            .is_none());
        let done = stream
            .finish(LiveStop::Stop, 1030, t0 + Duration::from_millis(30))
            .unwrap();
        let PluginFrame::Live(live) = done else {
            panic!("expected live frame");
        };
        assert_eq!(live.parts[0].from, 11);
        assert_eq!(live.parts[0].text, "\n");
        assert_eq!(live.end, Some(LiveEnd { stop: LiveStop::Stop }));
        assert!(stream
            .finish(LiveStop::Stop, 1035, t0 + Duration::from_millis(35))
            .is_none());
    }

    #[test]
    fn forming_flushes_immediately_and_clears_on_end() {
        let mut stream = LiveStream::new("msg-2");
        let t0 = Instant::now();
        let frame = stream.set_forming(Some("Bash".into()), 1000, t0).unwrap();
        let PluginFrame::Live(live) = frame else {
            panic!("expected live frame");
        };
        assert_eq!(live.forming.as_deref(), Some("Bash"));
        let done = stream
            .finish(LiveStop::ToolUse, 1010, t0 + Duration::from_millis(10))
            .unwrap();
        let PluginFrame::Live(live) = done else {
            panic!("expected live frame");
        };
        assert!(live.forming.is_none());
        assert_eq!(live.end, Some(LiveEnd { stop: LiveStop::ToolUse }));
    }

    #[test]
    fn finish_all_chunks_oversized_bursts_within_frame_cap() {
        let mut stream = LiveStream::new("msg-big");
        let t0 = Instant::now();
        let big = "a".repeat(LIVE_FRAME_MAX + 5_000);
        let first = stream.push(Voice::Thought, &big, 1000, t0).unwrap();
        let PluginFrame::Live(live) = first else {
            panic!("expected live frame");
        };
        assert!(live.parts[0].text.len() < LIVE_FRAME_MAX);
        assert!(stream.has_unsent());

        let rest = stream.finish_all(LiveStop::Stop, 1010, t0 + Duration::from_millis(10));
        assert!(rest.len() >= 2);
        let last = rest.last().unwrap();
        let PluginFrame::Live(last_live) = last else {
            panic!("expected live frame");
        };
        assert_eq!(last_live.end, Some(LiveEnd { stop: LiveStop::Stop }));
    }

    #[test]
    fn silent_stream_emits_no_empty_end_frame() {
        let mut stream = LiveStream::new("empty");
        assert!(stream.finish(LiveStop::Stop, 1000, Instant::now()).is_none());
    }
}
