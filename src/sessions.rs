//! Browsers that live longer than one request.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
use tokio::sync::watch;

use crate::{
    browser::{Client, Proxy, factory::Factory},
    config::Config,
    ctx::Ctx,
};

/// Also what a request gets whose session is destroyed underneath it.
pub const NO_SESSION: &str = "The session doesn't exist.";

/// The outcome of starting a browser. An error is kept as its text, because
/// everybody who waits for the browser gets it.
type Started = Result<Arc<dyn Client>, String>;

pub struct Session {
    pub id: String,
    /// Also for a replacement once the session is too old.
    pub proxy: Option<Proxy>,
    created: Mutex<Instant>,
    browser: watch::Receiver<Option<Started>>,
}

impl Session {
    /// Waits until the browser has started.
    pub async fn browser(&self) -> Result<Arc<dyn Client>> {
        let mut browser = self.browser.clone();
        let started = browser.wait_for(Option::is_some).await;
        match started.as_deref() {
            Ok(Some(Ok(client))) => Ok(client.clone()),
            Ok(Some(Err(err))) => Err(anyhow!("{err}")),
            _ => Err(anyhow!(NO_SESSION)),
        }
    }

    /// Waits for a start or a request that is under way.
    async fn close(&self) {
        if let Ok(browser) = self.browser().await {
            browser.close().await;
        }
    }

    fn age(&self) -> Duration {
        self.created.lock().unwrap().elapsed()
    }
}

pub struct Sessions {
    factory: Arc<dyn Factory>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

impl Sessions {
    pub fn new(factory: Arc<dyn Factory>) -> Sessions {
        Sessions {
            factory,
            sessions: Mutex::default(),
        }
    }

    /// The session `id`, started if there is none, and whether it was. An empty
    /// `id` gets a random one.
    ///
    /// The session is entered before its browser starts and the lock is not held
    /// meanwhile: a start takes seconds, or minutes with a download. Others who
    /// want the same session wait for this browser.
    pub async fn create(
        &self,
        ctx: &Ctx,
        config: &Config,
        id: &str,
        proxy: Option<Proxy>,
    ) -> Result<(Arc<Session>, bool)> {
        let id = match id {
            "" => random_id(),
            id => id.to_string(),
        };
        let (started, browser) = watch::channel(None);
        let entered = {
            let mut sessions = self.sessions.lock().unwrap();
            match sessions.get(&id) {
                Some(existing) => Err(existing.clone()),
                None => {
                    let session = Arc::new(Session {
                        id: id.clone(),
                        proxy,
                        created: Mutex::new(Instant::now()),
                        browser,
                    });
                    sessions.insert(id, session.clone());
                    Ok(session)
                }
            }
        };
        let session = match entered {
            Ok(session) => session,
            Err(existing) => {
                ctx.run(existing.browser()).await??;
                return Ok((existing, false));
            }
        };

        // The config decides the user agent, never what an earlier browser
        // reported. See `BrowserConfig::startup_user_agent`.
        let created = self
            .factory
            .create(ctx, config, session.proxy.as_ref())
            .await;
        let failure = created
            .as_ref()
            .err()
            .map(|err| format!("create browser session: {err:#}"));
        let _ = started.send(Some(
            created.map_err(|_| failure.clone().unwrap_or_default()),
        ));
        if let Some(failure) = failure {
            self.remove(&session);
            return Err(anyhow!(failure));
        }
        // Whoever destroyed it meanwhile waits for the browser and closes it.
        let is_current = {
            let sessions = self.sessions.lock().unwrap();
            sessions
                .get(&session.id)
                .is_some_and(|own| Arc::ptr_eq(own, &session))
        };
        match is_current {
            true => Ok((session, true)),
            false => Err(anyhow!(NO_SESSION)),
        }
    }

    /// Like [`Sessions::create`], but replaces a session older than `ttl`
    /// (unless zero). The new one gets the proxy of the old one: without it the
    /// traffic would silently use the real IP.
    pub async fn get(
        &self,
        ctx: &Ctx,
        config: &Config,
        id: &str,
        proxy: Option<Proxy>,
        ttl: Duration,
    ) -> Result<Arc<Session>> {
        let (session, fresh) = self.create(ctx, config, id, proxy).await?;
        if ttl.is_zero() || fresh || session.age() <= ttl {
            return Ok(session);
        }
        if self.remove(&session) {
            session.close().await;
        }
        let proxy = session.proxy.clone();
        Ok(self.create(ctx, config, id, proxy).await?.0)
    }

    /// Forgets this very session, not another one with its id.
    fn remove(&self, session: &Arc<Session>) -> bool {
        let mut sessions = self.sessions.lock().unwrap();
        let is_current = sessions
            .get(&session.id)
            .is_some_and(|own| Arc::ptr_eq(own, session));
        if is_current {
            sessions.remove(&session.id);
        }
        is_current
    }

    /// `false` if there is no such session.
    pub async fn destroy(&self, id: &str) -> bool {
        let session = self.sessions.lock().unwrap().remove(id);
        match session {
            Some(session) => {
                session.close().await;
                true
            }
            None => false,
        }
    }

    pub async fn destroy_all(&self) {
        let sessions = std::mem::take(&mut *self.sessions.lock().unwrap());
        futures_util::future::join_all(sessions.values().map(|session| session.close())).await;
    }

    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.sessions.lock().unwrap().keys().cloned().collect();
        ids.sort();
        ids
    }
}

fn random_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the system has random numbers");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
pub mod testing {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::bail;
    use async_trait::async_trait;

    use super::*;
    use crate::browser::{Cookie, Request, Resolved, Solution};

    #[derive(Default)]
    pub struct FakeBrowser {
        pub closed: AtomicUsize,
        pub requests: Mutex<Vec<Request>>,
        solve_time: Duration,
        cookies: Vec<Cookie>,
    }

    #[async_trait]
    impl Client for FakeBrowser {
        async fn user_agent(&self, _: &Ctx) -> Result<String> {
            Ok("fake-ua".into())
        }
        async fn resolve(&self, ctx: &Ctx, req: Request) -> Result<Resolved> {
            self.requests.lock().unwrap().push(req.clone());
            let budget = Duration::from_millis(req.max_timeout_ms as u64);
            let work = tokio::time::sleep(self.solve_time);
            ctx.with_timeout(budget).run(work).await?;
            Ok(Resolved {
                solution: Solution {
                    url: req.url,
                    status: 200,
                    user_agent: "fake-ua".into(),
                    cookies: self.cookies.clone(),
                    ..Solution::default()
                },
                message: "Challenge not detected!".into(),
            })
        }
        async fn close(&self) {
            self.closed.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    pub struct FakeFactory {
        pub start_time: Duration,
        pub solve_time: Duration,
        /// What every browser brings back.
        pub cookies: Vec<Cookie>,
        pub fails: Mutex<bool>,
        pub browsers: Mutex<Vec<Arc<FakeBrowser>>>,
        pub launches: Mutex<Vec<(Config, Option<Proxy>)>>,
    }

    impl FakeFactory {
        pub fn closed(&self) -> Vec<usize> {
            let browsers = self.browsers.lock().unwrap();
            browsers
                .iter()
                .map(|b| b.closed.load(Ordering::SeqCst))
                .collect()
        }
    }

    #[async_trait]
    impl Factory for FakeFactory {
        async fn create(
            &self,
            ctx: &Ctx,
            config: &Config,
            proxy: Option<&Proxy>,
        ) -> Result<Arc<dyn Client>> {
            self.launches
                .lock()
                .unwrap()
                .push((config.clone(), proxy.cloned()));
            ctx.run(tokio::time::sleep(self.start_time)).await?;
            if *self.fails.lock().unwrap() {
                bail!("boom");
            }
            let browser = Arc::new(FakeBrowser {
                solve_time: self.solve_time,
                cookies: self.cookies.clone(),
                ..FakeBrowser::default()
            });
            self.browsers.lock().unwrap().push(browser.clone());
            Ok(browser)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};

    fn store(start_time: Duration) -> (Arc<Sessions>, Arc<FakeFactory>) {
        let factory = Arc::new(FakeFactory {
            start_time,
            ..FakeFactory::default()
        });
        (Arc::new(Sessions::new(factory.clone())), factory)
    }

    async fn create(store: &Sessions, id: &str) -> Result<(Arc<Session>, bool)> {
        store
            .create(&Ctx::background(), &Config::default(), id, None)
            .await
    }

    const HOUR: Duration = Duration::from_secs(3600);

    async fn get(store: &Sessions, id: &str, proxy: Option<Proxy>, ttl: Duration) -> Arc<Session> {
        let (ctx, config) = (Ctx::background(), Config::default());
        store.get(&ctx, &config, id, proxy, ttl).await.unwrap()
    }

    #[tokio::test]
    async fn a_session_is_reused_until_destroyed() {
        let (store, factory) = store(Duration::ZERO);
        let (first, fresh) = create(&store, "s").await.unwrap();
        assert!(fresh);
        let (second, fresh) = create(&store, "s").await.unwrap();
        assert!(!fresh && Arc::ptr_eq(&first, &second));
        create(&store, "a").await.unwrap();
        assert_eq!(store.ids(), ["a", "s"]);
        assert!(store.destroy("s").await);
        assert!(!store.destroy("s").await);
        assert_eq!(factory.closed(), [1, 0]);
        store.destroy_all().await;
        assert_eq!(factory.closed(), [1, 1]);
        assert_eq!(store.ids(), [""; 0]);
    }

    #[tokio::test]
    async fn an_id_is_made_up_when_there_is_none() {
        let (store, _) = store(Duration::ZERO);
        let first = create(&store, "").await.unwrap().0;
        let second = create(&store, "").await.unwrap().0;
        assert_eq!(first.id.len(), 32);
        assert_ne!(first.id, second.id);
    }

    #[tokio::test]
    async fn a_failed_start_leaves_nothing_behind() {
        let (store, factory) = store(Duration::ZERO);
        *factory.fails.lock().unwrap() = true;
        let err = create(&store, "s").await.err().unwrap();
        assert_eq!(err.to_string(), "create browser session: boom");
        assert_eq!(store.ids(), [""; 0]);
        *factory.fails.lock().unwrap() = false;
        assert!(create(&store, "s").await.unwrap().1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_start_blocks_nobody_else() {
        let (store, factory) = store(Duration::from_secs(5));
        let started = tokio::time::Instant::now();
        // Four sessions, two of them wanted twice.
        let ids = ["a", "b", "c", "d", "a", "b"];
        let all = futures_util::future::join_all(ids.map(|id| create(&store, id)));
        let probe = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(store.ids().len(), 4);
            assert!(!store.destroy("nobody").await);
            started.elapsed()
        };
        let (all, probed) = tokio::join!(all, probe);
        assert_eq!(probed, Duration::from_secs(1));
        assert_eq!(started.elapsed(), Duration::from_secs(5));
        let fresh = all.into_iter().filter(|r| r.as_ref().unwrap().1).count();
        assert_eq!((fresh, factory.browsers.lock().unwrap().len()), (4, 4));
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_destroyed_while_it_starts_is_closed() {
        let (store, factory) = store(Duration::from_secs(5));
        let destroy = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            store.destroy_all().await;
        };
        let (created, ()) = tokio::join!(create(&store, "s"), destroy);
        assert_eq!(created.err().unwrap().to_string(), NO_SESSION);
        assert_eq!(factory.closed(), [1]);
        assert_eq!(store.ids(), [""; 0]);
    }

    #[tokio::test]
    async fn an_old_session_is_replaced_and_keeps_its_proxy() {
        let (store, factory) = store(Duration::ZERO);
        let proxy = Some(Proxy {
            url: "http://p:1".into(),
            ..Proxy::default()
        });
        let first = get(&store, "s", proxy.clone(), HOUR).await;
        *first.created.lock().unwrap() = Instant::now() - 2 * HOUR;
        // Without a limit it may get as old as it likes.
        assert!(Arc::ptr_eq(
            &first,
            &get(&store, "s", None, Duration::ZERO).await
        ));

        let second = get(&store, "s", None, HOUR).await;
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(factory.closed(), [1, 0]);
        let launches = factory.launches.lock().unwrap();
        assert!(launches.iter().all(|(_, used)| *used == proxy));
    }
}
