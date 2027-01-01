//! Names that never sync: operating system clutter, editor lock files,
//! Vinkje's own temporary files, and whatever patterns the user adds.

use globset::{Glob, GlobSet, GlobSetBuilder};

/// Prefix of Vinkje's temporary download files.
pub const STAGING_PREFIX: &str = ".vinkje-tmp-";

pub const DEFAULT_PATTERNS: &[&str] = &[
    ".DS_Store",
    "._*",
    ".Spotlight-V100",
    ".Trashes",
    ".fseventsd",
    "Thumbs.db",
    "ehthumbs.db",
    "desktop.ini",
    "$RECYCLE.BIN",
    "~$*",
    ".~lock.*#",
    "*.swp",
    "*.part",
    "*.crdownload",
    ".vinkje-tmp-*",
    ".vinkje-folder",
    ".vinkje-trash",
    ".directory",
];

#[derive(Clone, Debug)]
pub struct IgnoreRules {
    names: GlobSet,
    paths: GlobSet,
}

impl Default for IgnoreRules {
    fn default() -> Self {
        Self::new(&[]).expect("the built-in patterns are valid")
    }
}

impl IgnoreRules {
    /// Patterns without a slash match a name at any depth. Patterns with a
    /// slash match the path from the top of the sync folder.
    pub fn new(user_patterns: &[String]) -> Result<Self, String> {
        let mut names = GlobSetBuilder::new();
        let mut paths = GlobSetBuilder::new();
        let all = DEFAULT_PATTERNS.iter().map(|s| s.to_string()).chain(user_patterns.iter().cloned());
        for p in all {
            let p = p.trim();
            if p.is_empty() || p.starts_with('#') {
                continue;
            }
            let glob = Glob::new(p.trim_start_matches('/')).map_err(|e| format!("bad ignore pattern {p:?}: {e}"))?;
            if p.contains('/') {
                paths.add(glob);
            } else {
                names.add(glob);
            }
        }
        Ok(IgnoreRules {
            names: names.build().map_err(|e| e.to_string())?,
            paths: paths.build().map_err(|e| e.to_string())?,
        })
    }

    /// Whether this path is left alone. A path is ignored when it, or any
    /// folder above it, matches.
    pub fn is_ignored(&self, path: &str) -> bool {
        if path.is_empty() {
            return false;
        }
        if path.split('/').any(|part| self.names.is_match(part)) {
            return true;
        }
        if self.paths.is_empty() {
            return false;
        }
        let mut at = path;
        loop {
            if self.paths.is_match(at) {
                return true;
            }
            at = crate::path::parent(at);
            if at.is_empty() {
                return false;
            }
        }
    }

    pub fn is_ignored_name(&self, name: &str) -> bool {
        self.names.is_match(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_user_patterns() {
        let r = IgnoreRules::new(&["*.bak".into(), "build/out".into(), "# a comment".into()]).unwrap();
        assert!(r.is_ignored(".DS_Store"));
        assert!(r.is_ignored("a/b/.DS_Store"));
        assert!(r.is_ignored("docs/~$report.docx"));
        assert!(r.is_ignored("x/.vinkje-tmp-123"));
        assert!(r.is_ignored("a/old.bak"));
        assert!(r.is_ignored("build/out"));
        assert!(r.is_ignored("build/out/deep/file"));
        assert!(!r.is_ignored("other/build/out"));
        assert!(!r.is_ignored("a/report.docx"));
        assert!(!r.is_ignored(""));
        assert!(IgnoreRules::new(&["[".into()]).is_err());
    }
}
