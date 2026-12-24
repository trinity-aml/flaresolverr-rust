//! The time zone and the language that fit the address a browser's traffic
//! comes from. A site knows the country of the address, and a browser there with
//! the clock of another continent stands out.

use std::{collections::HashMap, sync::Mutex, time::Duration};

use anyhow::{Context, Result};
use tokio::time::Instant;

use super::{proxy, types::Proxy};

/// `<country> <time zone> <language>`: from tzdata, for a country with several
/// zones the one most people live in, and from CLDR.
const COUNTRIES: &str = include_str!("countries.txt");

/// Cloudflare's own answer to "where am I", which every site behind it has. No
/// other service learns the address.
const TRACE: &str = "https://www.cloudflare.com/cdn-cgi/trace";
const TRACE_TIMEOUT: Duration = Duration::from_secs(10);

/// Some proxies change their address from time to time.
const REMEMBER: Duration = Duration::from_secs(10 * 60);
const REMEMBER_FAILURE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Country {
    pub code: &'static str,
    pub timezone: &'static str,
    pub language: &'static str,
}

impl Country {
    /// `None` for the codes that name no country, like `T1` for Tor.
    fn find(code: &str) -> Option<Country> {
        COUNTRIES.lines().find_map(|line| {
            let mut fields = line.split(' ');
            let country = Country {
                code: fields.next()?,
                timezone: fields.next()?,
                language: fields.next()?,
            };
            country.code.eq_ignore_ascii_case(code).then_some(country)
        })
    }
}

/// What was found out, and until when it counts.
type Known = (Instant, Option<Country>);

/// The countries that proxies come out in, and the one of this machine.
#[derive(Default)]
pub struct Countries {
    known: Mutex<HashMap<Option<Proxy>, Known>>,
}

impl Countries {
    /// `None` if nobody can tell. That is no reason not to start a browser.
    pub async fn of(&self, proxy: Option<&Proxy>) -> Option<Country> {
        let key = proxy.cloned();
        if let Some((until, country)) = self.known.lock().unwrap().get(&key)
            && Instant::now() < *until
        {
            return *country;
        }
        let country = match ask(TRACE, proxy).await {
            Ok(country) => country,
            Err(err) => {
                tracing::warn!(
                    err = format!("{err:#}"),
                    "could not find out the country of the browser's address"
                );
                None
            }
        };
        let remember = match country {
            Some(_) => REMEMBER,
            None => REMEMBER_FAILURE,
        };
        let now = Instant::now();
        let mut known = self.known.lock().unwrap();
        known.retain(|_, (until, _)| now < *until);
        known.insert(key, (now + remember, country));
        country
    }
}

async fn ask(url: &str, proxy: Option<&Proxy>) -> Result<Option<Country>> {
    let client = proxy::http_client(proxy)?.timeout(TRACE_TIMEOUT).build()?;
    let answer = client.get(url).send().await?.error_for_status()?;
    let answer = answer.text().await?;
    let code = answer.lines().find_map(|line| line.strip_prefix("loc="));
    let code = code.context("the answer names no country")?.trim();
    let country = Country::find(code);
    tracing::debug!(code, ?country, "the country of the browser's address");
    Ok(country)
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;
    use crate::browser::locale::accept_language;

    #[test]
    fn every_line_of_the_table_is_complete() {
        for line in COUNTRIES.lines() {
            let fields: Vec<&str> = line.split(' ').collect();
            let [code, timezone, language] = fields[..] else {
                panic!("{line}");
            };
            assert_eq!(code.len(), 2, "{line}");
            assert!(timezone.contains('/'), "{line}");
            assert_eq!(accept_language(language).as_deref(), Some(language));
        }
        assert!(COUNTRIES.lines().count() > 240);
    }

    #[test]
    fn countries() {
        let germany = Country::find("DE").unwrap();
        assert_eq!(
            (germany.timezone, germany.language),
            ("Europe/Berlin", "de-DE")
        );
        assert_eq!(Country::find("ru").unwrap().timezone, "Europe/Moscow");
        assert_eq!(Country::find("US").unwrap().timezone, "America/New_York");
        assert_eq!(Country::find("T1"), None);
        assert_eq!(Country::find(""), None);
    }

    /// Answers every request the same way and returns the requests.
    async fn server(answer: &'static str) -> (String, tokio::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (sender, requests) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = vec![0; 4096];
                let length = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..length]).into_owned();
                let _ = sender.send(request).await;
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{answer}",
                    answer.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        (address, requests)
    }

    #[tokio::test]
    async fn the_question_goes_through_the_proxy() {
        let (address, mut requests) = server("fl=1\nip=192.0.2.1\nloc=JP\ntls=off\n").await;
        let proxy = Proxy {
            url: format!("http://{address}"),
            username: "user".into(),
            password: "pa:ss".into(),
        };
        let country = ask("http://trace.test/", Some(&proxy)).await.unwrap();
        assert_eq!(country.unwrap().timezone, "Asia/Tokyo");
        let request = requests.recv().await.unwrap().to_lowercase();
        assert!(request.starts_with("get http://trace.test/ "), "{request}");
        // user:pa:ss
        assert!(
            request.contains("proxy-authorization: basic dxnlcjpwytpzcw=="),
            "{request}"
        );
    }

    #[tokio::test]
    async fn an_answer_without_a_country_is_an_error() {
        let (address, _requests) = server("<html>blocked</html>").await;
        assert!(ask(&format!("http://{address}/"), None).await.is_err());
    }
}
