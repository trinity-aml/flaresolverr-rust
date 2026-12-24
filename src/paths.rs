//! Finding programs and the cache directory.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

/// Looks a program up in `PATH`.
pub fn find_program(name: &str) -> Option<PathBuf> {
    find_program_in(&env::var_os("PATH")?, name)
}

fn find_program_in(path: &std::ffi::OsStr, name: &str) -> Option<PathBuf> {
    env::split_paths(path)
        // An empty entry means the current directory, where anyone may have
        // put anything.
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(format!("{name}{}", env::consts::EXE_SUFFIX)))
        .find(|file| is_executable(file))
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 == 0 {
        return false;
    }
    meta.is_file()
}

/// `<user cache>/flaresolverr-go/<name>`: the cache of flaresolverr-go, so that
/// switching between the two programs downloads nothing twice.
pub fn cache_dir(name: &str) -> PathBuf {
    let env_dir = |name: &str| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = if cfg!(windows) {
        env_dir("LocalAppData")
    } else if cfg!(target_os = "macos") {
        env::home_dir().map(|home| home.join("Library/Caches"))
    } else {
        env_dir("XDG_CACHE_HOME").or_else(|| env::home_dir().map(|home| home.join(".cache")))
    };
    let base = base.unwrap_or_else(|| env::temp_dir().join("flaresolverr-go-cache"));
    base.join("flaresolverr-go").join(name)
}

/// Writes an executable file so that nobody ever sees half of it.
pub fn install_executable(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o755));
    let mut file = builder.prefix(".download-").tempfile_in(dir)?;
    file.write_all(content)?;
    file.persist(path)?;
    // The umask may have taken something away.
    #[cfg(unix)]
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn only_executable_files_on_the_path_are_programs() {
        let root = tempfile::tempdir().unwrap();
        let [first, second] = ["first", "second"].map(|name| root.path().join(name));
        fs::create_dir_all(first.join("tool")).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(first.join("data"), "x").unwrap();
        install_executable(&second.join("tool"), b"#!/bin/sh\n").unwrap();

        let path = env::join_paths([Path::new(""), &first, &second]).unwrap();
        assert_eq!(find_program_in(&path, "tool"), Some(second.join("tool")));
        assert_eq!(find_program_in(&path, "data"), None);
        assert_eq!(find_program_in(&path, "missing"), None);
    }

    #[test]
    fn an_installed_file_is_executable_and_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("a/b/driver");
        install_executable(&path, b"one").unwrap();
        install_executable(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }
}
