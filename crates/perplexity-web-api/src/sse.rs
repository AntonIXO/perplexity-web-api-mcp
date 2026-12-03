use crate::error::{Error, Result};
use crate::parse::parse_sse_event;
use crate::types::SearchEvent;
use bytes::{Bytes, BytesMut};
use futures_util::Stream;
use memchr::memchr;
use std::pin::Pin;

use std::task::{Context, Poll};

pin_project_lite::pin_project! {
    pub struct SseStream<S> {
        #[pin]
        inner: S,
        buffer: BytesMut,
        event_type: Bytes,
        data: Vec<u8>,
        finished: bool,
    }
}

impl<S> SseStream<S>
where
    S: Stream<Item = std::result::Result<Bytes, rquest::Error>>,
{
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            buffer: BytesMut::new(),
            event_type: Bytes::new(),
            data: Vec::new(),
            finished: false,
        }
    }
}

impl<S> Stream for SseStream<S>
where
    S: Stream<Item = std::result::Result<Bytes, rquest::Error>>,
{
    type Item = Result<SearchEvent>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();

        if *this.finished {
            return Poll::Ready(None);
        }

        loop {
            // Consume all buffered lines before polling the HTTP body. A comment or
            // an unknown event can share a chunk with the completed response.
            while let Some(end) = memchr(b'\n', this.buffer) {
                let mut line = this.buffer.split_to(end + 1).freeze();
                line.truncate(end);
                if line.last() == Some(&b'\r') {
                    line.truncate(end - 1);
                }
                if line.is_empty() {
                    let event_type = std::mem::take(this.event_type);
                    let data = std::mem::take(this.data);
                    if event_type == b"end_of_stream"[..] || data == b"[DONE]" {
                        *this.finished = true;
                        return Poll::Ready(None);
                    }
                    if !data.is_empty()
                        && (event_type.is_empty() || event_type == b"message"[..])
                    {
                        let event = std::str::from_utf8(&data)
                            .map_err(|_| Error::InvalidUtf8)
                            .and_then(parse_sse_event);
                        return Poll::Ready(Some(event));
                    }
                } else if line.starts_with(b"event:") {
                    let start = 6 + usize::from(line.get(6) == Some(&b' '));
                    *this.event_type = line.slice(start..);
                } else if let Some(data) = line.strip_prefix(b"data:") {
                    if !this.data.is_empty() {
                        this.data.push(b'\n');
                    }
                    this.data.extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
                }
            }

            match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    this.buffer.extend_from_slice(&chunk);
                }
                Poll::Ready(Some(Err(e))) => {
                    *this.finished = true;
                    return Poll::Ready(Some(Err(Error::SearchRequest(e))));
                }
                Poll::Ready(None) => {
                    *this.finished = true;
                    return Poll::Ready(None);
                }
                Poll::Pending => {
                    return Poll::Pending;
                }
            }
        }
    }
}
