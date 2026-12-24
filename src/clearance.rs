//! The cookies that prove a solved challenge, kept for later requests.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use tokio::{sync::OwnedMutexGuard, time::Instant};
use url::Url;

use crate::browser::{Cookie, Proxy, Solution, common::proves_clearance};

/// What Cloudflare lets a solved challenge count for, unless the site changes
/// it. The date in the cookie itself is a year away and means nothing.
const MAX_AGE: Duration = Duration::from_secs(30 * 60);

/// Cookies of Cloudflare and DDoS-Guard. Those of the site stay out: they may
/// be somebody's login, and the cache is for everybody.
const PREFIXES: [&str; 3] = ["cf_", "__cf", "__ddg"];

/// Bound to the user agent, and to the address that it was given to.
#[derive(Debug, PartialEq)]
pub struct Clearance {
    pub user_agent: String,
    pub cookies: Vec<Cookie>,
    /// The address of the site where it was accepted from us, once that is known.
    /// See `Service::send_cleared`.
    pub accepted_at: OnceLock<IpAddr>,
}

impl Clearance {
    /// Whether it has a cookie of this name.
    pub fn has(&self, name: &str) -> bool {
        self.cookies.iter().any(|cookie| cookie.name == name)
    }

    /// The part of a solution that is of use on `host`.
    fn of(solution: &Solution, host: &str) -> Option<Clearance> {
        let ours = |cookie: &&Cookie| {
            let domain = cookie.domain.trim_start_matches('.').to_lowercase();
            let subdomain = host.strip_suffix(&domain);
            PREFIXES.iter().any(|start| cookie.name.starts_with(start))
                && (domain.is_empty()
                    || subdomain.is_some_and(|s| s.is_empty() || s.ends_with('.')))
        };
        let clearance = Clearance {
            user_agent: solution.user_agent.clone(),
            cookies: solution.cookies.iter().filter(ours).cloned().collect(),
            accepted_at: OnceLock::new(),
        };
        let mut cookies = clearance.cookies.iter();
        let is_proof = cookies.any(|cookie| proves_clearance(&cookie.name));
        is_proof.then_some(clearance)
    }
}

/// A host, seen from an address.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    host: String,
    proxy: Option<Proxy>,
}

impl Key {
    fn new(url: &str, proxy: Option<&Proxy>) -> Option<Key> {
        Some(Key {
            host: Url::parse(url).ok()?.host_str()?.to_string(),
            proxy: proxy.cloned(),
        })
    }
}

#[derive(Default)]
pub struct Clearances {
    known: Mutex<HashMap<Key, (Instant, Arc<Clearance>)>>,
    turns: Mutex<HashMap<Key, Weak<tokio::sync::Mutex<()>>>>,
}

impl Clearances {
    pub fn get(&self, url: &str, proxy: Option<&Proxy>) -> Option<Arc<Clearance>> {
        let known = self.known.lock().unwrap();
        let (stored, clearance) = known.get(&Key::new(url, proxy)?)?;
        (stored.elapsed() < MAX_AGE).then(|| clearance.clone())
    }

    /// Keeps what a browser brought back from `url`, for that host and for the
    /// one it was led to.
    pub fn store(&self, url: &str, proxy: Option<&Proxy>, solution: &Solution) {
        let mut known = self.known.lock().unwrap();
        known.retain(|_, (stored, _)| stored.elapsed() < MAX_AGE);
        for url in [url, &solution.url] {
            if let Some(key) = Key::new(url, proxy)
                && let Some(clearance) = Clearance::of(solution, &key.host)
            {
                known.insert(key, (Instant::now(), Arc::new(clearance)));
            }
        }
    }

    pub fn forget(&self, url: &str, proxy: Option<&Proxy>) {
        if let Some(key) = Key::new(url, proxy) {
            self.known.lock().unwrap().remove(&key);
        }
    }

    pub fn clear(&self) {
        self.known.lock().unwrap().clear();
    }

    /// For whoever is about to solve the challenge of a host: the others wait
    /// and then find the cookies here.
    pub async fn turn(&self, url: &str, proxy: Option<&Proxy>) -> Option<OwnedMutexGuard<()>> {
        let key = Key::new(url, proxy)?;
        let turn = {
            let mut turns = self.turns.lock().unwrap();
            turns.retain(|_, turn| turn.strong_count() > 0);
            let running = turns.get(&key).and_then(Weak::upgrade);
            running.unwrap_or_else(|| {
                let turn = Arc::default();
                turns.insert(key, Arc::downgrade(&turn));
                turn
            })
        };
        Some(turn.lock_owned().await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(name: &str, domain: &str) -> Cookie {
        Cookie {
            name: name.into(),
            domain: domain.into(),
            ..Cookie::default()
        }
    }

    fn solution(url: &str, cookies: Vec<Cookie>) -> Solution {
        Solution {
            url: url.into(),
            user_agent: "UA/1".into(),
            cookies,
            ..Solution::default()
        }
    }

    fn names(clearance: Option<Arc<Clearance>>) -> Vec<String> {
        let clearance = clearance.expect("known");
        clearance.cookies.iter().map(|c| c.name.clone()).collect()
    }

    #[test]
    fn only_the_cookies_of_the_protection_are_kept() {
        let cache = Clearances::default();
        let cookies = vec![
            cookie("cf_clearance", ".site.test"),
            cookie("__cf_bm", ".site.test"),
            cookie("login", ".site.test"),
            cookie("cf_clearance", "notsite.test"),
        ];
        let url = "https://www.site.test/page";
        cache.store("https://site.test/", None, &solution(url, cookies));
        for url in [url, "https://site.test/other"] {
            assert_eq!(names(cache.get(url, None)), ["cf_clearance", "__cf_bm"]);
        }
        assert_eq!(cache.get("https://notsite.test/", None), None);
        assert_eq!(cache.get("https://api.site.test/", None), None);
    }

    #[test]
    fn a_clearance_belongs_to_one_address() {
        let cache = Clearances::default();
        let url = "https://site.test/";
        let proxy = |url: &str| Proxy {
            url: url.into(),
            ..Proxy::default()
        };
        let (one, two) = (proxy("http://one:1"), proxy("http://two:1"));
        let found = solution(url, vec![cookie("__ddg2_", "")]);
        cache.store(url, Some(&one), &found);
        assert_eq!(names(cache.get(url, Some(&one))), ["__ddg2_"]);
        assert_eq!(cache.get(url, Some(&two)), None);
        assert_eq!(cache.get(url, None), None);
        cache.forget(url, Some(&one));
        assert_eq!(cache.get(url, Some(&one)), None);
    }

    #[test]
    fn without_a_proof_there_is_nothing_to_keep() {
        let cache = Clearances::default();
        let url = "https://site.test/";
        cache.store(url, None, &solution(url, vec![cookie("__cf_bm", "")]));
        assert_eq!(cache.get(url, None), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_clearance_gets_too_old() {
        let cache = Clearances::default();
        let url = "https://site.test/";
        cache.store(url, None, &solution(url, vec![cookie("cf_clearance", "")]));
        tokio::time::advance(MAX_AGE - Duration::from_secs(1)).await;
        assert!(cache.get(url, None).is_some());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(cache.get(url, None), None);
    }
}
