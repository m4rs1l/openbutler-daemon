//! A WebSocket carried as a byte stream.
//!
//! The connection layer speaks frames over `AsyncRead + AsyncWrite` and knows
//! nothing about transports. A browser or any WebSocket client is a message
//! pipe, not a byte stream, so this adapter bridges the two: reads take the
//! payload of each incoming message, and a flush sends whatever the layer
//! buffered as one binary message. Frames stay newline-delimited inside the
//! payload, so the same `FrameDecoder` reads them on both ends.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::extract::ws::{Message, WebSocket};
use futures_util::{Sink, Stream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// One WebSocket seen as a duplex byte stream.
pub struct WsStream {
    inner: WebSocket,
    read: Vec<u8>,
    read_at: usize,
    write: Vec<u8>,
}

impl WsStream {
    pub fn new(inner: WebSocket) -> Self {
        Self {
            inner,
            read: Vec::new(),
            read_at: 0,
            write: Vec::new(),
        }
    }
}

impl AsyncRead for WsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.read_at < this.read.len() {
                let take = (this.read.len() - this.read_at).min(buf.remaining());
                buf.put_slice(&this.read[this.read_at..this.read_at + take]);
                this.read_at += take;
                if this.read_at == this.read.len() {
                    this.read.clear();
                    this.read_at = 0;
                }
                return Poll::Ready(Ok(()));
            }
            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                // A closed socket is EOF, and a read of nothing is how the
                // connection layer learns the peer is gone.
                Poll::Ready(None) | Poll::Ready(Some(Ok(Message::Close(_)))) => {
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Err(error))) => {
                    return Poll::Ready(Err(io::Error::other(error.to_string())));
                }
                Poll::Ready(Some(Ok(Message::Binary(bytes)))) => {
                    this.read = bytes.to_vec();
                    this.read_at = 0;
                }
                Poll::Ready(Some(Ok(Message::Text(text)))) => {
                    this.read = text.as_str().as_bytes().to_vec();
                    this.read_at = 0;
                }
                Poll::Ready(Some(Ok(_))) => {}
            }
        }
    }
}

impl AsyncWrite for WsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.write.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.write.is_empty() {
            return Poll::Ready(Ok(()));
        }
        match Pin::new(&mut this.inner).poll_ready(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(error)) => {
                return Poll::Ready(Err(io::Error::other(error.to_string())));
            }
            Poll::Ready(Ok(())) => {}
        }
        let bytes = std::mem::take(&mut this.write);
        if let Err(error) = Pin::new(&mut this.inner).start_send(Message::Binary(bytes.into())) {
            return Poll::Ready(Err(io::Error::other(error.to_string())));
        }
        Pin::new(&mut this.inner)
            .poll_flush(cx)
            .map_err(|error| io::Error::other(error.to_string()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.inner)
            .poll_close(cx)
            .map_err(|error| io::Error::other(error.to_string()))
    }
}
