//! What every backend has around its page: one request at a time, a deadline,
//! and cleanup that the deadline does not cut short.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

use super::{
    resolve::{Page, resolve_page},
    types::{Client, Request, Resolved},
};
use crate::ctx::Ctx;

/// The browser was closed before the request could use it.
#[derive(Debug)]
pub struct Closed;

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the browser is closed")
    }
}

impl std::error::Error for Closed {}

const USER_AGENT_BUDGET: Duration = Duration::from_secs(15);
const TIDY_BUDGET: Duration = Duration::from_secs(15);

/// A backend: a browser that can be started and stopped.
#[async_trait]
pub trait Backend: Page + 'static {
    /// Starts everything. May be cancelled at any `await`, so each process and
    /// directory has to be stored in `self` as soon as it exists.
    async fn start(&mut self) -> Result<()>;

    /// Tells the driver how long the coming request may take.
    async fn set_budget(&mut self, _: Duration) {}

    /// Undoes what a request leaves behind, finished or cancelled: a selected
    /// frame, windows the page opened, a navigation that still runs.
    async fn tidy(&mut self);

    /// Stops everything `start` got to, and waits for it. Idempotent.
    async fn close(&mut self);

    fn log_html(&self) -> bool;
}

/// Starts a backend, or cleans up after the attempt.
pub async fn launch<B: Backend>(ctx: &Ctx, mut backend: B) -> Result<Arc<dyn Client>> {
    let started = match ctx.run(backend.start()).await {
        Ok(started) => started,
        Err(err) => Err(err).context("start the browser"),
    };
    if let Err(err) = started {
        backend.close().await;
        return Err(err);
    }
    Ok(Arc::new(Running {
        backend: Arc::new(Mutex::new(Some(backend))),
        closing: CancellationToken::new(),
    }))
}

struct Running<B> {
    /// Empty once closed.
    backend: Arc<Mutex<Option<B>>>,
    closing: CancellationToken,
}

impl<B: Backend> Running<B> {
    async fn lock(&self, ctx: &Ctx) -> Result<OwnedMutexGuard<Option<B>>> {
        Ok(ctx.run(self.backend.clone().lock_owned()).await?)
    }
}

#[async_trait]
impl<B: Backend> Client for Running<B> {
    async fn user_agent(&self, ctx: &Ctx) -> Result<String> {
        let ctx = ctx.with_timeout(USER_AGENT_BUDGET);
        let mut guard = self.lock(&ctx).await?;
        let backend = guard.as_mut().ok_or(Closed)?;
        ctx.run(backend.user_agent()).await?
    }

    async fn resolve(&self, ctx: &Ctx, req: Request) -> Result<Resolved> {
        // Waiting for the previous request does not count.
        let mut guard = self.lock(ctx).await?;
        let backend = guard.as_mut().ok_or(Closed)?;

        let budget = Duration::from_millis(req.max_timeout_ms.max(1) as u64);
        let log_html = backend.log_html();
        let solve = async {
            backend.set_budget(budget).await;
            resolve_page(backend, &req, log_html).await
        };
        let result = ctx.with_timeout(budget).run(solve).await;

        // In the background, holding the lock: the answer need not wait, but
        // the next request does. After a timeout the driver may be busy with
        // the abandoned command for a while.
        let closing = self.closing.clone();
        tokio::spawn(async move {
            let Some(backend) = guard.as_mut() else {
                return;
            };
            tokio::select! {
                tidied = tokio::time::timeout(TIDY_BUDGET, backend.tidy()) => {
                    if tidied.is_err() {
                        tracing::warn!("the browser did not settle after a request");
                    }
                }
                () = closing.cancelled() => {}
            }
        });
        result?
    }

    /// Waits for a request, but not for the tidying after it.
    async fn close(&self) {
        self.closing.cancel();
        if let Some(mut backend) = self.backend.lock().await.take() {
            backend.close().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::time::Instant;

    use super::*;
    use crate::{browser::resolve::testing::FakePage, ctx::is_deadline};

    #[async_trait]
    impl Backend for FakePage {
        async fn start(&mut self) -> Result<()> {
            tokio::time::sleep(self.start_time).await;
            Ok(())
        }
        async fn tidy(&mut self) {
            tokio::time::sleep(self.tidy_time).await;
        }
        async fn close(&mut self) {
            self.closed.fetch_add(1, Ordering::SeqCst);
        }
        fn log_html(&self) -> bool {
            false
        }
    }

    const SECOND: Duration = Duration::from_secs(1);

    /// A challenge that takes ten seconds, and a slow driver.
    fn slow() -> (FakePage, Arc<AtomicUsize>) {
        let page = FakePage {
            challenge: true,
            solve_time: 10 * SECOND,
            tidy_time: 5 * SECOND,
            ..FakePage::default()
        };
        let closed = page.closed.clone();
        (page, closed)
    }

    fn request(max_timeout_ms: i64) -> Request {
        Request {
            max_timeout_ms,
            ..Request::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_that_takes_too_long_is_cleaned_up() {
        let page = FakePage {
            start_time: 60 * SECOND,
            ..FakePage::default()
        };
        let closed = page.closed.clone();
        let ctx = Ctx::background().with_timeout(SECOND);
        assert!(is_deadline(&launch(&ctx, page).await.err().unwrap()));
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_does_not_wait_for_tidying_but_the_next_request_does() {
        let (ctx, (page, _)) = (Ctx::background(), slow());
        let client = launch(&ctx, page).await.unwrap();
        let start = Instant::now();
        let err = client.resolve(&ctx, request(2000)).await.unwrap_err();
        assert!(is_deadline(&err), "{err:#}");
        assert_eq!(start.elapsed(), 2 * SECOND);
        // Its own time only starts when the browser is ready for it.
        let got = client.resolve(&ctx, request(11_000)).await.unwrap();
        assert_eq!(got.message, "Challenge solved!");
        assert_eq!(start.elapsed(), 17 * SECOND);
    }

    #[tokio::test(start_paused = true)]
    async fn closing_waits_for_a_request_but_not_for_tidying() {
        let (ctx, (page, closed)) = (Ctx::background(), slow());
        let client = launch(&ctx, page).await.unwrap();
        let start = Instant::now();
        let close = async {
            tokio::time::sleep(SECOND).await;
            client.close().await;
        };
        let (got, ()) = tokio::join!(client.resolve(&ctx, request(60_000)), close);
        assert!(got.is_ok());
        assert_eq!(start.elapsed(), 10 * SECOND);
        client.close().await;
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        let err = client.resolve(&ctx, request(1000)).await.unwrap_err();
        assert!(err.is::<Closed>());
    }
}
