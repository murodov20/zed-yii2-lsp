//! Minimal glob matching for settings (`include`, `exclude`, `versionOverrides`).
//!
//! Supported syntax: `**` (any number of path segments), `*` (any characters
//! inside one segment), `?` (one character). Patterns are matched against
//! paths relative to the settings file, using `/` as separator. A pattern
//! without wildcards also matches everything below it (`legacy` == `legacy/**`).

pub fn matches(pattern: &str, rel_path: &str) -> bool {
    let pattern = pattern.trim().trim_start_matches("./").trim_end_matches('/');
    let rel_path = rel_path.trim_start_matches("./");
    if pattern.is_empty() {
        return false;
    }
    let pat: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
    if !pattern.contains(['*', '?']) {
        // Plain directory or file prefix.
        return path.len() >= pat.len() && pat.iter().zip(&path).all(|(a, b)| a == b);
    }
    match_segments(&pat, &path)
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    match pat.first() {
        None => path.is_empty(),
        Some(&"**") => (0..=path.len()).any(|i| match_segments(&pat[1..], &path[i..])),
        Some(p) => match path.first() {
            Some(s) if match_segment(p.as_bytes(), s.as_bytes()) => match_segments(&pat[1..], &path[1..]),
            _ => false,
        },
    }
}

fn match_segment(p: &[u8], s: &[u8]) -> bool {
    match p.first() {
        None => s.is_empty(),
        Some(b'*') => (0..=s.len()).any(|i| match_segment(&p[1..], &s[i..])),
        Some(b'?') => !s.is_empty() && match_segment(&p[1..], &s[1..]),
        Some(c) => s.first() == Some(c) && match_segment(&p[1..], &s[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn globs() {
        assert!(matches("legacy/**", "legacy/protected/a.php"));
        assert!(matches("legacy/**", "legacy"));
        assert!(matches("legacy", "legacy/x.php"));
        assert!(!matches("legacy", "legacy2/x.php"));
        assert!(matches("**/views/*.php", "frontend/views/index.php"));
        assert!(!matches("**/views/*.php", "frontend/views/site/index.php"));
        assert!(matches("app/*/x?.php", "app/a/x1.php"));
        assert!(!matches("app/**", "common/a.php"));
    }
}
