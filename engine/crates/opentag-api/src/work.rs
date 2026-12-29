//! Where the work of a handler runs. A few async threads serve all connections, and what changes something shares them with MQTT and
//! the servers (D-656, D-789), so a handler that computes much or waits for the disk does it elsewhere.

use std::num::NonZeroUsize;
use std::sync::OnceLock;

use axum::http::StatusCode;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;

use crate::answer::Problem;

/// Half the cores, at least one: the API cannot take them all.
fn half_the_cores() -> usize {
    let cores = std::thread::available_parallelism().map_or(2, NonZeroUsize::get);
    (cores / 2).max(1)
}

/// At most this many heavy answers are built at once.
fn heavy_permits() -> &'static Semaphore {
    static PERMITS: OnceLock<Semaphore> = OnceLock::new();
    PERMITS.get_or_init(|| Semaphore::new(half_the_cores()))
}

/// At most this many passwords are hashed at once, each with 19 MiB of memory (RFC 0005 section 2).
fn hash_permits() -> &'static Semaphore {
    static PERMITS: OnceLock<Semaphore> = OnceLock::new();
    PERMITS.get_or_init(|| Semaphore::new(half_the_cores().min(2)))
}

/// Build an answer that takes the processor: a read of the configuration, a document with every device in it. A panic in
/// `f` is a panic of the caller.
pub(crate) async fn off_runtime<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    under(heavy_permits(), f).await
}

/// The permit goes with the work, which goes on when the client that asked for it has left.
async fn under<T: Send + 'static>(permits: &'static Semaphore, f: impl FnOnce() -> T + Send + 'static) -> T {
    let permit = permits.acquire().await.expect("the semaphore is never closed");
    let work = move || {
        let _permit = permit;
        f()
    };
    match spawn_blocking(work).await {
        Ok(v) => v,
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    }
}

/// Do something that waits for the disk or for a lock: a change, an entry of the audit log, a query. A panic in `f` is a
/// 500 that says "{what} failed".
pub(crate) async fn blocking<T: Send + 'static>(
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Problem> {
    let done = spawn_blocking(f).await;
    done.map_err(|e| Problem::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{what} failed: {e}")))
}

/// [`blocking`] for a read of the history, which can compute for seconds. They have a limit of their own, so the other heavy
/// answers do not wait for them.
pub(crate) async fn read_history<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, Problem> {
    static PERMITS: OnceLock<Semaphore> = OnceLock::new();
    limited(PERMITS.get_or_init(|| Semaphore::new(half_the_cores())), "the read of the history", f).await
}

/// [`blocking`] for work that hashes a password.
pub(crate) async fn hashing<T: Send + 'static>(
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Problem> {
    limited(hash_permits(), what, f).await
}

/// [`blocking`] with a permit, which goes with the work: it goes on when the client that asked for it has left, and counts until it
/// is done.
async fn limited<T: Send + 'static>(
    permits: &'static Semaphore,
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Problem> {
    let permit = permits.acquire().await.expect("the semaphore is never closed");
    let work = move || {
        let _permit = permit;
        f()
    };
    blocking(what, work).await
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use opentag_testkit::wait::eventually;

    use super::*;

    #[tokio::test]
    async fn work_whose_client_has_left_still_counts() {
        static ONE: Semaphore = Semaphore::const_new(1);
        let (begun, has_begun) = mpsc::channel();
        let (go_on, may_go_on) = mpsc::channel::<()>();
        let client = tokio::spawn(under(&ONE, move || {
            begun.send(()).unwrap();
            may_go_on.recv().unwrap();
        }));
        eventually("the work has begun", 20, || has_begun.try_recv().is_ok()).await;
        client.abort();
        assert!(client.await.is_err(), "the client is gone");
        assert_eq!(ONE.available_permits(), 0, "the work goes on");
        go_on.send(()).unwrap();
        eventually("the permit is back", 20, || ONE.available_permits() == 1).await;
    }

    /// Also when the clients have gone: closing a connection is no way to have more hashed at once.
    #[tokio::test]
    async fn at_most_two_passwords_are_hashed_at_once_and_on_half_the_cores() {
        let most = half_the_cores().min(2);
        let (begun, has_begun) = mpsc::channel();
        let (go_on, may_go_on) = mpsc::channel::<()>();
        let may_go_on = std::sync::Arc::new(std::sync::Mutex::new(may_go_on));
        let clients: Vec<_> = (0..6)
            .map(|_| {
                let (begun, may_go_on) = (begun.clone(), may_go_on.clone());
                tokio::spawn(hashing("a test", move || {
                    begun.send(()).unwrap();
                    let _ = may_go_on.lock().unwrap().recv();
                }))
            })
            .collect();
        let mut n = 0;
        eventually("the first have begun", 20, || {
            n += has_begun.try_iter().count();
            n == most
        })
        .await;
        for client in &clients[..most] {
            client.abort();
        }
        tokio::task::yield_now().await;
        assert_eq!((hash_permits().available_permits(), has_begun.try_iter().count()), (0, 0), "their work goes on");
        drop(go_on);
        for client in clients.into_iter().skip(most) {
            client.await.unwrap().unwrap();
        }
        eventually("the permits are back", 20, || hash_permits().available_permits() == most).await;
    }
}
