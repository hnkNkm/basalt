//! Mount-table path resolution for the VFS.
//!
//! `find` picks the longest mount prefix of a normalized absolute path and
//! returns the mount index plus the mount-relative suffix (no leading slash,
//! `""` for the mount point itself). A prefix only matches at a component
//! boundary (`/dev` matches `/dev` and `/dev/x`, never `/devx`); the root
//! mount `/` (or `""`) matches every path. The comparison is case-sensitive:
//! mount names are a kernel namespace, not a filesystem's naming rules (the
//! FAT backend keeps its own case-insensitive lookup below the VFS).
//!
//! Paths reaching this function are already normalized by
//! `kcore::path::resolve_path` (no `.`/`..`, no empty components, no trailing
//! slash), but one trailing slash on the lookup path is tolerated anyway:
//! `/dev/` resolves like `/dev`. Mount paths themselves are normalized
//! constants (`/`, `/dev`, `/tmp`, ...).

/// Longest mount prefix of `path`: `(mount index, mount-relative suffix)`.
/// `mounts` is a packed table of normalized absolute mount paths (any order);
/// the suffix borrows `path` and never starts or ends with `/`. `None` when
/// no mount covers the path.
pub fn find<'p>(mounts: &[&str], path: &'p str) -> Option<(usize, &'p str)> {
    // Tolerate one trailing slash (paths from resolve_path have none; `/` and
    // the empty string stay as they are).
    let path = path
        .strip_suffix('/')
        .filter(|p| !p.is_empty())
        .unwrap_or(path);
    let mut best: Option<(usize, usize)> = None; // (index, mount length)
    let mut i = 0;
    while i < mounts.len() {
        let m = mounts[i];
        let m = if m == "/" { "" } else { m };
        if !path.starts_with(m) {
            i += 1;
            continue;
        }
        let boundary = path.len() == m.len() || path.as_bytes()[m.len()] == b'/';
        if !boundary {
            i += 1;
            continue;
        }
        if best.is_none_or(|(_, len)| m.len() > len) {
            best = Some((i, m.len()));
        }
        i += 1;
    }
    best.map(|(i, len)| {
        let rel = if len == path.len() {
            ""
        } else {
            &path[len + 1..]
        };
        (i, rel)
    })
}

#[cfg(test)]
mod tests {
    use super::find;

    const M: [&str; 3] = ["/", "/dev", "/devices"];

    #[test]
    fn root_covers_everything() {
        assert_eq!(find(&M, "/"), Some((0, "")));
        assert_eq!(find(&M, "/x"), Some((0, "x")));
        assert_eq!(find(&M, "/a/b"), Some((0, "a/b")));
        assert_eq!(find(&["/"], "/deep/path"), Some((0, "deep/path")));
    }

    #[test]
    fn longest_prefix_wins_at_component_boundaries() {
        assert_eq!(find(&M, "/dev"), Some((1, "")));
        assert_eq!(find(&M, "/dev/null"), Some((1, "null")));
        assert_eq!(find(&M, "/devices"), Some((2, "")));
        assert_eq!(find(&M, "/devices/block"), Some((2, "block")));
        // `/dev` must not match inside `/devx` or `/devices` by bytes.
        assert_eq!(find(&M, "/devx"), Some((0, "devx")));
        // Table order is irrelevant.
        assert_eq!(find(&["/tmp", "/"], "/tmp/a/b"), Some((0, "a/b")));
        assert_eq!(find(&["/tmp", "/"], "/usr"), Some((1, "usr")));
    }

    #[test]
    fn trailing_slash_and_exact_mount_point() {
        assert_eq!(find(&M, "/dev/"), Some((1, "")));
        assert_eq!(find(&M, "/dev/null/"), Some((1, "null")));
        assert_eq!(find(&["/"], ""), Some((0, "")));
        assert_eq!(find(&["/"], "/"), Some((0, "")));
    }

    #[test]
    fn case_sensitive_and_no_unmounted_prefix() {
        assert_eq!(find(&M, "/DEV/null"), Some((0, "DEV/null")));
        assert_eq!(find(&["/tmp"], "/tmp"), Some((0, "")));
        assert_eq!(find(&["/tmp"], "/tmp/x/y"), Some((0, "x/y")));
        assert_eq!(find(&["/tmp"], "/tmpfile"), None);
        assert_eq!(find(&["/dev"], "/devx"), None);
        assert_eq!(find(&[], "/"), None);
    }
}
