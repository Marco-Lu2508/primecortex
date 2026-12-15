//! Shared SSE plumbing for the wire-specific provider transports.
//!
//! ONE byte-buffered parser for every wire (D3): bytes are
//! accumulated until a complete frame separator (`\n\n` or
//! `\r\n\r\n`) is present, and only then decoded — so a
//! multi-byte UTF-8 character split across network chunks is
//! never mangled by per-chunk lossy decoding. `data:` lines
//! have exactly one leading space stripped (per the SSE spec)
//! and are joined with `\n`; comment lines (`: ...`) and other
//! fields are ignored.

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

/// Strip exactly one leading space (the SSE spec's optional
/// single space after the colon), preserving any further spaces.
fn strip_one_space(rest: &str) -> &str {
    rest.strip_prefix(' ').unwrap_or(rest)
}

/// Split one raw frame block (the text before a blank line) into its
/// `event:` / `data:` fields. Lines that are neither (comments,
/// `id:`, `retry:`) are ignored.
#[must_use]
pub fn parse_frame(frame: &str) -> SseFrame {
    let mut event = None;
    let mut data_lines: Vec<&str> = Vec::new();
    for line in frame.lines() {
        if let Some(rest) = line.strip_prefix("event:") {
            event = Some(strip_one_space(rest).trim_end().to_owned());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(strip_one_space(rest));
        }
        // Comment lines (starting ':') and unknown fields: ignored.
    }
    SseFrame {
        event,
        data: data_lines.join("\n"),
    }
}

/// Find the earliest frame separator in `buffer`:
/// `(position, separator_len)` for `\n\n` or `\r\n\r\n`.
fn find_separator(buffer: &[u8]) -> Option<(usize, usize)> {
    let lf = buffer
        .windows(2)
        .position(|w| w == b"\n\n")
        .map(|pos| (pos, 2));
    let crlf = buffer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| (pos, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Turn a byte stream into SSE frames, honouring the pending-queue
/// rule: one unfold step yields exactly one item, so leftover
/// frames from a chunk that contained several are queued, never
/// dropped. Decoding happens only on complete frames (see module
/// docs). At EOF a trailing partial frame is flushed as-is.
pub fn sse_frames<E>(
    byte_stream: impl Stream<Item = std::result::Result<bytes::Bytes, E>> + Send + 'static,
) -> Pin<Box<dyn Stream<Item = std::result::Result<SseFrame, String>> + Send>>
where
    E: std::fmt::Display + 'static,
{
    sse_frames_capped(byte_stream, crate::http_client::MAX_SSE_FRAME_BYTES)
}

/// [`sse_frames`] with an explicit per-frame byte cap (PROV-6): a
/// buffer growing past `cap` with no frame separator yields one
/// error item and ends the stream instead of buffering unboundedly.
pub(crate) fn sse_frames_capped<E>(
    byte_stream: impl Stream<Item = std::result::Result<bytes::Bytes, E>> + Send + 'static,
    cap: usize,
) -> Pin<Box<dyn Stream<Item = std::result::Result<SseFrame, String>> + Send>>
where
    E: std::fmt::Display + 'static,
{
    type State<E> = (
        Pin<Box<dyn Stream<Item = std::result::Result<bytes::Bytes, E>> + Send>>,
        Vec<u8>,
        VecDeque<std::result::Result<SseFrame, String>>,
        bool,
    );
    Box::pin(stream::unfold(
        (
            Box::pin(byte_stream)
                as Pin<Box<dyn Stream<Item = std::result::Result<bytes::Bytes, E>> + Send>>,
            Vec::<u8>::new(),
            VecDeque::new(),
            false,
        ),
        move |(mut inner, mut buffer, mut pending, dead): State<E>| async move {
            if dead {
                return None;
            }
            loop {
                if let Some(frame) = pending.pop_front() {
                    return Some((frame, (inner, buffer, pending, dead)));
                }
                if let Some((pos, sep_len)) = find_separator(&buffer) {
                    if pos > cap {
                        buffer.clear();
                        return Some((
                            Err(format!("sse frame exceeds {cap} byte cap")),
                            (inner, buffer, pending, true),
                        ));
                    }
                    let raw: Vec<u8> = buffer.drain(..pos + sep_len).collect();
                    let text = String::from_utf8_lossy(&raw[..pos]);
                    let frame = parse_frame(&text);
                    if !frame.data.is_empty() || frame.event.is_some() {
                        pending.push_back(Ok(frame));
                    }
                    continue;
                }
                if buffer.len() > cap {
                    buffer.clear();
                    return Some((
                        Err(format!("sse frame exceeds {cap} byte cap")),
                        (inner, buffer, pending, true),
                    ));
                }
                match inner.next().await {
                    Some(Ok(bytes)) => buffer.extend_from_slice(&bytes),
                    Some(Err(e)) => {
                        return Some((
                            Err(format!("stream error: {e}")),
                            (inner, buffer, pending, dead),
                        ));
                    }
                    None => {
                        if !buffer.is_empty() {
                            let rest = std::mem::take(&mut buffer);
                            let text = String::from_utf8_lossy(&rest);
                            let frame = parse_frame(&text);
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

    fn byte_chunks(data: &[u8], size: usize) -> Vec<bytes::Bytes> {
        data.chunks(size.max(1))
            .map(bytes::Bytes::copy_from_slice)
            .collect()
    }

    #[tokio::test]
    async fn splits_frames_across_chunks_without_loss() {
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

    #[test]
    fn parse_frame_strips_exactly_one_space_after_data_colon() {
        // `data:  indented` keeps one leading space (spec), it is
        // NOT trimmed both sides (D3).
        let f = parse_frame("data:  indented\ndata:no-space\ndata:   three");
        assert_eq!(f.data, " indented\nno-space\n  three");
    }

    #[tokio::test]
    async fn crlf_crlf_multi_frame_stream_splits_every_frame_cleanly() {
        let s = sse_frames(bytes_stream(vec![
            "data: {\"c\":1}\r\n\r\ndata: {\"c\":2}\r\n",
            "\r\nevent: done\r\ndata: {\"c\":3}\r\n\r\n",
        ]));
        let frames: Vec<SseFrame> = s.map(|r| r.expect("frame")).collect().await;
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[2].event.as_deref(), Some("done"));
        assert_eq!(frames[2].data, "{\"c\":3}");
    }

    #[tokio::test]
    async fn multibyte_utf8_split_across_chunks_survives() {
        // Regression for D3: ä (2 bytes), emoji (4 bytes) and CJK
        // (3 bytes) split one byte per chunk must decode intact,
        // with no U+FFFD replacement characters.
        let payload = "data: {\"text\":\"ä 😀 中文\"}\n\n";
        for size in [1usize, 2, 3, 5] {
            let s = sse_frames(stream::iter(
                byte_chunks(payload.as_bytes(), size)
                    .into_iter()
                    .map(Ok::<bytes::Bytes, std::io::Error>),
            ));
            let frames: Vec<SseFrame> = s.map(|r| r.expect("frame")).collect().await;
            assert_eq!(frames.len(), 1, "chunk size {size}");
            assert_eq!(frames[0].data, "{\"text\":\"ä 😀 中文\"}");
            assert!(!frames[0].data.contains('\u{fffd}'));
        }
    }

    #[tokio::test]
    async fn frame_without_separator_is_capped() {
        // PROV-6 regression: endless bytes with no separator must
        // error once, then end — never buffer unboundedly.
        let big = "x".repeat(64);
        let s = sse_frames_capped(bytes_stream(vec![Box::leak(big.into_boxed_str())]), 16);
        let mut s = Box::pin(s);
        let first = s.next().await.expect("one item");
        let err = first.expect_err("cap error");
        assert!(err.contains("exceeds 16 byte cap"), "got: {err}");
        assert!(s.next().await.is_none(), "stream ends after cap error");
    }

    #[tokio::test]
    async fn comments_and_multiline_data_frame() {
        let s = sse_frames(bytes_stream(vec![
            ": keepalive\ndata: first\ndata: second\n\n",
        ]));
        let frames: Vec<SseFrame> = s.map(|r| r.expect("frame")).collect().await;
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "first\nsecond");
        assert_eq!(frames[0].event, None);
    }
}
