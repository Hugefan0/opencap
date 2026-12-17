//! Flush the input before each request, as a half-duplex RTU master does: anything already
//! received when we are about to send is a late reply to an earlier request (for instance a
//! FC43 answer that arrived after its timeout, #167) and must not be read as the answer to
//! this one. Placed under `LocalEcho`, so the echo of our own request (read after the write)
//! is not touched.

use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub struct FlushBeforeWrite<T> {
    inner: T,
    /// true once a write started and until it is fully accepted (drain once per request frame)
    flushed: bool,
}

impl<T> FlushBeforeWrite<T> {
    pub fn new(inner: T) -> Self {
        Self { inner, flushed: false }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for FlushBeforeWrite<T> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin> AsyncWrite for FlushBeforeWrite<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = &mut *self;
        if !this.flushed {
            let mut scratch = [0u8; 256];
            loop {
                let mut rb = ReadBuf::new(&mut scratch);
                match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Ready(Ok(())) if !rb.filled().is_empty() => continue, // stale bytes: drop
                    _ => break, // nothing waiting, end of stream or error (the write reports it)
                }
            }
            this.flushed = true;
        }
        let res = Pin::new(&mut this.inner).poll_write(cx, buf);
        if matches!(res, Poll::Ready(_)) {
            this.flushed = false;
        }
        res
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn bytes_waiting_before_a_write_are_dropped() {
        let (ours, mut peer) = tokio::io::duplex(256);
        let mut line = FlushBeforeWrite::new(ours);
        peer.write_all(b"late").await.unwrap();
        line.write_all(b"req").await.unwrap();
        peer.write_all(b"fresh").await.unwrap();
        let mut got = [0u8; 5];
        line.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"fresh");
        let mut sent = [0u8; 3];
        peer.read_exact(&mut sent).await.unwrap();
        assert_eq!(&sent, b"req");
    }
}
