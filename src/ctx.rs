//! A request's deadline and its cancellation, in one value.
//!
//! Work under a [`Ctx`] is cancelled by dropping its future, which skips
//! everything after the current `await`. So cleanup never belongs inside
//! [`Ctx::run`]: the caller runs it afterwards, with a budget of its own.

use std::{future::Future, time::Duration};

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtxError {
    DeadlineExceeded,
    Canceled,
}

impl std::fmt::Display for CtxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CtxError::DeadlineExceeded => "deadline exceeded",
            CtxError::Canceled => "request canceled",
        })
    }
}

impl std::error::Error for CtxError {}

#[derive(Clone, Debug, Default)]
pub struct Ctx {
    deadline: Option<Instant>,
    cancel: CancellationToken,
}

impl Ctx {
    /// Never expires and is never cancelled.
    pub fn background() -> Ctx {
        Ctx::default()
    }

    pub fn with_cancel(cancel: CancellationToken) -> Ctx {
        Ctx {
            deadline: None,
            cancel,
        }
    }

    /// The same context, limited to `budget` from now; an earlier deadline stays.
    pub fn with_timeout(&self, budget: Duration) -> Ctx {
        let deadline = Instant::now() + budget;
        Ctx {
            deadline: Some(self.deadline.map_or(deadline, |own| own.min(deadline))),
            cancel: self.cancel.clone(),
        }
    }

    /// Runs `future` until it finishes, the deadline passes or the context is
    /// cancelled, whichever comes first.
    pub async fn run<F: Future>(&self, future: F) -> Result<F::Output, CtxError> {
        let expired = async {
            match self.deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(CtxError::Canceled),
            () = expired => Err(CtxError::DeadlineExceeded),
            output = future => Ok(output),
        }
    }
}

/// Whether `err` comes from a deadline: the request's own, or an HTTP client's.
pub fn is_deadline(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<CtxError>() == Some(&CtxError::DeadlineExceeded)
            || cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout)
            || cause.is::<tokio::time::error::Elapsed>()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_earlier_deadline_wins() {
        let ctx = Ctx::background()
            .with_timeout(Duration::from_secs(1))
            .with_timeout(Duration::from_secs(60));
        let started = Instant::now();
        let out = ctx.run(std::future::pending::<()>()).await;
        assert_eq!(out, Err(CtxError::DeadlineExceeded));
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn cancellation_is_not_a_deadline() {
        let token = CancellationToken::new();
        let ctx = Ctx::with_cancel(token.clone()).with_timeout(Duration::from_secs(60));
        token.cancel();
        let err = ctx.run(std::future::pending::<()>()).await.unwrap_err();
        assert_eq!(err, CtxError::Canceled);
        assert!(!is_deadline(&anyhow::Error::new(err).context("navigate")));
        let late = anyhow::Error::new(CtxError::DeadlineExceeded).context("navigate");
        assert!(is_deadline(&late));
    }
}
