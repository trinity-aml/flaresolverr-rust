//! The command line, in the syntax of Go's `flag` package, which existing
//! service units use: `-port 1`, `--port=1`, `-headless`, `-headless=false`.

use anyhow::{Context, Result, bail};

use crate::config::{Config, parse_bool};

pub const USAGE: &str = "Usage of flaresolverr:
  -host string
    \tserver host
  -port int
    \tserver port
  -browser string
    \tpath to the browser
  -driver string
    \tpath to chromedriver or geckodriver
  -headless
    \thide the browser (-headless=false shows it)
  -disable-media
    \tblock images, styles and fonts
  -prometheus
    \tenable the Prometheus metrics exporter
  -prometheus-port int
    \tPrometheus exporter port
  -version
    \tprint the version and exit
";

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Run,
    Help,
    Version,
}

/// Applies the arguments to `config`.
pub fn apply(config: &mut Config, args: impl IntoIterator<Item = String>) -> Result<Action> {
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let flag = arg.strip_prefix("--").or(arg.strip_prefix('-'));
        let Some(flag) = flag.filter(|flag| !flag.is_empty()) else {
            bail!("unexpected argument: {arg}");
        };
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (flag, None),
        };
        let flags = [
            ("headless", &mut config.headless),
            ("disable-media", &mut config.disable_media),
            ("prometheus", &mut config.prometheus_enabled),
        ];
        if let Some((_, target)) = flags.into_iter().find(|(known, _)| *known == name) {
            let value = inline.as_deref().unwrap_or("true");
            let value = match value {
                "t" | "T" => Some(true),
                "f" | "F" => Some(false),
                other => parse_bool(other),
            };
            *target = value.with_context(|| format!("invalid boolean value for -{name}"))?;
            continue;
        }
        match name {
            "h" | "help" => return Ok(Action::Help),
            "version" => return Ok(Action::Version),
            _ => {}
        }
        let mut value = || {
            let value = inline.clone().or_else(|| args.next());
            value.with_context(|| format!("flag needs an argument: -{name}"))
        };
        match name {
            "host" => config.host = value()?,
            "browser" => config.browser_path = value()?,
            "driver" => config.driver_path = value()?,
            "port" => config.port = port(name, &value()?)?,
            "prometheus-port" => config.prometheus_port = port(name, &value()?)?,
            _ => bail!("flag provided but not defined: -{name}"),
        }
    }
    Ok(Action::Run)
}

fn port(name: &str, value: &str) -> Result<u16> {
    let port = value.trim().parse().ok().filter(|port| *port > 0);
    port.with_context(|| format!("invalid value {value:?} for flag -{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<(Config, Action)> {
        let mut config = Config::default();
        let args = line.split_whitespace().map(str::to_string);
        let action = apply(&mut config, args)?;
        Ok((config, action))
    }

    #[test]
    fn every_form_go_accepts() {
        for line in [
            "-host 127.0.0.1 -port 9000 -headless=false -prometheus",
            "--host=127.0.0.1 --port=9000 --headless=0 --prometheus=true",
        ] {
            let (config, action) = parse(line).unwrap();
            assert_eq!(action, Action::Run);
            assert_eq!((config.host.as_str(), config.port), ("127.0.0.1", 9000));
            assert!(!config.headless && config.prometheus_enabled);
        }
        let (config, _) =
            parse("-disable-media -browser /b -driver /d -prometheus-port 1 -- -x").unwrap();
        assert!(config.disable_media && config.headless);
        assert_eq!(
            (config.browser_path.as_str(), config.driver_path.as_str()),
            ("/b", "/d")
        );
        assert_eq!(config.prometheus_port, 1);
        assert_eq!(parse("-h").unwrap().1, Action::Help);
        assert_eq!(parse("--version").unwrap().1, Action::Version);
    }

    #[test]
    fn mistakes_are_errors() {
        for line in [
            "-nope",
            "-port",
            "-port x",
            "-port 0",
            "-port 70000",
            "-headless=maybe",
            "word",
            "-",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }
}
