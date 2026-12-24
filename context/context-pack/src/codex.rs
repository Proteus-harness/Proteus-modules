use super::*;

pub(super) fn git_diff_chunks(
    cwd: &Path,
    config: &CodexContextConfig,
    check_cancelled: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<Vec<ContextChunk>> {
    let mut content = String::new();
    let mut total = 0;
    let limit = config.git_diff_max_bytes;
    for (label, options) in [
        ("Unstaged diff stat:", &["--stat"][..]),
        ("Unstaged diff:", &[][..]),
        ("Staged diff stat:", &["--cached", "--stat"][..]),
        ("Staged diff:", &["--cached"][..]),
    ] {
        // Each Git query can take time on a large worktree. Do not start a
        // new subprocess after Stop while collecting this single context.
        check_cancelled()?;
        let mut args = ["diff", "--no-ext-diff", "--no-textconv", "", ""];
        let end = 3 + options.len();
        args[3..end].copy_from_slice(options);
        if let Some(text) = git::output(cwd, &args[..end], limit)? {
            let separator = if total == 0 { "" } else { "\n\n" };
            for piece in [separator, label, "\n", &text] {
                append_git_diff_prefix(&mut content, &mut total, limit, piece);
            }
        }
    }
    if total == 0 {
        return Ok(Vec::new());
    }

    Ok(vec![chunk(
        "codex_context:git_diff",
        None,
        finish_git_diff(content, total, limit),
        0.9,
        "git_diff",
        "current git diff",
    )])
}

fn append_git_diff_prefix(text: &mut String, total: &mut usize, limit: usize, piece: &str) {
    // Use the full original position so a partial UTF-8 character cannot
    // leave a gap that a later piece would incorrectly fill.
    let end = piece.floor_char_boundary(piece.len().min(limit.saturating_sub(*total)));
    text.push_str(&piece[..end]);
    *total = total.saturating_add(piece.len());
}

fn finish_git_diff(mut text: String, total: usize, limit: usize) -> String {
    if total <= limit {
        return text;
    }
    if limit == 0 {
        return "[truncated]".to_owned();
    }
    let omitted = total - text.len();
    use std::fmt::Write as _;
    write!(text, "\n[{omitted} bytes truncated by codex_context]").expect("writing into a String");
    text
}

pub(super) fn shape_codex_project_instructions(chunk: &mut ContextChunk, root: &Path) {
    let directory = chunk
        .path
        .as_deref()
        .and_then(Path::parent)
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| root.join(parent))
        .unwrap_or_else(|| root.to_path_buf());
    const SUFFIX: &str = "\n</INSTRUCTIONS>";
    const MAX_REUSED_BUFFER_SLACK: usize = 8 * 1024;
    let header = format!(
        "# AGENTS.md instructions for {}\n\n<INSTRUCTIONS>\n",
        directory.display()
    );
    let body_len = chunk.content.trim_end().len();
    let shaped_len = header.len() + body_len + SUFFIX.len();
    if chunk
        .content
        .capacity()
        .checked_sub(shaped_len)
        .is_some_and(|spare| spare <= MAX_REUSED_BUFFER_SLACK)
    {
        // The loader's owned buffer often already fits the wrapper. Shift
        // the body once, without allocating a second copy before admission.
        chunk.content.truncate(body_len);
        chunk.content.insert_str(0, &header);
        chunk.content.push_str(SUFFIX);
    } else {
        // If growth would move the body anyway, copy it only once. Also
        // release over-sized input capacity when trailing content was trimmed.
        let mut shaped = String::with_capacity(shaped_len);
        shaped.push_str(&header);
        shaped.push_str(&chunk.content[..body_len]);
        shaped.push_str(SUFFIX);
        chunk.content = shaped;
    }
    chunk.render_mode = ContextRenderMode::Verbatim;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_diff_keeps_ownership_and_reports_the_original_omitted_bytes() {
        let text = "Ж🦀Z".repeat(1024);
        let pointer = text.as_ptr();
        let len = text.len();
        let retained = finish_git_diff(text, len, len);
        assert_eq!(retained.as_ptr(), pointer);
        let finish = |pieces: &[&str], limit| {
            let mut retained = String::new();
            let mut total = 0;
            for piece in pieces {
                append_git_diff_prefix(&mut retained, &mut total, limit, piece);
            }
            finish_git_diff(retained, total, limit)
        };
        let pieces = ["A", "🦀", "Z"];
        assert_eq!(finish(&pieces, 0), "[truncated]");
        assert_eq!(
            finish(&pieces, 2),
            "A\n[5 bytes truncated by codex_context]"
        );
        assert_eq!(
            finish(&pieces, 5),
            "A🦀\n[1 bytes truncated by codex_context]"
        );
        assert_eq!(finish(&pieces, 6), "A🦀Z");
    }

    #[test]
    fn codex_context_shapes_project_instructions_verbatim() {
        let root = Path::new("/workspace");
        let mut instructions =
            ContextChunk::new("repo_aware:project_instructions", "use cargo fmt\n")
                .with_path(PathBuf::from("services/AGENTS.md"))
                .with_metadata(metadata("project_instructions", "test", Value::Null));
        shape_codex_project_instructions(&mut instructions, root);

        assert_eq!(
            instructions.content,
            "# AGENTS.md instructions for /workspace/services\n\n<INSTRUCTIONS>\nuse cargo fmt\n</INSTRUCTIONS>"
        );
        assert_eq!(instructions.render_mode, ContextRenderMode::Verbatim);
    }

    #[test]
    fn codex_project_instruction_load_and_render_share_one_resolved_root() {
        let workspace = tempfile::tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("resolved root");
        let cwd = root.join("nested");
        std::fs::create_dir(&cwd).expect("nested cwd");
        std::fs::write(root.join("AGENTS.md"), "root rules\n").expect("root instructions");
        std::fs::write(cwd.join("AGENTS.override.md"), "child rules\n")
            .expect("child instructions");
        let mut resolutions = 0;
        let chunks = project_instruction_chunks(
            &cwd,
            ProjectProfile::Codex(&config_or_default(Value::Null).unwrap()),
            |requested_cwd| {
                resolutions += 1;
                assert_eq!(requested_cwd, cwd.as_path());
                Ok(root.clone())
            },
            &|| Ok(()),
        )
        .expect("instructions");

        assert_eq!(resolutions, 1);
        assert_eq!(chunks.len(), 2);
        for (chunk, directory, path, text) in [
            (&chunks[0], &root, "AGENTS.md", "root rules"),
            (&chunks[1], &cwd, "nested/AGENTS.override.md", "child rules"),
        ] {
            assert_eq!(chunk.path.as_deref(), Some(Path::new(path)));
            assert_eq!(
                chunk.content,
                format!(
                    "# AGENTS.md instructions for {}\n\n<INSTRUCTIONS>\n{text}\n</INSTRUCTIONS>",
                    directory.display()
                )
            );
            assert_eq!(chunk.render_mode, ContextRenderMode::Verbatim);
        }
    }

    #[test]
    fn codex_project_instruction_default_budget_is_32_kib() {
        assert_eq!(
            config_or_default::<CodexContextConfig>(Value::Null)
                .unwrap()
                .project_doc_max_bytes,
            32 * 1024
        );
    }

    #[test]
    fn codex_project_instruction_loader_keeps_a_20_kib_agents_file_intact() {
        let dir = tempfile::tempdir().expect("workspace");
        let agents = "a".repeat(20 * 1024);
        std::fs::write(dir.path().join("AGENTS.md"), &agents).expect("agents");

        let chunks = project_instruction_chunks_from_root(
            dir.path(),
            dir.path(),
            ProjectProfile::Codex(&config_or_default(Value::Null).unwrap()),
            &|| Ok(()),
        )
        .expect("chunks");

        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].content, agents);
    }

    #[test]
    fn codex_project_instruction_loader_uses_the_first_nonempty_override() {
        let dir = tempfile::tempdir().expect("workspace");
        std::fs::write(dir.path().join("AGENTS.override.md"), "override rules").expect("override");
        std::fs::write(dir.path().join("AGENTS.md"), "base rules").expect("agents");

        let chunks = project_instruction_chunks_from_root(
            dir.path(),
            dir.path(),
            ProjectProfile::Codex(&config_or_default(Value::Null).unwrap()),
            &|| Ok(()),
        )
        .expect("chunks");

        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0].path.as_deref(),
            Some(Path::new("AGENTS.override.md"))
        );
        assert_eq!(chunks[0].content, "override rules");
    }

    #[test]
    fn codex_project_instruction_loader_shares_budget_from_root_to_cwd() {
        let dir = tempfile::tempdir().expect("workspace");
        let cwd = dir.path().join("nested");
        std::fs::create_dir(&cwd).expect("nested cwd");
        std::fs::write(dir.path().join("AGENTS.md"), "root").expect("root agents");
        std::fs::write(cwd.join("AGENTS.md"), "abcdef").expect("child agents");
        let config = CodexContextConfig {
            project_doc_max_bytes: 7,
            ..config_or_default(Value::Null).unwrap()
        };

        let chunks = project_instruction_chunks_from_root(
            &cwd,
            dir.path(),
            ProjectProfile::Codex(&config),
            &|| Ok(()),
        )
        .expect("chunks");

        assert_eq!(
            chunks
                .iter()
                .map(|chunk| chunk.content.as_str())
                .collect::<Vec<_>>(),
            vec!["root", "abc"]
        );
        assert_eq!(
            chunks
                .iter()
                .map(|chunk| chunk.path.as_deref())
                .collect::<Vec<_>>(),
            vec![
                Some(Path::new("AGENTS.md")),
                Some(Path::new("nested/AGENTS.md"))
            ]
        );
    }

    #[test]
    fn codex_project_instruction_loader_honors_profile_budget_override() {
        let dir = tempfile::tempdir().expect("workspace");
        std::fs::write(dir.path().join("AGENTS.md"), "abcdefgh").expect("agents");
        let config = config_or_default::<CodexContextConfig>(json!({
            "project_doc_max_bytes": 3,
            "project_instruction_files": ["AGENTS.md"],
        }))
        .expect("profile config");

        let chunks = project_instruction_chunks_from_root(
            dir.path(),
            dir.path(),
            ProjectProfile::Codex(&config),
            &|| Ok(()),
        )
        .expect("chunks");

        assert_eq!(chunks[0].content, "abc");
    }

    #[test]
    fn codex_project_instruction_loader_truncates_at_a_utf8_boundary() {
        let dir = tempfile::tempdir().expect("workspace");
        let cwd = dir.path().join("nested");
        std::fs::create_dir(&cwd).expect("nested cwd");
        std::fs::write(dir.path().join("AGENTS.md"), "Привет").expect("agents");
        std::fs::write(cwd.join("AGENTS.md"), "z").expect("child agents");
        let config = CodexContextConfig {
            project_doc_max_bytes: 7,
            ..config_or_default(Value::Null).unwrap()
        };

        let chunks = project_instruction_chunks_from_root(
            &cwd,
            dir.path(),
            ProjectProfile::Codex(&config),
            &|| Ok(()),
        )
        .expect("chunks");

        assert_eq!(chunks[0].content, "При");
        assert_eq!(
            chunks.len(),
            1,
            "partial UTF-8 byte consumes the raw budget"
        );
        assert!(chunks[0].content.len() <= config.project_doc_max_bytes);
    }

    #[test]
    fn codex_wrapping_keeps_a_large_instruction_buffer_with_room_for_the_header() {
        let text = "команда 🦀 ".repeat(8_192);
        let mut content = String::with_capacity(text.len() + 1_024);
        content.push_str(&text);
        content.push_str("\n \t");
        let original = content.as_ptr();
        let mut chunk = ContextChunk::new("project-instructions", content)
            .with_path(PathBuf::from("nested/AGENTS.md"));
        let root = Path::new("/work");
        shape_codex_project_instructions(&mut chunk, root);
        let prefix = format!(
            "# AGENTS.md instructions for {}\n\n<INSTRUCTIONS>\n",
            root.join("nested").display()
        );
        assert_eq!(
            chunk.content.len(),
            prefix.len() + text.trim_end().len() + "\n</INSTRUCTIONS>".len()
        );
        assert!(chunk.content.starts_with(&prefix));
        assert!(chunk.content.ends_with("\n</INSTRUCTIONS>"));
        assert_eq!(
            &chunk.content[prefix.len()..chunk.content.len() - "\n</INSTRUCTIONS>".len()],
            text.trim_end()
        );
        assert_eq!(chunk.render_mode, ContextRenderMode::Verbatim);
        assert_eq!(chunk.content.as_ptr(), original);
    }

    #[test]
    fn codex_instruction_loader_returns_the_buffer_of_a_capped_large_file() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let body = "a".repeat(125 * 1024);
        std::fs::write(root.join("AGENTS.md"), format!("{body}🦀\n")).unwrap();
        let cfg = CodexContextConfig {
            project_doc_max_bytes: body.len() + 2,
            ..config_or_default(Value::Null).unwrap()
        };
        let chunks = project_instruction_chunks(
            &root,
            ProjectProfile::Codex(&cfg),
            |_| Ok(root.clone()),
            &|| Ok(()),
        )
        .unwrap();
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].content.contains(&body));
        assert!(!chunks[0].content.contains('🦀'));
        workspace_files::RAW_PREFIX_BUFFER.with(|pointer| {
            assert_eq!(chunks[0].content.as_ptr() as usize, pointer.get());
        });
    }
}
