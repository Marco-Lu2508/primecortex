//! Shared SSE plumbing for the wire-specific provider transports.
//!
//! Both the Responses and the Anthropic-Messages transports stream
//! `text/event-stream` bodies made of `\n\n`-separated frames. The chat
//! transport carries its own copy of this loop (it also assembles fragmented
//! tool calls); the newer wires share [`sse_frames`], which only splits
//! frames, and keep their event mapping in their own module so each wire's
//! semantics stay reviewable in one place.

use futures::stream::{self, Stream, StreamExt};
use std::collections::VecDeque;
use std::pin::Pin;

/// One raw SSE frame: the `event:` name (when sent) plus the joined
/// `data:` payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    /// `event:` value, when the frame carried one.
    pub event: Option<String>,
    /// Joined `data:` payload (`\n` between multiple data lines).
    pub data: String,
}

/// Split one raw frame block (the text before a blank line) into its
/// `event:` / `data:` fields. Lines that are neither are ignored.
#[must_use]
pub fn parse_frame(frame: &str) -> SseFrame {
    let mut event = None;
    let mut data = String::new();
    for line in frame.lines() {
        if let Some(rest) = line.strip_prefix("event:") {
            event = Some(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.trim());
        }
    }
    SseFrame { event, data }
}

/// Turn a byte stream into SSE frames, honouring the pending-queue rule:
/// one unfold step yields exactly one item, so leftover frames from a
/// chunk that contained several are queued, never dropped.
pub fn sse_frames<E>(
    byte_stream: impl Stream<Item = std::result::Result<bytes::Bytes, E>> + Send + 'static,
) -> Pin<Box<dyn Stream<Item = std::result::Result<SseFrame, String>> + Send>>
where
    E: std::fmt::Display + 'static,
{
    type State<E> = (
        Pin<Box<dyn Stream<Item = std::result::Result<bytes::Bytes, E>> + Send>>,
        String,
        VecDeque<std::result::Result<SseFrame, String>>,
    );
    Box::pin(stream::unfold(
        (
            Box::pin(byte_stream)
                as Pin<Box<dyn Stream<Item = std::result::Result<bytes::Bytes, E>> + Send>>,
            String::new(),
            VecDeque::new(),
        ),
        |(mut inner, mut buffer, mut pending): State<E>| async move {
            loop {
                if let Some(frame) = pending.pop_front() {
                    return Some((frame, (inner, buffer, pending)));
                }
                let next_sep = match (buffer.find("\r\n\r\n"), buffer.find("\n\n")) {
                    (Some(a), Some(b)) => {
                        if a <= b {
                            Some((a, 4))
                        } else {
                            Some((b, 2))
                        }
                    }
                    (Some(a), None) => Some((a, 4)),
                    (None, Some(b)) => Some((b, 2)),
                    (None, None) => None,
                };
                if let Some((pos, sep_len)) = next_sep {
                    let raw = buffer[..pos].to_owned();
                    buffer.drain(..pos + sep_len);
                    let frame = parse_frame(&raw);
                    if !frame.data.is_empty() || frame.event.is_some() {
                        pending.push_back(Ok(frame));
                    }
                    continue;
                }
                // Both CRLF (\r\n\r\n, used by Google Vertex AI Gemini) and LF (\n\n)
                // frame separators are handled above by splitting at whichever comes
                // earliest. At EOF a trailing partial frame is flushed as-is.
                match inner.next().await {
                    Some(Ok(bytes)) => buffer.push_str(&String::from_utf8_lossy(&bytes)),
                    Some(Err(e)) => {
                        return Some((Err(format!("stream error: {e}")), (inner, buffer, pending)));
                    }
                    None => {
                        if !buffer.trim().is_empty() {
                            let rest = std::mem::take(&mut buffer);
                            let frame = parse_frame(&rest);
                            if !frame.data.is_empty() || frame.event.is_some() {
                                pending.push_back(Ok(frame));
                            }
                            continue;
                        }
                        if pending.is_empty() {
                            return None;
                        }
                    }
                }
            }
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn bytes_stream(
        chunks: Vec<&'static str>,
    ) -> impl Stream<Item = std::result::Result<bytes::Bytes, std::io::Error>> {
        stream::iter(
            chunks
                .into_iter()
                .map(|c| Ok(bytes::Bytes::copy_from_slice(c.as_bytes()))),
        )
    }

    #[tokio::test]
    async fn splits_frames_across_chunks_without_loss() {
        // Two frames arrive split across three byte chunks.
        let s = sse_frames(bytes_stream(vec![
            "event: one\ndata: {\"a\"",
            ":1}\n\nevent: two\ndata: {\"b\":2}\n",
            "\n",
        ]));
        let frames: Vec<SseFrame> = s.map(|r| r.expect("frame")).collect().await;
        assert_eq!(
            frames,
            vec![
                SseFrame {
                    event: Some("one".into()),
                    data: "{\"a\":1}".into()
                },
                SseFrame {
                    event: Some("two".into()),
                    data: "{\"b\":2}".into()
                },
            ]
        );
    }

    #[test]
    fn parse_frame_joins_data_lines_and_reads_event() {
        let f = parse_frame("event: ping\ndata: line1\ndata: line2\n: comment");
        assert_eq!(f.event.as_deref(), Some("ping"));
        assert_eq!(f.data, "line1\nline2");
    }

    #[tokio::test]
    async fn crlf_crlf_multi_frame_stream_splits_every_frame_cleanly() {
        // Google Vertex AI Gemini separates SSE frames with \r\n\r\n.
        let s = sse_frames(bytes_stream(vec![
            "data: {\"c\":1}\r\n\r\ndata: {\"c\":2}\r\n",
            "\r\nevent: done\r\ndata: {\"c\":3}\r\n\r\n",
        ]));
        let frames: Vec<SseFrame> = s.map(|r| r.expect("frame")).collect().await;
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].data, "{\"c\":1}");
        assert_eq!(frames[1].data, "{\"c\":2}");
        assert_eq!(frames[2].event.as_deref(), Some("done"));
        assert_eq!(frames[2].data, "{\"c\":3}");
    }
}
