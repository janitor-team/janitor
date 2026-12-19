//! Locating the assets of the `loggerhead` crate, which the stores serve.

use std::path::{Path, PathBuf};

/// The version of the `loggerhead` package in the contents of a
/// `Cargo.lock`.
fn locked_version(lock: &str) -> Option<&str> {
    let mut lines = lock.lines();
    lines.find(|line| *line == r#"name = "loggerhead""#)?;
    lines
        .next()?
        .strip_prefix(r#"version = ""#)?
        .strip_suffix('"')
}

/// The `static/` directory of the given version of loggerhead in cargo's
/// registry.
fn registry_static_dir(cargo_home: &Path, version: &str) -> Option<PathBuf> {
    std::fs::read_dir(cargo_home.join("registry/src"))
        .ok()?
        .flatten()
        .map(|index| {
            index
                .path()
                .join(format!("loggerhead-{version}"))
                .join("static")
        })
        .find(|dir| dir.is_dir())
}

/// Figure out where loggerhead's bundled `static/` directory lives.
///
/// This is the directory `LOGGERHEAD_STATIC_DIR` names, which is how an
/// installation says where the assets are. Without it, the sources of the
/// loggerhead version that this workspace locks are looked up in cargo's
/// registry, which makes `cargo run` and `cargo test` work from a
/// checkout.
pub fn static_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("LOGGERHEAD_STATIC_DIR").map(PathBuf::from) {
        if dir.is_dir() {
            return Some(dir);
        }
    }
    let lock =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.lock")).ok()?;
    let version = locked_version(&lock)?;
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cargo")))?;
    registry_static_dir(&cargo_home, version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_locked_version() {
        let lock = r#"[[package]]
name = "log"
version = "0.4.22"

[[package]]
name = "loggerhead"
version = "3.2.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "lru"
version = "0.18.4"
"#;
        assert_eq!(locked_version(lock), Some("3.2.0"));
        assert_eq!(locked_version("[[package]]\nname = \"log\"\n"), None);
    }

    #[test]
    fn test_registry_static_dir() {
        let home = tempfile::tempdir().unwrap();
        let index = home.path().join("registry/src/index.crates.io-0");
        std::fs::create_dir_all(index.join("loggerhead-3.1.0/static")).unwrap();
        std::fs::create_dir_all(index.join("loggerhead-3.2.0/static")).unwrap();
        assert_eq!(
            registry_static_dir(home.path(), "3.2.0"),
            Some(index.join("loggerhead-3.2.0/static"))
        );
        assert_eq!(registry_static_dir(home.path(), "3.0.2"), None);
    }
}
