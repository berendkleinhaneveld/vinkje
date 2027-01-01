//! Paths inside a sync folder: relative, slash-separated, no leading slash.
//! The empty string is the sync folder itself.

pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

pub fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

pub fn name(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

pub fn depth(path: &str) -> usize {
    if path.is_empty() { 0 } else { path.matches('/').count() + 1 }
}

/// `path` is `dir` itself or lies below it.
pub fn is_under(path: &str, dir: &str) -> bool {
    dir.is_empty() || path == dir || (path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/')
}

/// `path` lies strictly below `dir`.
pub fn is_below(path: &str, dir: &str) -> bool {
    path != dir && is_under(path, dir)
}

/// Replaces the leading `from` of `path` with `to`. `path` must be under `from`.
pub fn rebase(path: &str, from: &str, to: &str) -> String {
    debug_assert!(is_under(path, from));
    format!("{to}{}", &path[from.len()..])
}

/// The key range that holds everything strictly below `dir` in a sorted map:
/// `dir/` up to, but not including, `dir0` (`0` follows `/` in ASCII).
pub fn below_range(dir: &str) -> (String, String) {
    (format!("{dir}/"), format!("{dir}0"))
}

/// Each ancestor folder of `path`, nearest first, without the sync folder.
pub fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    let mut at = path;
    std::iter::from_fn(move || {
        at = parent(at);
        if at.is_empty() { None } else { Some(at) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basics() {
        assert_eq!(join("", "a"), "a");
        assert_eq!(join("a/b", "c"), "a/b/c");
        assert_eq!(parent("a/b/c"), "a/b");
        assert_eq!(parent("a"), "");
        assert_eq!(name("a/b/c"), "c");
        assert_eq!(depth(""), 0);
        assert_eq!(depth("a/b"), 2);
        assert!(is_under("a/b", "a"));
        assert!(is_under("a", "a"));
        assert!(!is_under("ab", "a"));
        assert!(!is_below("a", "a"));
        assert_eq!(rebase("a/b/c", "a/b", "x"), "x/c");
        assert_eq!(ancestors("a/b/c").collect::<Vec<_>>(), vec!["a/b", "a"]);
        let (lo, hi) = below_range("a");
        assert!(lo.as_str() <= "a/b" && "a/b" < hi.as_str());
        assert!(!("a b" >= lo.as_str() && "a b" < hi.as_str()));
        assert!(!("ab" >= lo.as_str() && "ab" < hi.as_str()));
    }
}
