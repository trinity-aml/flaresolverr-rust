//! A chromedriver without the variables it plants into every page.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result, bail};
use regex::bytes::Regex;
use sha2::{Digest, Sha256};

/// Same length as what it replaces, padded: the binary's offsets must not move.
const REPLACEMENT: &[u8] = br#"{console.log("undetected chromedriver 1337!")}"#;
const PATCHED_MARK: &[u8] = b"undetected chromedriver";

/// The path of the patched copy of `driver`, made on first use. The original
/// stays as it is. The copy is found by the original's path, size and time, so
/// a new version gets a new copy.
pub fn patched(driver: &Path) -> Result<PathBuf> {
    patched_in(&crate::paths::cache_dir("patched-chromedriver"), driver)
}

fn patched_in(cache: &Path, driver: &Path) -> Result<PathBuf> {
    let meta =
        fs::metadata(driver).with_context(|| format!("chromedriver {}", driver.display()))?;
    if meta.is_dir() {
        bail!("chromedriver path {} is a directory", driver.display());
    }
    let modified = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let key = format!(
        "{}|{}|{}",
        driver.display(),
        meta.len(),
        modified.as_nanos()
    );
    let key: String = Sha256::digest(key)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let copy = cache.join(key).join(driver.file_name().unwrap_or_default());

    static LOCK: Mutex<()> = Mutex::new(());
    let _lock = LOCK.lock().unwrap();
    if !copy.is_file() {
        let mut content = fs::read(driver).context("read chromedriver")?;
        patch(&mut content);
        crate::paths::install_executable(&copy, &content).context("write patched chromedriver")?;
    }
    Ok(copy)
}

fn patch(content: &mut [u8]) {
    static INJECTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s-u)\{window\.cdc.*?;\}").unwrap());
    if content
        .windows(PATCHED_MARK.len())
        .any(|window| window == PATCHED_MARK)
    {
        return;
    }
    let Some(found) = INJECTED.find(content).map(|found| found.range()) else {
        tracing::debug!("chromedriver has nothing to patch");
        return;
    };
    let target = &mut content[found];
    if target.len() < REPLACEMENT.len() {
        return;
    }
    target.fill(b' ');
    target[..REPLACEMENT.len()].copy_from_slice(REPLACEMENT);
}

#[cfg(test)]
mod tests {
    use super::*;

    const INJECTED: &str = "{window.cdc_adoQpoasnfa76pfcZLmcfl_Array = window.Array;\nwindow.cdc_adoQpoasnfa76pfcZLmcfl_JSON = window.JSON;}";

    fn original() -> Vec<u8> {
        [b"\x7fELF\xff\x00", INJECTED.as_bytes(), b"\xfe rest;}"].concat()
    }

    #[test]
    fn the_injected_code_goes_and_nothing_moves() {
        let mut content = original();
        patch(&mut content);
        assert_eq!(content.len(), original().len());
        let text = String::from_utf8_lossy(&content);
        assert!(!text.contains("window.cdc"), "{text}");
        assert!(text.contains(r#"{console.log("undetected chromedriver 1337!")}  "#));
        assert!(content.ends_with(b"\xfe rest;}"));
        let once = content.clone();
        patch(&mut content);
        assert_eq!(content, once);
    }

    #[test]
    fn a_driver_is_patched_once_per_version() {
        let root = tempfile::tempdir().unwrap();
        let (cache, driver) = (root.path().join("cache"), root.path().join("chromedriver"));
        fs::write(&driver, original()).unwrap();
        let first = patched_in(&cache, &driver).unwrap();
        assert_eq!(patched_in(&cache, &driver).unwrap(), first);
        assert_eq!(fs::read(&driver).unwrap(), original());
        assert_eq!(first.file_name(), driver.file_name());

        fs::write(&driver, [&original()[..], b"v2"].concat()).unwrap();
        let second = patched_in(&cache, &driver).unwrap();
        assert_ne!(second, first);
        assert!(fs::read(second).unwrap().ends_with(b"v2"));

        let missing = patched_in(&cache, &root.path().join("nope")).unwrap_err();
        assert!(format!("{missing:#}").contains("nope"), "{missing:#}");
        assert!(patched_in(&cache, root.path()).is_err());
    }
}
