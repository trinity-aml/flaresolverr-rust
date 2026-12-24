//! Proxy settings: parsing and validation.

use anyhow::{Result, bail};

use super::types::Proxy;

const SCHEMES: [&str; 4] = ["http", "https", "socks4", "socks5"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyAddress {
    pub scheme: String,
    /// An IPv6 address without its brackets.
    pub host: String,
    pub port: u16,
}

impl ProxyAddress {
    /// `host:port`, with IPv6 brackets.
    pub fn host_port(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Splits a proxy URL. A bare `host:port` is an HTTP proxy, as it is for
/// Chrome's `--proxy-server`. The port is mandatory: Chrome and Firefox assume
/// different ones.
pub fn parse(raw: &str) -> Result<ProxyAddress> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("proxy url is empty");
    }
    // The URL may carry credentials, so messages show it without them.
    let (scheme, rest) = raw.split_once("://").unwrap_or(("http", raw));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let address = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let shown = match raw.contains("://") {
        true => format!("{scheme}://{address}"),
        false => address.to_string(),
    };

    let scheme = scheme.to_ascii_lowercase();
    if !SCHEMES.contains(&scheme.as_str()) {
        bail!(
            "proxy url {shown:?} uses unsupported scheme {scheme:?}, expected one of {}",
            SCHEMES.join(", ")
        );
    }

    let (host, port) = match address.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((host, port)) => (host, port.strip_prefix(':').unwrap_or_default()),
            None => bail!("proxy url {shown:?} is not a valid URL: missing ']' in the host"),
        },
        None => address.split_once(':').unwrap_or((address, "")),
    };
    if host.is_empty() || port.is_empty() {
        bail!("proxy url {shown:?} must include both host and port");
    }
    if host.contains(char::is_whitespace) {
        bail!("proxy url {shown:?} is not a valid URL: whitespace in the host");
    }
    match port.parse::<u16>() {
        Ok(port) if port > 0 => Ok(ProxyAddress {
            scheme,
            host: host.to_string(),
            port,
        }),
        _ => bail!("proxy url {shown:?} is not a valid URL: invalid port {port:?}"),
    }
}

/// Whether the backends can honour this proxy. An empty one means "no proxy".
///
/// A failure must be fatal: handed to a browser, a malformed proxy is silently
/// dropped and the request leaves over the real IP.
pub fn validate(proxy: Option<&Proxy>) -> Result<()> {
    match proxy {
        Some(proxy) if proxy.is_set() => parse(&proxy.url).map(drop),
        _ => Ok(()),
    }
}

/// A proxy written as one URL, with the credentials in it.
pub fn from_url(raw: &str) -> Result<Proxy> {
    let address = parse(raw)?;
    let rest = raw.split_once("://").map_or(raw, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let credentials = authority.rsplit_once('@').map_or("", |(own, _)| own);
    let (username, password) = credentials.split_once(':').unwrap_or((credentials, ""));
    let decode = |text: &str| {
        let text = percent_encoding::percent_decode_str(text);
        text.decode_utf8_lossy().into_owned()
    };
    Ok(Proxy {
        url: format!("{}://{}", address.scheme, address.host_port()),
        username: decode(username),
        password: decode(password),
    })
}

/// An HTTP client of our own that sends everything through `proxy`.
pub fn http_client(proxy: Option<&Proxy>) -> Result<reqwest::ClientBuilder> {
    let builder = reqwest::Client::builder();
    let Some(proxy) = proxy.filter(|proxy| proxy.is_set()) else {
        return Ok(builder);
    };
    let address = parse(&proxy.url)?;
    // The proxy looks up the names, as it does for the browsers. With the plain
    // schemes we would ask the DNS server of this machine.
    let scheme = match address.scheme.as_str() {
        "socks4" => "socks4a",
        "socks5" => "socks5h",
        scheme => scheme,
    };
    let mut own = reqwest::Proxy::all(format!("{scheme}://{}", address.host_port()))?;
    if proxy.has_credentials() {
        own = own.basic_auth(&proxy.username, &proxy.password);
    }
    Ok(builder.proxy(own))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(raw: &str) -> (String, String) {
        let address = parse(raw).unwrap();
        (address.scheme.clone(), address.host_port())
    }

    #[test]
    fn accepted_forms() {
        for (raw, scheme, host_port) in [
            ("http://proxy:8080", "http", "proxy:8080"),
            ("HTTPS://proxy:443", "https", "proxy:443"),
            ("socks5://127.0.0.1:1080", "socks5", "127.0.0.1:1080"),
            ("socks4://host:1080/", "socks4", "host:1080"),
            ("proxy.example:3128", "http", "proxy.example:3128"),
            (" http://proxy:80 ", "http", "proxy:80"),
            ("http://user:p%40ss@proxy:8080", "http", "proxy:8080"),
            ("http://[::1]:8080", "http", "[::1]:8080"),
        ] {
            assert_eq!(split(raw), (scheme.into(), host_port.into()), "{raw}");
        }
    }

    #[test]
    fn unusable_proxies_are_errors() {
        for raw in [
            "http://proxy",
            "proxy",
            "http://:8080",
            "ftp://proxy:21",
            "socks5h://proxy:1080",
            "http://proxy:port",
            "http://proxy:0",
            "http://proxy:70000",
            "http://[::1",
            "http://",
            "pro xy:80",
        ] {
            let proxy = Proxy {
                url: raw.into(),
                ..Proxy::default()
            };
            assert!(validate(Some(&proxy)).is_err(), "{raw} was accepted");
        }
        assert!(validate(None).is_ok());
        assert!(validate(Some(&Proxy::default())).is_ok());
    }

    #[test]
    fn errors_do_not_show_credentials() {
        for raw in ["http://user:secret@proxy", "ftp://user:secret@proxy:1"] {
            let err = parse(raw).unwrap_err().to_string();
            assert!(!err.contains("secret"), "{err}");
        }
    }
}
