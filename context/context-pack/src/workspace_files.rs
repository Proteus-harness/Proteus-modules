use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
    io::Read,
    path::{Component, Path, PathBuf},
};

const SMALL_WORKSPACE_FILE_BYTES: usize = 8 * 1024;

pub(crate) fn read_bounded_workspace_utf8_file(
    root: &Path,
    path: &Path,
    max_bytes: usize,
    cancelled: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<Option<String>> {
    Ok(
        read_bounded_workspace_bytes(root, path, max_bytes, cancelled)?.map(|bytes| {
            match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
            }
        }),
    )
}

pub(crate) struct BoundedUtf8Prefix {
    pub(crate) content: String,
    pub(crate) bytes_read: usize,
}

#[cfg(test)]
std::thread_local! {
    pub(super) static RAW_PREFIX_BUFFER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Reads a valid UTF-8 prefix without exceeding `max_bytes` in either the raw
/// read or the returned string. Project instructions use this because their
/// shared budget is defined in bytes across all ancestor directories.
pub(crate) fn read_bounded_workspace_utf8_prefix(
    root: &Path,
    path: &Path,
    max_bytes: usize,
    cancelled: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<Option<BoundedUtf8Prefix>> {
    let Some(bytes) = read_bounded_workspace_bytes(root, path, max_bytes, cancelled)? else {
        return Ok(None);
    };
    let bytes_read = bytes.len();
    #[cfg(test)]
    RAW_PREFIX_BUFFER.with(|pointer| pointer.set(bytes.as_ptr() as usize));
    let content = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let validation = error.utf8_error();
            let valid = validation.valid_up_to();
            // A byte budget often cuts the last code point. Reuse the buffer
            // for a substantial prefix when its spare capacity remains small;
            // malformed files or large excess capacity still get tight copies.
            let mut bytes = error.into_bytes();
            if validation.error_len().is_none()
                && valid >= SMALL_WORKSPACE_FILE_BYTES
                && bytes.capacity() - valid <= SMALL_WORKSPACE_FILE_BYTES
            {
                bytes.truncate(valid);
                String::from_utf8(bytes)?
            } else {
                std::str::from_utf8(&bytes[..valid])?.to_owned()
            }
        }
    };
    Ok(Some(BoundedUtf8Prefix {
        content,
        bytes_read,
    }))
}

#[cfg(test)]
std::thread_local! {
    pub(super) static WORKSPACE_READ_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const WORKSPACE_READ_INTERVAL: usize = 64 * 1024;

struct WorkspaceRead<'a> {
    file: std::fs::File,
    remaining: usize,
    cancelled: &'a dyn Fn() -> anyhow::Result<()>,
}

impl Read for WorkspaceRead<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            // Interrupted would tell read_to_end to retry rather than stop.
            (self.cancelled)().map_err(std::io::Error::other)?;
            self.remaining = WORKSPACE_READ_INTERVAL;
        }
        let limit = self.remaining.min(buffer.len());
        let size = self.file.read(&mut buffer[..limit])?;
        self.remaining -= size;
        #[cfg(test)]
        WORKSPACE_READ_BYTES.with(|bytes| bytes.set(bytes.get() + size));
        Ok(size)
    }
}

// The two text policies share the same confinement check and raw-byte limit.
fn read_bounded_workspace_bytes(
    root: &Path,
    path: &Path,
    max_bytes: usize,
    cancelled: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<Option<Vec<u8>>> {
    cancelled()?;
    let root = root.canonicalize()?;
    let resolved = match path.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !resolved.starts_with(&root) {
        return Ok(None);
    }
    let metadata = std::fs::metadata(&resolved)?;
    if !metadata.is_file() {
        return Ok(None);
    }
    // Valid text keeps this allocation after decoding, so a tiny regular file
    // should not keep an 8 KiB reserve. The read limit still does not trust size.
    let capacity = metadata
        .len()
        .min(max_bytes as u64)
        .min(SMALL_WORKSPACE_FILE_BYTES as u64) as usize;
    let mut bytes = Vec::with_capacity(capacity);
    WorkspaceRead {
        file: std::fs::File::open(resolved)?,
        remaining: WORKSPACE_READ_INTERVAL,
        cancelled,
    }
    .take(max_bytes as u64)
    .read_to_end(&mut bytes)?;
    cancelled()?;
    Ok(Some(bytes))
}

pub(crate) fn safe_relative_path(value: &str) -> Option<PathBuf> {
    let path = Path::new(value);
    if path.is_absolute() {
        return None;
    }
    let mut safe = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => safe.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if safe.as_os_str().is_empty() {
        None
    } else {
        Some(safe)
    }
}

pub(crate) fn render_workspace_tree(
    root: &Path,
    max_entries: usize,
    max_depth: usize,
    skip_entries: &[String],
    check_cancelled: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<String> {
    let mut tree = TreeEntries::default();
    let skip_entries = TreeSkipEntries::new(skip_entries);
    append_tree_directory(
        root,
        root,
        max_entries,
        max_depth,
        &skip_entries,
        &mut tree,
        check_cancelled,
    )?;
    tree.text.shrink_to_fit();
    Ok(tree.text)
}

#[derive(Default)]
struct TreeEntries {
    text: String,
    count: usize,
}

fn append_tree_directory(
    root: &Path,
    current: &Path,
    max_entries: usize,
    remaining_depth: usize,
    skip_entries: &TreeSkipEntries<'_>,
    tree: &mut TreeEntries,
    check_cancelled: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    check_cancelled()?;
    if tree.count >= max_entries {
        return Ok(());
    }

    let entries = match std::fs::read_dir(current) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let capacity = max_entries - tree.count;
    let mut children: BTreeMap<_, _> = BTreeMap::new();
    let relative_parent = current.strip_prefix(root).unwrap_or(current);
    let mut path = PathBuf::new();
    let check_skips = !skip_entries.is_empty();
    let check_relative = check_skips && skip_entries.needs_relative_path(relative_parent);
    const CHECK_EVERY: usize = 128;
    for (index, child) in entries.enumerate() {
        // A small output limit still requires scanning all sibling names to
        // select the first entries in lexical order.
        if index != 0 && index % CHECK_EVERY == 0 {
            check_cancelled()?;
        }
        let child = child?;
        let name = child.file_name();
        // Every admitted child consumes at least one row. A larger key
        // cannot enter the remaining output, even before descending.
        if children.len() == capacity
            && children
                .last_key_value()
                .is_some_and(|((last, _), _)| &name >= last)
        {
            continue;
        }
        if check_skips {
            let display_name = name.to_string_lossy();
            let relative =
                check_relative.then(|| tree_display_path(relative_parent, &name, &mut path));
            if skip_entries.matches(&display_name, relative.as_deref()) {
                continue;
            }
        }
        let file_type = child.file_type();
        if file_type
            .as_ref()
            .is_ok_and(|kind| !kind.is_dir() && !kind.is_file())
        {
            continue;
        }
        // Keep any file_type error in lexical order: do not return it unless
        // this child is still needed after emitting earlier descendants.
        // Both paths can be rebuilt from the basename, without owning a copy
        // of either for every candidate in the bounded sibling set.
        children.insert((name, index), file_type);
        if children.len() > capacity {
            children.pop_last();
        }
    }

    for (index, ((name, _), file_type)) in children.into_iter().enumerate() {
        if index % CHECK_EVERY == 0 {
            check_cancelled()?;
        }
        if tree.count >= max_entries {
            break;
        }
        let file_type = file_type?;
        // Entries are visited in final output order; emit them without
        // holding a second copy of each line for a later join.
        if tree.count > 0 {
            tree.text.push('\n');
        }
        tree.text
            .push_str(&tree_display_path(relative_parent, &name, &mut path));
        tree.count += 1;
        if file_type.is_dir() {
            tree.text.push('/');
            if let Some(child_depth) = remaining_depth.checked_sub(1) {
                append_tree_directory(
                    root,
                    join_child(current, &name, &mut path),
                    max_entries,
                    child_depth,
                    skip_entries,
                    tree,
                    check_cancelled,
                )?;
            }
        }
    }
    Ok(())
}

fn join_child<'a>(parent: &Path, name: &OsStr, scratch: &'a mut PathBuf) -> &'a Path {
    scratch.clear();
    scratch.push(parent);
    scratch.push(name);
    scratch
}

fn tree_display_path<'a>(parent: &Path, name: &'a OsStr, scratch: &'a mut PathBuf) -> Cow<'a, str> {
    let path = if parent.as_os_str().is_empty() {
        Path::new(name)
    } else {
        join_child(parent, name, scratch)
    };
    let relative = path.to_string_lossy();
    if relative.contains('\\') {
        Cow::Owned(relative.replace('\\', "/"))
    } else {
        relative
    }
}

#[cfg(test)]
std::thread_local! {
    pub(super) static TREE_SKIP_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

enum TreeSkipEntries<'a> {
    Small {
        entries: &'a [String],
        has_relative_paths: bool,
    },
    Indexed(HashSet<&'a str>),
}

impl<'a> TreeSkipEntries<'a> {
    fn new(entries: &'a [String]) -> Self {
        // The default profiles only have a handful of skips. Very large
        // lists share one borrowed exact-match index across directories.
        if entries.len() <= 16 {
            Self::Small {
                entries,
                has_relative_paths: entries.iter().any(|entry| entry.contains('/')),
            }
        } else {
            Self::Indexed(entries.iter().map(String::as_str).collect())
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Self::Small { entries, .. } if entries.is_empty())
    }

    fn needs_relative_path(&self, parent: &Path) -> bool {
        let Self::Small {
            entries,
            has_relative_paths,
        } = self
        else {
            // Do not scan a large index just to prepare a directory.
            return true;
        };
        if !cfg!(unix) {
            return true;
        }
        if !has_relative_paths {
            // A nested display path has a slash, and at the root it differs
            // from the basename only when normalization introduces a slash.
            return false;
        }
        let Some(parent) = parent.to_str().filter(|parent| {
            !parent.is_empty() && !parent.contains('\\') && !parent.ends_with('/')
        }) else {
            return true;
        };
        // On Unix a DirEntry basename has no slash. For a valid, already
        // normalized parent, the displayed child starts with parent + '/'.
        // If that prefix is impossible, leave path construction to output
        // rather than doing it for every name considered by the filter.
        entries.iter().any(|skip| {
            skip.strip_prefix(parent)
                .is_some_and(|tail| tail.starts_with('/'))
        })
    }

    fn matches(&self, file_name: &str, relative: Option<&str>) -> bool {
        let probe = || {
            #[cfg(test)]
            TREE_SKIP_PROBES.with(|count| count.set(count.get() + 1));
        };
        match self {
            Self::Small { entries, .. } => entries.iter().any(|skip| {
                probe();
                skip == file_name || relative.is_some_and(|relative| skip == relative)
            }),
            Self::Indexed(entries) => {
                let contains = |key: &str| {
                    probe();
                    entries.contains(key)
                };
                contains(file_name)
                    || relative.is_some_and(|relative| file_name != relative && contains(relative))
            }
        }
    }
}

#[cfg(test)]
mod read_tests {
    use super::*;

    #[test]
    fn tree_keeps_depth_first_order_and_counts_only_visible_entries() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        for name in ["z", "src/deep/log", "src/read", "src/secret", "ignore", "a"] {
            std::fs::write(root.join(name), "").unwrap();
        }
        let skip = ["ignore".to_owned(), "src/secret".to_owned()];
        for (max_entries, max_depth, expected) in [
            (0, 9, ""),
            (4, 1, "a\nsrc/\nsrc/deep/\nsrc/read"),
            (9, 0, "a\nsrc/\nz"),
            (9, 9, "a\nsrc/\nsrc/deep/\nsrc/deep/log\nsrc/read\nz"),
        ] {
            assert_eq!(
                render_workspace_tree(root, max_entries, max_depth, &skip, &|| Ok(())).unwrap(),
                expected
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn tree_preserves_normalized_path_skips_and_lossy_names() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};

        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        std::fs::write(root.join("entry\\keep"), "").unwrap();
        std::fs::write(root.join("entry\\skip"), "").unwrap();
        std::fs::write(root.join(std::ffi::OsStr::from_bytes(b"invalid_\xff")), "").unwrap();
        symlink(root, root.join("link")).unwrap();
        let skip = ["entry/skip".to_owned()];
        assert_eq!(
            render_workspace_tree(root, 2, 3, &skip, &|| Ok(())).unwrap(),
            "entry/keep\ninvalid_�"
        );
        assert_eq!(
            render_workspace_tree(root, 6, 3, &skip, &|| Ok(())).unwrap(),
            "entry/keep\ninvalid_�"
        );
    }

    #[cfg(unix)]
    #[test]
    fn nested_tree_reconstructs_normalized_paths_after_reusing_scratch() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".");
        let nested = root.join("d/alpha\\beta");
        std::fs::create_dir_all(&nested).unwrap();
        for name in ["a", "drop\\me", "я"] {
            std::fs::write(nested.join(name), "").unwrap();
        }
        std::fs::write(nested.join(OsStr::from_bytes(b"bad_\xff")), "").unwrap();
        std::fs::write(root.join("z"), "").unwrap();
        let skip = ["d/alpha/beta/drop/me".into()];
        let expected = "d/\nd/alpha/beta/\nd/alpha/beta/a\nd/alpha/beta/bad_�\nd/alpha/beta/я\nz";
        assert_eq!(
            render_workspace_tree(&root, 7, 2, &skip, &|| Ok(())).unwrap(),
            expected
        );
        assert_eq!(
            render_workspace_tree(&root, 3, 2, &skip, &|| Ok(())).unwrap(),
            "d/\nd/alpha/beta/\nd/alpha/beta/a"
        );
    }

    #[cfg(unix)]
    #[test]
    fn relative_skips_stay_local_and_basename_skips_stay_global() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let invalid_parent = OsStr::from_bytes(b"lossy_\xff");
        for path in ["examples", "examples-next", "nested/alpha\\beta"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
            for name in ["source.rs", "secret.rs", "keep.rs", "back\\slash"] {
                std::fs::write(root.join(path).join(name), "").unwrap();
            }
        }
        std::fs::create_dir(root.join(invalid_parent)).unwrap();
        std::fs::write(root.join(invalid_parent).join("source.rs"), "").unwrap();

        let skips = [
            "examples/source.rs".into(),
            "nested/alpha/beta/source.rs".into(),
            "lossy_�/source.rs".into(),
            "secret.rs".into(),
            "back\\slash".into(),
        ];
        let out = render_workspace_tree(root, 64, 4, &skips, &|| Ok(())).unwrap();
        assert_eq!(
            out,
            "examples/\nexamples/keep.rs\nexamples-next/\nexamples-next/keep.rs\nexamples-next/source.rs\nlossy_�/\nnested/\nnested/alpha/beta/\nnested/alpha/beta/keep.rs"
        );
    }

    #[test]
    fn shared_reader_preserves_distinct_text_decoding_and_raw_cost() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("notes.txt");
        std::fs::write(&file, b"A\xf0\x9f\xa6\x80Z").unwrap();
        for (limit, lossy, prefix) in [
            (0, "", ""),
            (1, "A", "A"),
            (3, "A�", "A"),
            (5, "A🦀", "A🦀"),
            (99, "A🦀Z", "A🦀Z"),
        ] {
            let decoded = read_bounded_workspace_utf8_file(root.path(), &file, limit, &|| Ok(()))
                .unwrap()
                .unwrap();
            let bounded = read_bounded_workspace_utf8_prefix(root.path(), &file, limit, &|| Ok(()))
                .unwrap()
                .unwrap();
            assert_eq!(decoded, lossy);
            assert_eq!(bounded.content, prefix);
            assert_eq!(bounded.bytes_read, limit.min(6));
        }
        std::fs::write(&file, b"A\xffZ").unwrap();
        let decoded = read_bounded_workspace_utf8_file(root.path(), &file, 99, &|| Ok(()))
            .unwrap()
            .unwrap();
        let bounded = read_bounded_workspace_utf8_prefix(root.path(), &file, 99, &|| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(decoded, "A�Z");
        assert_eq!(bounded.content, "A");
        assert_eq!(bounded.bytes_read, 3);
        let missing = root.path().join("missing.txt");
        assert!(
            read_bounded_workspace_utf8_file(root.path(), &missing, 32, &|| Ok(()))
                .unwrap()
                .is_none()
        );
        assert!(
            read_bounded_workspace_utf8_prefix(root.path(), &missing, 32, &|| Ok(()))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn capped_project_instruction_reuses_its_long_utf8_prefix() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("AGENTS.md");
        let text = "a".repeat(125 * 1024);
        let body = format!(
            "{text}🦀
"
        );
        std::fs::write(&file, body.as_bytes()).unwrap();
        let budget = text.len() + 2;
        let result = read_bounded_workspace_utf8_prefix(root.path(), &file, budget, &|| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(result.content, text);
        assert_eq!(result.bytes_read, budget);
        RAW_PREFIX_BUFFER
            .with(|pointer| assert_eq!(result.content.as_ptr() as usize, pointer.get()));
    }

    #[test]
    fn malformed_project_instruction_does_not_keep_a_discarded_long_tail() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("AGENTS.md");
        let mut bytes = vec![b'a'; 125 * 1024];
        bytes[1] = 0xff;
        std::fs::write(&file, &bytes).unwrap();
        let result =
            read_bounded_workspace_utf8_prefix(root.path(), &file, bytes.len(), &|| Ok(()))
                .unwrap()
                .unwrap();
        assert_eq!(result.content, "a");
        assert_eq!(result.bytes_read, bytes.len());
        assert_eq!(result.content.capacity(), 1);
    }
}
