//! Locating the assets of the `loggerhead` crate, which the stores serve.

/// Figure out where loggerhead's bundled `static/` directory lives.
///
/// Checked in order:
/// 1. `LOGGERHEAD_STATIC_DIR` env var (lets packagers point us at
///    `/usr/share/loggerhead/static` or similar).
/// 2. `${CARGO_MANIFEST_DIR}/../target/..` guess so `cargo run` works
///    out of a checked-out source tree.
pub fn static_dir() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("LOGGERHEAD_STATIC_DIR") {
        let pb = std::path::PathBuf::from(p);
        if pb.is_dir() {
            return Some(pb);
        }
    }
    // Fallback: search cargo's registry for the loggerhead crate's
    // bundled assets. This isn't guaranteed to resolve in production
    // installs but makes `cargo run` and `cargo test` work out of the
    // box.
    let home = std::env::var("CARGO_HOME")
        .ok()
        .or_else(|| std::env::var("HOME").ok().map(|h| format!("{}/.cargo", h)))?;
    let candidates = std::fs::read_dir(format!("{}/registry/src", home)).ok()?;
    for entry in candidates.flatten() {
        let sub = entry.path();
        if let Ok(index) = std::fs::read_dir(&sub) {
            for lh in index.flatten() {
                let name = lh.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("loggerhead-") {
                    let s = lh.path().join("static");
                    if s.is_dir() {
                        return Some(s);
                    }
                }
            }
        }
    }
    None
}
