use std::{
    io::Read,
    path::{Component, Path, PathBuf},
};

pub(crate) fn read_bounded_workspace_utf8_file(
    root: &Path,
    path: &Path,
    max_bytes: usize,
) -> anyhow::Result<Option<String>> {
    Ok(
        read_bounded_workspace_bytes(root, path, max_bytes)?.map(|bytes| {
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

/// Reads a valid UTF-8 prefix without exceeding `max_bytes` in either the raw
/// read or the returned string. Project instructions use this because their
/// shared budget is defined in bytes across all ancestor directories.
pub(crate) fn read_bounded_workspace_utf8_prefix(
    root: &Path,
    path: &Path,
    max_bytes: usize,
) -> anyhow::Result<Option<BoundedUtf8Prefix>> {
    let Some(bytes) = read_bounded_workspace_bytes(root, path, max_bytes)? else {
        return Ok(None);
    };
    let bytes_read = bytes.len();
    let content = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let valid = error.utf8_error().valid_up_to();
            std::str::from_utf8(&error.as_bytes()[..valid])?.to_owned()
        }
    };
    Ok(Some(BoundedUtf8Prefix {
        content,
        bytes_read,
    }))
}

/// The two text policies share the same confinement check and raw-byte limit.
fn read_bounded_workspace_bytes(
    root: &Path,
    path: &Path,
    max_bytes: usize,
) -> anyhow::Result<Option<Vec<u8>>> {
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
    let capacity = metadata.len().min(max_bytes as u64).min(8192) as usize;
    let mut bytes = Vec::with_capacity(capacity);
    let mut file = std::fs::File::open(resolved)?;
    file.by_ref()
        .take(max_bytes as u64)
        .read_to_end(&mut bytes)?;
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

pub(crate) fn collect_tree_entries(
    root: &Path,
    current: &Path,
    max_entries: usize,
    max_depth: usize,
    skip_entries: &[String],
    entries: &mut Vec<String>,
) -> anyhow::Result<()> {
    if entries.len() >= max_entries {
        return Ok(());
    }
    let depth = current
        .strip_prefix(root)
        .ok()
        .map(|path| path.components().count())
        .unwrap_or(0);
    if depth > max_depth {
        return Ok(());
    }

    let mut children = match std::fs::read_dir(current) {
        Ok(children) => children.collect::<Result<Vec<_>, _>>()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    children.sort_by_key(|entry| entry.file_name());

    for child in children {
        if entries.len() >= max_entries {
            break;
        }
        let file_name = child.file_name();
        let file_name = file_name.to_string_lossy();
        let path = child.path();
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if should_skip_tree_entry(skip_entries, file_name.as_ref(), &relative) {
            continue;
        }
        let file_type = child.file_type()?;
        if file_type.is_dir() {
            entries.push(format!("{relative}/"));
            collect_tree_entries(root, &path, max_entries, max_depth, skip_entries, entries)?;
        } else if file_type.is_file() {
            entries.push(relative);
        }
    }
    Ok(())
}

fn should_skip_tree_entry(skip_entries: &[String], file_name: &str, relative: &str) -> bool {
    skip_entries
        .iter()
        .any(|skip| skip == file_name || skip == relative)
}

pub(crate) fn truncate_to_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes == 0 {
        return "[truncated]".to_owned();
    }
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[{} bytes truncated by codex_context]",
        &text[..end],
        text.len().saturating_sub(end)
    )
}

#[cfg(test)]
mod read_tests {
    use super::*;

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
            let decoded = read_bounded_workspace_utf8_file(root.path(), &file, limit)
                .unwrap()
                .unwrap();
            let bounded = read_bounded_workspace_utf8_prefix(root.path(), &file, limit)
                .unwrap()
                .unwrap();
            assert_eq!(decoded, lossy);
            assert_eq!(bounded.content, prefix);
            assert_eq!(bounded.bytes_read, limit.min(6));
        }
        std::fs::write(&file, b"A\xffZ").unwrap();
        let decoded = read_bounded_workspace_utf8_file(root.path(), &file, 99)
            .unwrap()
            .unwrap();
        let bounded = read_bounded_workspace_utf8_prefix(root.path(), &file, 99)
            .unwrap()
            .unwrap();
        assert_eq!(decoded, "A�Z");
        assert_eq!(bounded.content, "A");
        assert_eq!(bounded.bytes_read, 3);
        let missing = root.path().join("missing.txt");
        assert!(
            read_bounded_workspace_utf8_file(root.path(), &missing, 32)
                .unwrap()
                .is_none()
        );
        assert!(
            read_bounded_workspace_utf8_prefix(root.path(), &missing, 32)
                .unwrap()
                .is_none()
        );
    }
}
