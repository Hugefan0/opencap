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
    /// true from the first write of a request frame until the frame is flushed: the input is drained
    /// once per frame, not before every partial write (with local echo on, a drain between two parts
    /// of one frame would discard the echo of the first part)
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
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let res = Pin::new(&mut self.inner).poll_flush(cx);
        if res.is_ready() {
            // the frame is out: the next write starts a new request and drains again
            self.flushed = false;
        }
        res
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

    #[tokio::test]
    async fn bytes_that_arrive_between_two_parts_of_one_frame_are_kept() {
        let (ours, mut peer) = tokio::io::duplex(256);
        let mut line = FlushBeforeWrite::new(ours);
        line.write_all(b"re").await.unwrap();
        peer.write_all(b"echo").await.unwrap(); // e.g. the echo of the first part
        line.write_all(b"q").await.unwrap();
        line.flush().await.unwrap();
        let mut got = [0u8; 4];
        line.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"echo");
        // after the flush, the next frame drains again
        peer.write_all(b"late").await.unwrap();
        line.write_all(b"next").await.unwrap();
        line.flush().await.unwrap();
        peer.write_all(b"ok").await.unwrap();
        let mut got = [0u8; 2];
        line.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ok");
    }
}
