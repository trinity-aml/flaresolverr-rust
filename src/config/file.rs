//! `init.yaml`: reading it, and changing values in it without touching the rest.

use std::{io::Write, ops::Range, path::Path};

use anyhow::{Context, Result, bail};
use saphyr_parser::{Event, Parser, ScalarStyle, Span};

use super::{Backend, Config, LogLevel};
use crate::browser::Proxy;

/// A scalar and its bytes in the file, quotes included.
#[derive(Clone, Debug, PartialEq)]
struct Scalar {
    text: String,
    plain: bool,
    range: Range<usize>,
}

impl Scalar {
    fn is_null(&self) -> bool {
        self.plain && matches!(self.text.as_str(), "" | "~" | "null" | "Null" | "NULL")
    }

    fn as_str(&self) -> &str {
        if self.is_null() { "" } else { &self.text }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Node {
    Scalar(Scalar),
    Map(Map),
    /// A list or an alias: nothing that a setting could be.
    Other,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Map {
    flow: bool,
    entries: Vec<(Scalar, Node)>,
}

impl Map {
    fn get(&self, key: &str) -> Option<&(Scalar, Node)> {
        self.entries.iter().find(|(name, _)| name.text == key)
    }
}

struct Reader<'a> {
    source: &'a str,
    /// The parser counts characters; this has the byte offset of each.
    offsets: Vec<usize>,
    events: Parser<'a, saphyr_parser::StrInput<'a>>,
}

impl<'a> Reader<'a> {
    fn next(&mut self) -> Result<(Event<'a>, Span)> {
        Ok(self.events.next().context("unexpected end of the file")??)
    }

    fn range(&self, span: &Span) -> Range<usize> {
        let byte = |at: usize| self.offsets.get(at).copied().unwrap_or(self.source.len());
        byte(span.start.index())..byte(span.end.index())
    }

    fn scalar(&self, text: String, style: ScalarStyle, span: &Span) -> Scalar {
        let mut range = self.range(span);
        // The span of a quoted scalar also covers a comment that follows it.
        let rest = &self.source[range.start..];
        let length = match style {
            ScalarStyle::DoubleQuoted => closing_quote(rest, '"'),
            ScalarStyle::SingleQuoted => closing_quote(rest, '\''),
            _ => None,
        };
        if let Some(length) = length {
            range.end = range.start + length;
        }
        Scalar {
            text,
            plain: style == ScalarStyle::Plain,
            range,
        }
    }

    fn node(&mut self) -> Result<Node> {
        let (event, span) = self.next()?;
        Ok(match event {
            Event::Scalar(text, style, ..) => {
                Node::Scalar(self.scalar(text.into_owned(), style, &span))
            }
            Event::MappingStart(..) => {
                let mut map = Map {
                    flow: self.source[self.range(&span)].starts_with('{'),
                    entries: Vec::new(),
                };
                loop {
                    let (event, span) = self.next()?;
                    let Event::Scalar(text, style, ..) = event else {
                        if event == Event::MappingEnd {
                            return Ok(Node::Map(map));
                        }
                        bail!("line {}: unexpected kind of key", span.start.line());
                    };
                    let key = self.scalar(text.into_owned(), style, &span);
                    if map.get(&key.text).is_some() {
                        bail!("line {}: duplicate key {:?}", span.start.line(), key.text);
                    }
                    map.entries.push((key, self.node()?));
                }
            }
            Event::SequenceStart(..) => {
                let mut depth = 1;
                while depth > 0 {
                    match self.next()?.0 {
                        Event::SequenceStart(..) | Event::MappingStart(..) => depth += 1,
                        Event::SequenceEnd | Event::MappingEnd => depth -= 1,
                        _ => {}
                    }
                }
                Node::Other
            }
            _ => Node::Other,
        })
    }
}

/// The length of a quoted scalar at the start of `text`.
fn closing_quote(text: &str, quote: char) -> Option<usize> {
    let mut chars = text.char_indices().skip(1).peekable();
    while let Some((at, c)) = chars.next() {
        if quote == '"' && c == '\\' {
            chars.next();
        } else if c == quote {
            if quote == '\'' && chars.peek().is_some_and(|(_, next)| *next == '\'') {
                chars.next();
                continue;
            }
            return Some(at + 1);
        }
    }
    None
}

/// The first document of the file. `None` if there is nothing in it.
fn parse(source: &str) -> Result<Option<Node>> {
    let mut reader = Reader {
        source,
        offsets: source.char_indices().map(|(at, _)| at).collect(),
        events: Parser::new_from_str(source),
    };
    loop {
        match reader.next()?.0 {
            Event::StreamStart => {}
            Event::DocumentStart(_) => break,
            _ => return Ok(None),
        }
    }
    let node = reader.node()?;
    reader.next()?;
    Ok(Some(node))
}

fn parse_map(source: &str) -> Result<Map> {
    match parse(source)? {
        None => Ok(Map::default()),
        Some(Node::Scalar(scalar)) if scalar.is_null() => Ok(Map::default()),
        Some(Node::Map(map)) => Ok(map),
        Some(_) => bail!("expected settings like `port: 8191`"),
    }
}

/// YAML 1.1 has more words for a boolean than 1.2, and people use them.
fn parse_flag(text: &str) -> Option<bool> {
    match text.to_lowercase().as_str() {
        "true" | "yes" | "on" | "y" => Some(true),
        "false" | "no" | "off" | "n" => Some(false),
        _ => None,
    }
}

/// A reference to one setting.
enum Field<'a> {
    Text(&'a mut String),
    Port(&'a mut u16),
    Flag(&'a mut bool),
    Backend(&'a mut Backend),
    Level(&'a mut LogLevel),
}

/// Every setting except `proxy`, in the order they are written.
fn fields(config: &mut Config) -> [(&'static str, Field<'_>); 17] {
    [
        ("host", Field::Text(&mut config.host)),
        ("port", Field::Port(&mut config.port)),
        (
            "browser_backend",
            Field::Backend(&mut config.browser_backend),
        ),
        ("browser_path", Field::Text(&mut config.browser_path)),
        ("driver_path", Field::Text(&mut config.driver_path)),
        (
            "driver_cache_dir",
            Field::Text(&mut config.driver_cache_dir),
        ),
        (
            "driver_auto_download",
            Field::Flag(&mut config.driver_auto_download),
        ),
        (
            "chrome_for_testing_url",
            Field::Text(&mut config.chrome_for_testing_url),
        ),
        ("headless", Field::Flag(&mut config.headless)),
        (
            "startup_user_agent",
            Field::Text(&mut config.startup_user_agent),
        ),
        (
            "browser_timezone",
            Field::Text(&mut config.browser_timezone),
        ),
        (
            "browser_language",
            Field::Text(&mut config.browser_language),
        ),
        ("log_level", Field::Level(&mut config.log_level)),
        ("log_html", Field::Flag(&mut config.log_html)),
        ("disable_media", Field::Flag(&mut config.disable_media)),
        (
            "prometheus_enabled",
            Field::Flag(&mut config.prometheus_enabled),
        ),
        ("prometheus_port", Field::Port(&mut config.prometheus_port)),
    ]
}

impl Field<'_> {
    /// `text` is not blank.
    fn set(&mut self, text: &str) -> Result<()> {
        match self {
            Field::Text(value) => **value = text.to_string(),
            Field::Port(value) => {
                **value = text
                    .parse()
                    .ok()
                    .with_context(|| format!("{text:?} is not a port number"))?;
            }
            Field::Flag(value) => {
                **value =
                    parse_flag(text).with_context(|| format!("{text:?} is not true or false"))?;
            }
            Field::Backend(value) => **value = Backend::parse(text).unwrap_or_default(),
            Field::Level(value) => **value = LogLevel::parse(text).unwrap_or_default(),
        }
        Ok(())
    }

    fn text(&self) -> String {
        match self {
            Field::Text(value) => value.to_string(),
            Field::Port(value) => value.to_string(),
            Field::Flag(value) => value.to_string(),
            Field::Backend(value) => value.name().to_string(),
            Field::Level(value) => value.name().to_string(),
        }
    }

    fn render(&self) -> String {
        match self {
            Field::Text(value) => quote(value),
            _ => self.text(),
        }
    }
}

/// Changes nothing unless the whole file makes sense. Unknown keys are ignored.
pub fn apply(config: &mut Config, path: &Path) -> Result<()> {
    let source = std::fs::read_to_string(path)?;
    *config = read(config.clone(), &source)?;
    Ok(())
}

fn read(mut config: Config, source: &str) -> Result<Config> {
    let map = parse_map(source)?;
    for (key, mut field) in fields(&mut config) {
        let text = match map.get(key) {
            None => continue,
            Some((_, Node::Scalar(value))) => value.as_str(),
            Some(_) => bail!("{key} must be a single value"),
        };
        // An empty value and port 0 mean the default.
        if !text.trim().is_empty() && !(matches!(field, Field::Port(_)) && text == "0") {
            field.set(text).with_context(|| key.to_string())?;
        }
    }
    match map.get("proxy") {
        Some((_, Node::Map(map))) => {
            let mut proxy = Proxy::default();
            for (key, target) in proxy_fields(&mut proxy) {
                match map.get(key) {
                    None => {}
                    Some((_, Node::Scalar(value))) => *target = value.as_str().to_string(),
                    Some(_) => bail!("proxy.{key} must be a single value"),
                }
            }
            if proxy.is_set() {
                config.proxy = Some(proxy);
            }
        }
        Some((_, Node::Scalar(value))) if value.is_null() => {}
        Some(_) => bail!("proxy must have url, username and password"),
        None => {}
    }
    Ok(config)
}

fn proxy_fields(proxy: &mut Proxy) -> [(&'static str, &mut String); 3] {
    [
        ("url", &mut proxy.url),
        ("username", &mut proxy.username),
        ("password", &mut proxy.password),
    ]
}

/// A string as a YAML scalar: as it is when that is certain to be read back as
/// the same string, else in double quotes.
fn quote(text: &str) -> String {
    let starts_plain = text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/')
        || text.parse::<std::net::Ipv4Addr>().is_ok();
    let only_plain = text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || " _./-:();,+=@%~\\".contains(c));
    let reserved = parse_flag(text).is_some() || text.eq_ignore_ascii_case("null");
    let ends = text.contains(": ") || text.ends_with([':', ' ']);
    if starts_plain && only_plain && !reserved && !ends {
        text.to_string()
    } else {
        // Every JSON string is a YAML one.
        serde_json::Value::from(text).to_string()
    }
}

fn render_proxy(proxy: &Proxy) -> String {
    let mut proxy = proxy.clone();
    proxy_fields(&mut proxy)
        .iter()
        .map(|(key, value)| format!("\n  {key}: {}", quote(value)))
        .collect()
}

fn render(config: &Config) -> String {
    let mut config = config.clone();
    let proxy = config.proxy.clone();
    let mut out = String::new();
    for (key, field) in fields(&mut config) {
        if !field.text().is_empty() {
            out.push_str(&format!("{key}: {}\n", field.render()));
        }
    }
    if let Some(proxy) = proxy.filter(Proxy::is_set) {
        out.push_str(&format!("proxy:{}\n", render_proxy(&proxy)));
    }
    out
}

/// `source` with the values of `config` in it, or `None` when it is not a file
/// that can be edited like that.
fn edit(source: &str, config: &Config) -> Option<String> {
    let map = parse_map(source).ok().filter(|map| !map.flow)?;
    if map.entries.is_empty() {
        return None;
    }
    let mut config = config.clone();
    let proxy = config.proxy.clone().filter(Proxy::is_set);
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    let mut added = String::new();

    // A value that is not there at all has no reliable position.
    let after_key = |key: &Scalar| {
        let colon = source[key.range.end..].find(':')?;
        Some(key.range.end + colon + 1)
    };
    for (key, field) in fields(&mut config) {
        let wanted = field.text();
        let Some((name, value)) = map.get(key) else {
            if !wanted.is_empty() {
                added.push_str(&format!("{key}: {}\n", field.render()));
            }
            continue;
        };
        let Node::Scalar(value) = value else {
            return None;
        };
        let same = match &field {
            Field::Backend(want) => Backend::parse(value.as_str()) == Some(**want),
            Field::Level(want) => LogLevel::parse(value.as_str()) == Some(**want),
            Field::Flag(want) => parse_flag(value.as_str()) == Some(**want),
            _ => value.as_str() == wanted,
        };
        if same {
            continue;
        }
        if value.range.is_empty() {
            let at = after_key(name)?;
            edits.push((at..at, format!(" {}", field.render())));
        } else {
            edits.push((value.range.clone(), field.render()));
        }
    }

    match (map.get("proxy"), proxy) {
        (None, None) => {}
        (None, Some(proxy)) => added.push_str(&format!("proxy:{}\n", render_proxy(&proxy))),
        (Some((_, Node::Scalar(value))), None) if value.is_null() => {}
        (Some((name, Node::Scalar(value))), Some(proxy)) if value.is_null() => {
            let at = after_key(name)?;
            edits.push((at..at.max(value.range.end), render_proxy(&proxy)));
        }
        (Some((name, Node::Map(old))), wanted) => {
            let Some(mut wanted) = wanted else {
                // Its lines go; a comment above them stays.
                let start = source[..name.range.start]
                    .rfind('\n')
                    .map_or(0, |at| at + 1);
                let last = old.entries.iter().map(|(key, value)| match value {
                    Node::Scalar(value) => key.range.end.max(value.range.end),
                    _ => key.range.end,
                });
                let last = last.max()?;
                let end = source[last..]
                    .find('\n')
                    .map_or(source.len(), |at| last + at + 1);
                edits.push((start..end, String::new()));
                return finish(source, edits, &added);
            };
            for (key, value) in proxy_fields(&mut wanted) {
                match old.get(key) {
                    Some((_, Node::Scalar(old))) if old.as_str() == *value => {}
                    Some((_, Node::Scalar(old))) if !old.range.is_empty() => {
                        edits.push((old.range.clone(), quote(value)));
                    }
                    Some((name, Node::Scalar(_))) => {
                        let at = after_key(name)?;
                        edits.push((at..at, format!(" {}", quote(value))));
                    }
                    None if value.is_empty() => {}
                    // Beside the first key, so with its indentation.
                    None if !old.flow => {
                        let first = old.entries.first()?.0.range.start;
                        let line = source[..first].rfind('\n')? + 1;
                        let indent = &source[line..first];
                        edits.push((first..first, format!("{key}: {}\n{indent}", quote(value))));
                    }
                    _ => return None,
                }
            }
        }
        _ => return None,
    }
    finish(source, edits, &added)
}

fn finish(source: &str, mut edits: Vec<(Range<usize>, String)>, added: &str) -> Option<String> {
    let mut out = source.to_string();
    // From the end, so that the earlier positions stay right.
    edits.sort_by_key(|(range, _)| std::cmp::Reverse((range.start, range.end)));
    for (range, text) in edits {
        out.replace_range(range, &text);
    }
    if !added.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(added);
    }
    Some(out)
}

/// What to write. The edited file must read back as `config`; otherwise a plain
/// one is better than a wrong one.
fn updated(source: Option<&str>, config: &Config) -> String {
    let edited = source.and_then(|source| edit(source, config));
    edited
        .filter(|text| read(Config::default(), text).is_ok_and(|read| read == *config))
        .unwrap_or_else(|| render(config))
}

pub fn save(config: &Config, path: &Path) -> Result<()> {
    let source = std::fs::read_to_string(path).ok();
    let text = updated(source.as_deref(), config);
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).context("create init.yaml directory")?;
    let mut file = tempfile::Builder::new()
        .prefix("init.yaml.")
        .suffix(".tmp")
        .tempfile_in(dir)
        .context("write init.yaml")?;
    file.write_all(text.as_bytes()).context("write init.yaml")?;
    // The file keeps its permissions; it may hold a proxy password.
    if let Ok(meta) = std::fs::metadata(path) {
        file.as_file().set_permissions(meta.permissions())?;
    } else {
        #[cfg(unix)]
        file.as_file()
            .set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    }
    file.persist(path).context("replace init.yaml")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape the file ships in.
    const COMMENTED: &str = r#"# Defaults für flaresolverr.
# 1. ./init.yaml from current working directory

host: 0.0.0.0
port: 8191

# auto | chromedriver | geckodriver
browser_backend: auto

# Empty = detect automatically, per backend.
browser_path: "" # a "quoted" comment
driver_path: ""
driver_auto_download: yes
chrome_for_testing_url: https://googlechromelabs.github.io/chrome-for-testing

headless: true
log_level: info
log_html: false
disable_media: false
startup_user_agent:

prometheus_enabled: false
prometheus_port: 8192
my_own_key: [1, {a: b}]

# proxy:
#   url: http://proxy.example:8080
"#;

    fn everything() -> Config {
        Config {
            host: "127.0.0.1".into(),
            port: 9191,
            browser_backend: Backend::Geckodriver,
            browser_path: "/opt/my browser/camoufox".into(),
            driver_path: "C:\\drivers\\gecko: driver.exe".into(),
            driver_cache_dir: "/var/cache/drivers".into(),
            driver_auto_download: false,
            chrome_for_testing_url: "https://example.com/cft".into(),
            headless: false,
            startup_user_agent: "Mozilla/5.0 (X11; Linux x86_64) #1".into(),
            browser_timezone: "Europe/Berlin".into(),
            browser_language: "de-DE".into(),
            log_level: LogLevel::Debug,
            log_html: true,
            disable_media: true,
            prometheus_enabled: true,
            prometheus_port: 9192,
            proxy: Some(Proxy {
                url: "http://proxy:3128".into(),
                username: "true".into(),
                password: " p\"ä's: #1\n".into(),
            }),
        }
    }

    fn reread(text: &str) -> Config {
        read(Config::default(), text).unwrap()
    }

    #[test]
    fn saving_without_a_change_leaves_the_file_alone() {
        let config = reread(COMMENTED);
        assert_eq!(config, Config::default());
        assert_eq!(updated(Some(COMMENTED), &config), COMMENTED);
        let full = render(&everything());
        assert_eq!(updated(Some(&full), &everything()), full);
    }

    #[test]
    fn only_the_changed_lines_change() {
        let config = Config {
            log_level: LogLevel::Debug,
            browser_path: "/usr/bin/chrome".into(),
            startup_user_agent: "UA/1.0".into(),
            ..Config::default()
        };
        let want = COMMENTED
            .replace("log_level: info", "log_level: debug")
            .replace(r#"browser_path: "" #"#, "browser_path: /usr/bin/chrome #")
            .replace("startup_user_agent:\n", "startup_user_agent: UA/1.0\n");
        assert_eq!(updated(Some(COMMENTED), &config), want);

        // And back: the key stays, with an empty value.
        let back = updated(Some(&want), &Config::default());
        assert!(back.contains("browser_path: \"\" # a"), "{back}");
        assert!(back.contains("startup_user_agent: \"\"\n"), "{back}");
        assert_eq!(reread(&back), Config::default());
    }

    #[test]
    fn every_setting_survives_a_save() {
        for start in [Some(COMMENTED), Some("host: 0.0.0.0\nport: 8191"), None] {
            let text = updated(start, &everything());
            assert_eq!(reread(&text), everything(), "{text}");
            if start == Some(COMMENTED) {
                for kept in [
                    "# Defaults für",
                    "# proxy:",
                    "my_own_key: [1, {a: b}]",
                    "# Empty =",
                ] {
                    assert!(text.contains(kept), "{kept} is lost:\n{text}");
                }
            }
        }
    }

    #[test]
    fn a_proxy_is_changed_added_and_removed() {
        let with = "port: 8191\n# why\nproxy: # mine\n    url: http://a:1 # old\n    password: x\nlog_html: false\n";
        let mut config = reread(with);
        assert_eq!(config.proxy.as_ref().unwrap().password, "x");

        let proxy = config.proxy.as_mut().unwrap();
        proxy.url = "http://b:2".into();
        proxy.username = "me".into();
        let text = updated(Some(with), &config);
        assert_eq!(reread(&text), config);
        assert!(
            text.contains("proxy: # mine\n    username: me\n    url: http://b:2 # old\n"),
            "{text}"
        );

        config.proxy = None;
        let text = updated(Some(with), &config);
        assert_eq!(reread(&text), config);
        assert!(
            text.starts_with("port: 8191\n# why\nlog_html: false\n"),
            "{text}"
        );

        for empty in ["proxy:\nport: 8191\n", "port: 8191\nproxy: ~\n"] {
            let text = updated(Some(empty), &everything());
            assert_eq!(reread(&text), everything(), "{text}");
        }
    }

    #[test]
    fn a_file_that_cannot_be_edited_is_replaced() {
        let config = Config {
            log_level: LogLevel::Debug,
            ..Config::default()
        };
        for unusable in [
            "host: [unterminated\n",
            "- one\n- two\n",
            "",
            "# only a comment\n",
            "{host: 0.0.0.0}\n",
            "port: [1, 2]\n",
        ] {
            let text = updated(Some(unusable), &config);
            assert_eq!(text, render(&config), "{unusable:?}");
            assert_eq!(reread(&text), config);
        }
    }

    #[test]
    fn values_are_read_leniently() {
        let config = reread(
            "host: 'it''s'\nport: \"99\"\nheadless: Off\nport2: x\nbrowser_backend: Firefox\nprometheus_port: 0\nproxy: {url: 'http://p:1'}\n",
        );
        assert_eq!((config.host.as_str(), config.port), ("it's", 99));
        assert!(!config.headless);
        assert_eq!(config.browser_backend, Backend::Geckodriver);
        assert_eq!(config.prometheus_port, 8192);
        assert_eq!(config.proxy.unwrap().url, "http://p:1");
        for (wrong, message) in [
            ("port: 70000\n", "port"),
            ("headless: maybe\n", "headless"),
            ("host: a\nhost: b\n", "duplicate"),
            ("host: {a: b}\n", "host"),
            ("proxy: http://p:1\n", "proxy"),
        ] {
            let err = read(Config::default(), wrong).unwrap_err();
            assert!(format!("{err:#}").contains(message), "{err:#}");
        }
    }

    #[test]
    fn a_save_creates_the_directory_and_leaves_no_other_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("nested/init.yaml");
        for _ in 0..3 {
            save(&everything(), &path).unwrap();
        }
        let mut config = Config::default();
        apply(&mut config, &path).unwrap();
        assert_eq!(config, everything());
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o644);
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
            save(&Config::default(), &path).unwrap();
            assert_eq!(mode(&path), 0o600);
        }
    }
}
