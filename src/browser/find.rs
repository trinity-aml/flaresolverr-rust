//! Finding a browser when the config names none.

use std::path::{Path, PathBuf};

use crate::paths::find_program;

const CHROME_NAMES: [&str; 5] = [
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "chrome",
];

/// Where the installers put it on systems that do not add it to `PATH`.
fn chrome_places() -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        return vec![
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into(),
            "/Applications/Chromium.app/Contents/MacOS/Chromium".into(),
        ];
    }
    if cfg!(windows) {
        let dirs = ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"];
        return dirs
            .iter()
            .filter_map(std::env::var_os)
            .map(|dir| Path::new(&dir).join(r"Google\Chrome\Application\chrome.exe"))
            .collect();
    }
    Vec::new()
}

pub fn chrome() -> Option<PathBuf> {
    let on_path = CHROME_NAMES.iter().find_map(|name| find_program(name));
    on_path.or_else(|| chrome_places().into_iter().find(|path| path.is_file()))
}

/// Camoufox, or else Firefox.
pub fn firefox() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    // Camoufox before any Firefox: it is what passes the challenges.
    candidates.extend(find_program("camoufox"));
    if let Some(home) = std::env::home_dir() {
        let dir = home.join(".cache/camoufox");
        candidates.extend([dir.join("camoufox"), dir.join("camoufox-bin")]);
    }
    candidates.extend(find_program("firefox"));
    candidates.extend(
        [
            // The browser behind the wrapper script in PATH.
            "/usr/lib/firefox/firefox",
            "/usr/lib/firefox-esr/firefox-esr",
            "/opt/firefox/firefox",
            "/Applications/Firefox.app/Contents/MacOS/firefox",
        ]
        .map(PathBuf::from),
    );
    best_firefox(&candidates)
}

/// The first one that geckodriver will accept, or else the first one there is:
/// geckodriver's error is clearer than "not found".
fn best_firefox(candidates: &[PathBuf]) -> Option<PathBuf> {
    let mut existing = candidates.iter().filter(|path| path.is_file());
    let first = existing.clone().next();
    existing.find(|path| is_gecko(path)).or(first).cloned()
}

/// Whether this is the browser itself. geckodriver identifies it by a file next
/// to it; the scripts that snap and flatpak put into `PATH` have none.
fn is_gecko(path: &Path) -> bool {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let Some(dir) = path.parent() else {
        return false;
    };
    let resources = dir.join("../Resources");
    ["application.ini", "platform.ini"]
        .iter()
        .any(|marker| dir.join(marker).is_file() || resources.join(marker).is_file())
}

/// Whether a configured browser needs geckodriver, going by its name.
pub fn is_firefox_name(path: &str) -> bool {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_lowercase();
    name.contains("firefox") || name.contains("camoufox")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "x").unwrap();
        path
    }

    #[test]
    fn the_real_browser_beats_a_wrapper_script() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let wrapper = file(root, "bin/firefox");
        let missing = root.join("missing/camoufox");
        assert_eq!(best_firefox(std::slice::from_ref(&missing)), None);
        // Nothing better: geckodriver will say what is wrong with it.
        assert_eq!(
            best_firefox(&[missing.clone(), wrapper.clone()]),
            Some(wrapper.clone())
        );

        let real = file(root, "lib/firefox/firefox");
        file(root, "lib/firefox/application.ini");
        assert_eq!(best_firefox(&[missing, wrapper, real.clone()]), Some(real));
    }

    #[test]
    fn layouts_of_a_real_browser() {
        let root = tempfile::tempdir().unwrap();
        let mac = file(root.path(), "Contents/MacOS/firefox");
        assert!(!is_gecko(&mac));
        file(root.path(), "Contents/Resources/platform.ini");
        assert!(is_gecko(&mac));
        #[cfg(unix)]
        {
            let link = root.path().join("firefox");
            std::os::unix::fs::symlink(&mac, &link).unwrap();
            assert!(is_gecko(&link));
        }
    }

    #[test]
    fn firefox_names() {
        for (path, want) in [
            ("/usr/bin/Firefox-esr", true),
            (r"C:\x\camoufox.exe", true),
            ("/opt/firefox/chrome", false),
            ("", false),
        ] {
            assert_eq!(is_firefox_name(path), want, "{path}");
        }
    }
}
