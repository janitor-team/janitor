//! The path that a service serves its public pages under.

/// Require a leading `/` and drop any trailing `/`, so `/` means the root.
pub fn normalize_path_prefix(prefix: &str) -> Result<String, String> {
    if !prefix.starts_with('/') {
        return Err(format!("path prefix {:?} must start with /", prefix));
    }
    Ok(prefix.trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_path_prefix() {
        assert_eq!(normalize_path_prefix("/git").unwrap(), "/git");
        assert_eq!(
            normalize_path_prefix("/janitor/git/").unwrap(),
            "/janitor/git"
        );
        assert_eq!(normalize_path_prefix("/").unwrap(), "");
        assert_eq!(
            normalize_path_prefix("janitor/git").unwrap_err(),
            "path prefix \"janitor/git\" must start with /"
        );
    }
}
