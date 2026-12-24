//! Settings and where they come from: defaults, then `init.yaml`, then the
//! environment, then the command line.

mod file;

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::browser::{BrowserConfig, Proxy, common::first_non_empty, locale};

pub const DEFAULT_CHROME_FOR_TESTING_URL: &str =
    "https://googlechromelabs.github.io/chrome-for-testing";

/// For the time zone and the language: whatever fits the browser's address.
pub const AUTO: &str = "auto";

pub fn is_auto(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case(AUTO)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Backend {
    #[default]
    Auto,
    Chromedriver,
    Geckodriver,
}

impl Backend {
    /// `None` for an unknown name.
    pub fn parse(name: &str) -> Option<Backend> {
        match name.trim().to_lowercase().as_str() {
            "" | "auto" => Some(Backend::Auto),
            "chromedriver" | "chrome" | "chromium" => Some(Backend::Chromedriver),
            "geckodriver" | "firefox" | "camoufox" => Some(Backend::Geckodriver),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Backend::Auto => "auto",
            Backend::Chromedriver => "chromedriver",
            Backend::Geckodriver => "geckodriver",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
}

impl LogLevel {
    /// `None` for an unknown name.
    pub fn parse(name: &str) -> Option<LogLevel> {
        match name.trim().to_lowercase().as_str() {
            "debug" => Some(LogLevel::Debug),
            "" | "info" => Some(LogLevel::Info),
            "warn" | "warning" => Some(LogLevel::Warn),
            "error" => Some(LogLevel::Error),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub browser_backend: Backend,
    /// Empty means "look for one". Which one depends on the backend, so there
    /// must be no default here: geckodriver would get the path of Chrome.
    pub browser_path: String,
    pub driver_path: String,
    pub driver_cache_dir: String,
    pub driver_auto_download: bool,
    pub chrome_for_testing_url: String,
    pub headless: bool,
    pub startup_user_agent: String,
    /// Empty for that of the system, or [`AUTO`].
    pub browser_timezone: String,
    pub browser_language: String,
    pub log_level: LogLevel,
    pub log_html: bool,
    pub disable_media: bool,
    pub prometheus_enabled: bool,
    pub prometheus_port: u16,
    pub proxy: Option<Proxy>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            host: "0.0.0.0".into(),
            port: 8191,
            browser_backend: Backend::Auto,
            browser_path: String::new(),
            driver_path: String::new(),
            driver_cache_dir: String::new(),
            driver_auto_download: true,
            chrome_for_testing_url: DEFAULT_CHROME_FOR_TESTING_URL.into(),
            headless: true,
            startup_user_agent: String::new(),
            browser_timezone: String::new(),
            browser_language: String::new(),
            log_level: LogLevel::Info,
            log_html: false,
            disable_media: false,
            prometheus_enabled: false,
            prometheus_port: 8192,
            proxy: None,
        }
    }
}

impl Config {
    /// Without the command line. A broken `init.yaml` is no reason not to
    /// start; it becomes a warning.
    pub fn load() -> (Config, Vec<String>) {
        Config::load_from(&search_paths(), &|name| std::env::var(name).ok())
    }

    fn load_from(paths: &[PathBuf], env: &Env) -> (Config, Vec<String>) {
        let mut config = Config::default();
        let mut warnings = Vec::new();
        if let Some(path) = paths.iter().find(|path| path.exists())
            && let Err(err) = file::apply(&mut config, path)
        {
            warnings.push(format!("init.yaml ignored: {err:#}"));
        }
        config.apply_env(env);
        (config, warnings)
    }

    fn apply_env(&mut self, env: &Env) {
        let text = |name: &str, target: &mut String| {
            if let Some(value) = env(name).filter(|value| !value.trim().is_empty()) {
                *target = value;
            }
        };
        text("HOST", &mut self.host);
        text("BROWSER_PATH", &mut self.browser_path);
        text("DRIVER_PATH", &mut self.driver_path);
        text("DRIVER_CACHE_DIR", &mut self.driver_cache_dir);
        text("CHROME_FOR_TESTING_URL", &mut self.chrome_for_testing_url);
        text("STARTUP_USER_AGENT", &mut self.startup_user_agent);
        text("BROWSER_TIMEZONE", &mut self.browser_timezone);
        text("BROWSER_LANGUAGE", &mut self.browser_language);

        // Values that make no sense leave the setting as it was.
        for (name, target) in [
            ("PORT", &mut self.port),
            ("PROMETHEUS_PORT", &mut self.prometheus_port),
        ] {
            let value = env(name).and_then(|value| value.trim().parse().ok());
            *target = value.filter(|port| *port > 0).unwrap_or(*target);
        }
        for (name, target) in [
            ("DRIVER_AUTO_DOWNLOAD", &mut self.driver_auto_download),
            ("HEADLESS", &mut self.headless),
            ("LOG_HTML", &mut self.log_html),
            ("DISABLE_MEDIA", &mut self.disable_media),
            ("PROMETHEUS_ENABLED", &mut self.prometheus_enabled),
        ] {
            *target = env(name).and_then(|v| parse_bool(&v)).unwrap_or(*target);
        }

        let name = |name: &str| env(name).filter(|value| !value.trim().is_empty());
        if let Some(value) = name("BROWSER_BACKEND") {
            self.browser_backend = Backend::parse(&value).unwrap_or_default();
        }
        if let Some(value) = name("LOG_LEVEL") {
            self.log_level = LogLevel::parse(&value).unwrap_or_default();
        }
        if let Some(url) = name("PROXY_URL") {
            self.proxy = Some(Proxy {
                url,
                username: env("PROXY_USERNAME").unwrap_or_default(),
                password: env("PROXY_PASSWORD").unwrap_or_default(),
            });
        }
    }

    /// What is [`AUTO`] stays that of the system here.
    pub fn browser(&self) -> BrowserConfig {
        let timezone = self.browser_timezone.trim();
        BrowserConfig {
            browser_path: self.browser_path.trim().to_string(),
            driver_path: self.driver_path.trim().to_string(),
            headless: self.headless,
            startup_user_agent: self.startup_user_agent.clone(),
            timezone: match is_auto(timezone) {
                true => String::new(),
                false => timezone.to_string(),
            },
            language: match is_auto(&self.browser_language) {
                true => None,
                false => locale::accept_language(&self.browser_language),
            }
            .or_else(locale::from_env),
            log_html: self.log_html,
            debug_logging: self.log_level == LogLevel::Debug,
        }
    }

    /// Writes the config to `path`, changing only the values that differ: the
    /// comments in `init.yaml` are its documentation.
    pub fn save(&self, path: &Path) -> Result<()> {
        file::save(self, path)
    }
}

type Env<'a> = dyn Fn(&str) -> Option<String> + 'a;

pub fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// `init.yaml` in the current directory, then beside the program.
fn search_paths() -> Vec<PathBuf> {
    let dirs = [
        std::env::current_dir().ok(),
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf)),
    ];
    let mut paths: Vec<PathBuf> = dirs
        .into_iter()
        .flatten()
        .map(|dir| dir.join("init.yaml"))
        .collect();
    paths.dedup();
    paths
}

/// The file that was loaded, or the one a save would create.
pub fn path() -> PathBuf {
    let paths = search_paths();
    let existing = paths.iter().find(|path| path.exists());
    let chosen = existing.or(paths.first()).cloned();
    chosen.unwrap_or_else(|| "init.yaml".into())
}

/// The proxy of a request, or else the configured one.
pub fn choose_proxy(requested: Option<&Proxy>, configured: Option<&Proxy>) -> Option<Proxy> {
    let chosen = requested.or(configured);
    chosen
        .filter(|proxy| !first_non_empty(&[&proxy.url]).is_empty())
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn names_of_backends_and_levels() {
        for (name, want) in [
            ("", Some(Backend::Auto)),
            ("  AUTO  ", Some(Backend::Auto)),
            ("Camoufox", Some(Backend::Geckodriver)),
            ("firefox", Some(Backend::Geckodriver)),
            ("geckodriver", Some(Backend::Geckodriver)),
            ("chrome", Some(Backend::Chromedriver)),
            ("chromium", Some(Backend::Chromedriver)),
            ("chromedriver", Some(Backend::Chromedriver)),
            ("nonsense", None),
        ] {
            assert_eq!(Backend::parse(name), want, "{name:?}");
        }
        for (name, want) in [
            ("", Some(LogLevel::Info)),
            ("DEBUG", Some(LogLevel::Debug)),
            (" warn ", Some(LogLevel::Warn)),
            ("warning", Some(LogLevel::Warn)),
            ("error", Some(LogLevel::Error)),
            ("chatty", None),
        ] {
            assert_eq!(LogLevel::parse(name), want, "{name:?}");
        }
    }

    #[test]
    fn the_environment_beats_the_file_and_the_file_beats_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.yaml");
        std::fs::write(&path, "host: 10.0.0.1\nport: 1111\nlog_level: warn\n").unwrap();
        let paths = [dir.path().join("absent.yaml"), path];

        let (config, warnings) = Config::load_from(&paths, &no_env);
        assert_eq!(warnings, [""; 0]);
        assert_eq!((config.host.as_str(), config.port), ("10.0.0.1", 1111));
        assert_eq!(config.log_level, LogLevel::Warn);
        assert_eq!(config.prometheus_port, 8192);

        let env = |name: &str| {
            let value = match name {
                "PORT" => "2222",
                "PROMETHEUS_PORT" => "many",
                "LOG_LEVEL" => "debug",
                "HEADLESS" => "Off",
                "LOG_HTML" => "maybe",
                "PROXY_URL" => "http://p:1",
                "PROXY_PASSWORD" => " x ",
                "HOST" => " ",
                _ => return None,
            };
            Some(value.to_string())
        };
        let (config, _) = Config::load_from(&paths, &env);
        assert_eq!((config.host.as_str(), config.port), ("10.0.0.1", 2222));
        assert_eq!(config.prometheus_port, 8192);
        assert!(config.browser().debug_logging);
        assert!(!config.headless && !config.log_html);
        let proxy = config.proxy.unwrap();
        assert_eq!(
            (proxy.url.as_str(), proxy.password.as_str()),
            ("http://p:1", " x ")
        );
    }

    #[test]
    fn a_missing_file_is_silent_and_a_broken_one_is_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.yaml");
        let paths = [path.clone()];
        let (config, warnings) = Config::load_from(&paths, &no_env);
        assert_eq!((config, warnings.len()), (Config::default(), 0));

        for broken in [
            "port: [not an int]\n\tbad",
            "host: h\nport: many\n",
            "- a\n",
        ] {
            std::fs::write(&path, broken).unwrap();
            let (config, warnings) = Config::load_from(&paths, &no_env);
            assert_eq!(config, Config::default(), "{broken:?}");
            assert!(
                warnings[0].starts_with("init.yaml ignored: "),
                "{warnings:?}"
            );
        }
    }
}
