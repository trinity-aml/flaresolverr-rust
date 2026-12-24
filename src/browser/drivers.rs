//! chromedriver and geckodriver: downloading the right one.

use std::{
    collections::HashMap,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{config::Config, paths};

const GECKODRIVER_RELEASES: &str =
    "https://api.github.com/repos/mozilla/geckodriver/releases/latest";

/// Real archives are below 20 MB. The address is configurable, so there has to
/// be a limit.
const MAX_ARCHIVE: usize = 256 << 20;

const TIMEOUT: Duration = Duration::from_secs(120);
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// One download at a time; whoever waits finds the file.
static DOWNLOAD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// chromedriver for the browser at `browser`: the configured one, a downloaded
/// one of the same version, or one in `PATH`. `None` if there is none and
/// downloading is off.
pub async fn chromedriver(config: &Config, browser: &str) -> Result<Option<PathBuf>> {
    let (config, browser) = (config.clone(), browser.to_string());
    choose(&config.clone(), &["chromedriver"], async move {
        download_chromedriver(&config, &browser).await
    })
    .await
}

pub async fn geckodriver(config: &Config) -> Result<Option<PathBuf>> {
    let config = config.clone();
    choose(&config.clone(), &["geckodriver"], async move {
        download_geckodriver(&config).await
    })
    .await
}

async fn choose(
    config: &Config,
    names: &[&str],
    download: impl Future<Output = Result<PathBuf>> + Send + 'static,
) -> Result<Option<PathBuf>> {
    let configured = config.driver_path.trim();
    if !configured.is_empty() {
        return Ok(Some(configured.into()));
    }
    let mut failure = None;
    if config.driver_auto_download {
        // In its own task: a client that gives up must not throw away a
        // download that the next one needs.
        match tokio::spawn(download).await? {
            Ok(path) => return Ok(Some(path)),
            Err(err) => failure = Some(err),
        }
    }
    match (
        names.iter().find_map(|name| paths::find_program(name)),
        failure,
    ) {
        (Some(path), _) => Ok(Some(path)),
        (None, Some(err)) => Err(err),
        (None, None) => Ok(None),
    }
}

/// The names for this machine in the Chrome for Testing index.
fn chrome_platform(os: &str, arch: &str) -> Option<&'static str> {
    Some(match (os, arch) {
        ("linux", "x86_64") => "linux64",
        ("macos", "x86_64") => "mac-x64",
        ("macos", "aarch64") => "mac-arm64",
        ("windows", "x86") => "win32",
        ("windows", "x86_64" | "aarch64") => "win64",
        _ => return None,
    })
}

/// The part of a geckodriver archive's name that names the machine.
fn gecko_platform(os: &str, arch: &str) -> Option<&'static str> {
    Some(match (os, arch) {
        ("linux", "x86_64") => "linux64",
        ("linux", "aarch64") => "linux-aarch64",
        ("linux", "x86") => "linux32",
        ("macos", "x86_64") => "macos",
        ("macos", "aarch64") => "macos-aarch64",
        ("windows", "x86_64") => "win64",
        ("windows", "x86") => "win32",
        ("windows", "aarch64") => "win-aarch64",
        _ => return None,
    })
}

fn this_machine(
    platform: fn(&str, &str) -> Option<&'static str>,
    driver: &str,
) -> Result<&'static str> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    platform(os, arch).with_context(|| format!("there is no {driver} for {os}/{arch}"))
}

fn cache_dir(config: &Config, driver: &str) -> PathBuf {
    let configured = Path::new(config.driver_cache_dir.trim());
    if configured.as_os_str().is_empty() {
        return paths::cache_dir(driver);
    }
    // Next to a directory that is chromedriver's, not inside it.
    match configured.file_name() {
        Some(name) if driver == "geckodriver" && name.eq_ignore_ascii_case("chromedriver") => {
            configured.with_file_name(driver)
        }
        _ => configured.to_path_buf(),
    }
}

async fn download_chromedriver(config: &Config, browser: &str) -> Result<PathBuf> {
    if browser.is_empty() {
        bail!("chrome executable not found; cannot auto-download chromedriver");
    }
    let platform = this_machine(chrome_platform, "chromedriver")?;
    let version = chrome_version(Path::new(browser)).await?;
    // A driver fits every patch level of its build.
    let build = version.rsplit_once('.').map_or("", |(build, _)| build);
    let cache = cache_dir(config, "chromedriver");
    let file = Path::new(platform).join(executable("chromedriver"));

    let _one = DOWNLOAD.lock().await;
    if let Some(cached) = newest_cached(&cache, &format!("{build}."), &file) {
        return Ok(cached);
    }
    let base = config.chrome_for_testing_url.trim().trim_end_matches('/');
    let driver_version = match latest_release(base, build).await {
        Ok(version) => version,
        Err(_) => {
            let major = version.split('.').next().unwrap_or_default();
            latest_release(base, major)
                .await
                .with_context(|| format!("resolve chromedriver version for chrome {version}"))?
        }
    };
    let index: Value = get_json(&format!("{base}/{driver_version}.json")).await?;
    let entries = index["downloads"]["chromedriver"].as_array();
    let entry = entries
        .into_iter()
        .flatten()
        .find(|entry| entry["platform"] == platform);
    let url = entry
        .and_then(|entry| entry["url"].as_str())
        .with_context(|| {
            format!("no chromedriver download for {platform} in version {driver_version}")
        })?;
    tracing::info!(
        browser_version = version,
        driver_version,
        platform,
        "downloading matching chromedriver"
    );
    install(url, &cache.join(&driver_version).join(file)).await
}

async fn latest_release(base: &str, key: &str) -> Result<String> {
    let text = get(&format!("{base}/LATEST_RELEASE_{key}"), 1 << 20).await?;
    let version = String::from_utf8_lossy(&text).trim().to_string();
    // It becomes part of a path.
    if !VERSION.is_match(&version) || version.contains(['/', '\\']) {
        bail!("unexpected version {version:?}");
    }
    Ok(version)
}

async fn download_geckodriver(config: &Config) -> Result<PathBuf> {
    static CURRENT: Mutex<Option<PathBuf>> = Mutex::new(None);
    let platform = this_machine(gecko_platform, "geckodriver")?;
    let cache = cache_dir(config, "geckodriver");
    let file = Path::new(platform).join(executable("geckodriver"));

    let _one = DOWNLOAD.lock().await;
    let known = CURRENT.lock().unwrap().clone();
    if let Some(path) = known.filter(|path| path.starts_with(&cache) && path.is_file()) {
        return Ok(path);
    }
    let release: Value = match get_json(GECKODRIVER_RELEASES).await {
        Ok(release) => release,
        Err(err) => {
            // An older one is better than none, and asking again for every
            // browser would only prolong GitHub's rate limit.
            let Some(cached) = newest_cached(&cache, "v", &file) else {
                return Err(err);
            };
            tracing::warn!(
                err = format!("{err:#}"),
                path = %cached.display(),
                "using a cached geckodriver"
            );
            *CURRENT.lock().unwrap() = Some(cached.clone());
            return Ok(cached);
        }
    };
    let version = release["tag_name"].as_str().unwrap_or_default();
    if version.is_empty() || version.contains(['/', '\\']) {
        bail!("unexpected geckodriver release {version:?}");
    }
    let path = cache.join(version).join(file);
    if !path.is_file() {
        let url = gecko_asset(&release, platform)
            .with_context(|| format!("geckodriver {version} has no download for {platform}"))?;
        tracing::info!(version, platform, "downloading geckodriver");
        install(&url, &path).await?;
    }
    *CURRENT.lock().unwrap() = Some(path.clone());
    Ok(path)
}

/// `-macos.` must not match `-macos-aarch64.`, nor an archive its signature.
fn gecko_asset(release: &Value, platform: &str) -> Option<String> {
    let extension = if platform.starts_with("win") {
        "zip"
    } else {
        "tar.gz"
    };
    let suffix = format!("-{platform}.{extension}");
    let assets = release["assets"].as_array()?;
    let asset = assets.iter().find(|asset| {
        let name = asset["name"].as_str().unwrap_or_default();
        name.to_lowercase().ends_with(&suffix)
    })?;
    asset["browser_download_url"].as_str().map(str::to_string)
}

fn executable(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// `<cache>/<version>/<file>` with the highest version that starts with `prefix`.
fn newest_cached(cache: &Path, prefix: &str, file: &Path) -> Option<PathBuf> {
    let numbers = |name: &str| -> Vec<u64> {
        let parts = name.split(|c: char| !c.is_ascii_digit());
        parts.filter_map(|part| part.parse().ok()).collect()
    };
    let entries = std::fs::read_dir(cache).ok()?.flatten();
    entries
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(prefix) && cache.join(name).join(file).is_file())
        .max_by_key(|name| numbers(name))
        .map(|name| cache.join(name).join(file))
}

static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+\.\d+\.\d+\.\d+").unwrap());

fn find_version(text: &str) -> Option<String> {
    VERSION.find(text).map(|found| found.as_str().to_string())
}

/// Asked once for every version of the file.
async fn chrome_version(browser: &Path) -> Result<String> {
    static KNOWN: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
    let meta = std::fs::metadata(browser)
        .with_context(|| format!("chrome executable {}", browser.display()))?;
    let key = format!(
        "{}|{}|{:?}",
        browser.display(),
        meta.len(),
        meta.modified().ok()
    );
    if let Some(version) = KNOWN.lock().unwrap().get(&key) {
        return Ok(version.clone());
    }
    let version = if cfg!(windows) {
        // There, `--version` opens a window instead.
        version_beside(browser).context("no version directory beside chrome.exe")
    } else {
        ask_version(browser).await
    };
    let version =
        version.with_context(|| format!("detect the version of {}", browser.display()))?;
    KNOWN.lock().unwrap().insert(key, version.clone());
    Ok(version)
}

async fn ask_version(browser: &Path) -> Result<String> {
    let mut failure = anyhow!("no version in its output");
    for arg in ["--product-version", "--version"] {
        let output = tokio::process::Command::new(browser)
            .arg(arg)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(VERSION_TIMEOUT, output).await {
            Ok(Ok(output)) => {
                let text = [output.stdout, output.stderr].concat();
                if let Some(version) = find_version(&String::from_utf8_lossy(&text)) {
                    return Ok(version);
                }
            }
            Ok(Err(err)) => failure = err.into(),
            Err(_) => failure = anyhow!("no answer in {VERSION_TIMEOUT:?}"),
        }
    }
    Err(failure)
}

/// Chrome for Windows keeps its files in a directory named after the version.
fn version_beside(browser: &Path) -> Option<String> {
    let entries = std::fs::read_dir(browser.parent()?).ok()?.flatten();
    entries
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| find_version(&entry.file_name().to_string_lossy()))
        .max_by_key(|version| {
            let parts = version.split('.').map(|part| part.parse().unwrap_or(0));
            parts.collect::<Vec<u64>>()
        })
}

async fn get(url: &str, limit: usize) -> Result<Vec<u8>> {
    let fetch = async {
        let http = reqwest::Client::builder()
            .user_agent(concat!("flaresolverr/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            .timeout(TIMEOUT)
            .build()?;
        let mut response = http.get(url).send().await?.error_for_status()?;
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if data.len() + chunk.len() > limit {
                bail!("more than {limit} bytes");
            }
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    };
    fetch.await.with_context(|| format!("download {url}"))
}

async fn get_json<T: DeserializeOwned>(url: &str) -> Result<T> {
    let data = get(url, 16 << 20).await?;
    serde_json::from_slice(&data).with_context(|| format!("unexpected answer from {url}"))
}

/// Downloads an archive and puts the file with the name of `target` there.
async fn install(url: &str, target: &Path) -> Result<PathBuf> {
    let archive = get(url, MAX_ARCHIVE).await?;
    let (is_zip, path) = (url.ends_with(".zip"), target.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let name = path
            .file_name()
            .context("no file name")?
            .to_string_lossy()
            .into_owned();
        let binary = if is_zip {
            from_zip(&archive, &name)
        } else {
            from_tar_gz(&archive, &name)
        };
        let binary = binary
            .with_context(|| format!("extract {name}"))?
            .with_context(|| format!("no {name} in the archive"))?;
        paths::install_executable(&path, &binary)
            .with_context(|| format!("write {}", path.display()))?;
        Ok(path)
    })
    .await?
}

/// Looked up by its name alone: the directory in the archive varies, and the
/// names in it never become paths.
fn from_zip(archive: &[u8], name: &str) -> Result<Option<Vec<u8>>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(archive))?;
    for index in 0..archive.len() {
        let file = archive.by_index(index)?;
        let is_wanted = file.name()?.rsplit('/').next() == Some(name);
        if is_wanted && file.is_file() {
            return read_binary(file).map(Some);
        }
    }
    Ok(None)
}

fn from_tar_gz(archive: &[u8], name: &str) -> Result<Option<Vec<u8>>> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in archive.entries()? {
        let entry = entry?;
        let is_wanted = entry.path()?.file_name().is_some_and(|own| own == name);
        if is_wanted && entry.header().entry_type().is_file() {
            return read_binary(entry).map(Some);
        }
    }
    Ok(None)
}

fn read_binary(file: impl Read) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    file.take(MAX_ARCHIVE as u64 + 1).read_to_end(&mut data)?;
    if data.is_empty() || data.len() > MAX_ARCHIVE {
        bail!("unexpected size");
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use axum::{Router, http::Uri};
    use serde_json::json;

    use super::*;

    fn zip_with(name: &str, content: &[u8]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for (name, content) in [("d/LICENSE.chromedriver", &b"text"[..]), (name, content)] {
            writer.start_file(name, options).unwrap();
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn tar_with(name: &str, content: &[u8]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, name, content).unwrap();
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn binaries_are_found_by_name_in_both_archives() {
        let archive = zip_with("chromedriver-linux64/chromedriver", b"driver");
        assert_eq!(
            from_zip(&archive, "chromedriver").unwrap().unwrap(),
            b"driver"
        );
        assert_eq!(from_zip(&archive, "other").unwrap(), None);
        let archive = tar_with("./geckodriver", b"driver");
        assert_eq!(
            from_tar_gz(&archive, "geckodriver").unwrap().unwrap(),
            b"driver"
        );
        assert_eq!(from_tar_gz(&archive, "other").unwrap(), None);
        for broken in [&b""[..], b"nonsense"] {
            assert!(from_zip(broken, "x").is_err() && from_tar_gz(broken, "x").is_err());
        }
    }

    #[test]
    fn the_asset_of_the_right_machine() {
        let asset = |name: &str| json!({"name": name, "browser_download_url": format!("u/{name}")});
        let release = json!({"assets": [
            asset("geckodriver-v1-linux-aarch64.tar.gz"),
            asset("geckodriver-v1-linux64.tar.gz.asc"),
            asset("geckodriver-v1-linux64.tar.gz"),
            asset("geckodriver-v1-macos-aarch64.tar.gz"),
            asset("geckodriver-v1-macos.tar.gz"),
            asset("geckodriver-v1-win64.zip"),
        ]});
        for (platform, want) in [
            ("linux64", Some("u/geckodriver-v1-linux64.tar.gz")),
            ("macos", Some("u/geckodriver-v1-macos.tar.gz")),
            ("win64", Some("u/geckodriver-v1-win64.zip")),
            ("linux32", None),
        ] {
            assert_eq!(gecko_asset(&release, platform).as_deref(), want);
        }
    }

    #[test]
    fn versions() {
        assert_eq!(
            find_version("Google Chrome 159.0.8154.112 unknown\n").as_deref(),
            Some("159.0.8154.112")
        );
        assert_eq!(find_version("Chrome 1.2"), None);

        let root = tempfile::tempdir().unwrap();
        for dir in ["99.0.1.2", "150.0.7.10", "150.0.7.9", "SetupMetrics"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        let beside = version_beside(&root.path().join("chrome.exe"));
        assert_eq!(beside.as_deref(), Some("150.0.7.10"));

        for version in ["150.0.7.10", "150.0.7.9", "150.0.70.1"] {
            paths::install_executable(&root.path().join(version).join("p/d"), b"x").unwrap();
        }
        let cached = |prefix: &str| newest_cached(root.path(), prefix, Path::new("p/d"));
        assert_eq!(cached("150.0.7."), Some(root.path().join("150.0.7.10/p/d")));
        assert_eq!(cached("99.0.1."), None);
    }

    #[test]
    fn the_configured_cache_is_shared_sensibly() {
        let config = |dir: &str| Config {
            driver_cache_dir: dir.into(),
            ..Config::default()
        };
        let dir = |config: &Config, driver| cache_dir(config, driver);
        assert_eq!(dir(&config("/c"), "geckodriver"), Path::new("/c"));
        assert_eq!(
            dir(&config("/c/chromedriver"), "geckodriver"),
            Path::new("/c/geckodriver")
        );
        assert_eq!(
            dir(&config("/c/chromedriver"), "chromedriver"),
            Path::new("/c/chromedriver")
        );
        assert!(dir(&config(""), "geckodriver").ends_with("flaresolverr-go/geckodriver"));
    }

    #[cfg(all(unix, target_arch = "x86_64", target_os = "linux"))]
    #[tokio::test]
    async fn a_matching_chromedriver_is_downloaded_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let index = json!({"downloads": {"chromedriver": [
            {"platform": "win64", "url": "x"},
            {"platform": "linux64", "url": format!("{base}/driver.zip")},
        ]}});
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let log = hits.clone();
        let app = Router::new().fallback(move |uri: Uri| async move {
            log.lock().unwrap().push(uri.path().to_string());
            match uri.path() {
                // Nothing for the exact build, so the major version decides.
                "/LATEST_RELEASE_7" => Ok(b"7.0.1.5\n".to_vec()),
                "/7.0.1.5.json" => Ok(index.to_string().into_bytes()),
                "/driver.zip" => Ok(zip_with("a/chromedriver", b"driver")),
                _ => Err(axum::http::StatusCode::NOT_FOUND),
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let root = tempfile::tempdir().unwrap();
        let browser = root.path().join("chrome");
        paths::install_executable(&browser, b"#!/bin/sh\necho Chrome 7.0.1.2\n").unwrap();
        let config = Config {
            chrome_for_testing_url: format!("{base}/"),
            driver_cache_dir: root.path().join("cache").to_string_lossy().into(),
            ..Config::default()
        };
        let browser = browser.to_string_lossy();
        let path = chromedriver(&config, &browser).await.unwrap().unwrap();
        assert!(
            path.ends_with("cache/7.0.1.5/linux64/chromedriver"),
            "{path:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"driver");
        assert_eq!(
            *hits.lock().unwrap(),
            [
                "/LATEST_RELEASE_7.0.1",
                "/LATEST_RELEASE_7",
                "/7.0.1.5.json",
                "/driver.zip"
            ]
        );
        // From now on it works without a network.
        server.abort();
        assert_eq!(chromedriver(&config, &browser).await.unwrap(), Some(path));

        let configured = Config {
            driver_path: " /my/driver ".into(),
            ..config
        };
        let path = chromedriver(&configured, "").await.unwrap();
        assert_eq!(path.as_deref(), Some(Path::new("/my/driver")));
    }
}
