use std::{
    borrow::Cow,
    collections::{BTreeMap, btree_map::Entry},
    env, fs,
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

use proteus_contracts::domain::SkillRuntimeSettings;
use serde::Deserialize;

const MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;
const REUSE_BODY_BYTES: usize = 8 * 1024;
const MAX_SKILLS: usize = 128;
const MAX_DESCRIPTION_CHARACTERS: usize = 1024;

#[derive(Clone, Copy)]
pub(crate) enum BodyMode<'a> {
    Omit,
    Selected(&'a str),
    #[cfg(test)]
    Include,
}

impl BodyMode<'_> {
    fn for_package(self, package_id: &str) -> Self {
        match self {
            Self::Selected(id) => id
                .strip_prefix(package_id)
                .and_then(|suffix| suffix.strip_prefix(':'))
                .map_or(Self::Omit, Self::Selected),
            mode => mode,
        }
    }

    fn includes(self, name: &str) -> bool {
        match self {
            Self::Omit => false,
            Self::Selected(selected) => selected == name,
            #[cfg(test)]
            Self::Include => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SkillSource {
    User,
    Project,
    Plugin,
}

impl SkillSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Plugin => "plugin",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SkillDocument {
    pub(crate) id: String,
    pub(crate) enabled: bool,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) body: String,
    pub(crate) path: PathBuf,
    pub(crate) source: SkillSource,
}

#[derive(Debug, Deserialize)]
struct SkillFrontmatter {
    name: String,
    description: String,
    #[serde(rename = "license")]
    _license: Option<String>,
    compatibility: Option<String>,
    #[serde(rename = "metadata")]
    _metadata: Option<BTreeMap<String, String>>,
    #[serde(rename = "allowed-tools")]
    _allowed_tools: Option<String>,
}

pub(crate) fn discover_skills(
    cwd: &Path,
    settings: &SkillRuntimeSettings,
    body_mode: BodyMode<'_>,
) -> Result<(Vec<SkillDocument>, Vec<String>), String> {
    let project_root = workspace_root(cwd).join(".proteus/skills");
    let user_root = user_skills_root();
    let mut skills = discover_from_roots(user_root.as_deref(), &project_root, body_mode)?;
    let mut warnings = Vec::new();
    let mut bytes = Vec::new();
    for package in &settings.packages {
        let body_mode = body_mode.for_package(&package.id);
        let root = package.root.join("skills");
        let entries = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                warnings.push(plugin_warning(
                    &package.id,
                    format_args!("{}: {error}", root.display()),
                ));
                continue;
            }
        };
        for entry in entries {
            let result = (|| {
                let entry = entry.map_err(|error| error.to_string())?;
                if !could_be_skill_directory(&entry) {
                    return Ok(None);
                }
                let directory = entry.path();
                let path = directory.join("SKILL.md");
                if !directory.is_dir() {
                    return Ok(None);
                }
                let Some(size_hint) = skill_file_size(&path) else {
                    return Ok(None);
                };
                let path = path.canonicalize().map_err(|error| error.to_string())?;
                if !path.starts_with(&package.root) {
                    return Err(format!(
                        "plugin skill escapes package root: {}",
                        path.display()
                    ));
                }
                let name = directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| "skill directory name is not UTF-8".to_string())?;
                let mut skill = parse_skill_file(
                    path,
                    name,
                    SkillSource::Plugin,
                    body_mode,
                    size_hint,
                    &mut bytes,
                )?;
                skill.id = format!("{}:{}", package.id, skill.name);
                skill.enabled = package.enabled;
                Ok(Some(skill))
            })();
            match result {
                Ok(Some(skill)) => {
                    // Plugin skills only append to this catalog. Once a valid
                    // entry would exceed the cap, later files cannot change
                    // the error or make the accumulated warnings observable.
                    if skills.len() == MAX_SKILLS {
                        return Err(format!("skill discovery exceeds {MAX_SKILLS} skills"));
                    }
                    skills.push(skill);
                }
                Ok(None) => {}
                Err(error) => warnings.push(plugin_warning(&package.id, format_args!("{error}"))),
            }
        }
    }
    for skill in &mut skills {
        skill.enabled &= !settings.disabled.contains(&skill.id);
    }
    skills.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((skills, warnings))
}

fn plugin_warning(package_id: &str, detail: std::fmt::Arguments<'_>) -> String {
    format!("plugin {package_id:?}: {detail}")
}

fn user_skills_root() -> Option<PathBuf> {
    env::var_os("PROTEUS_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".proteus")))
        .map(|root| root.join("skills"))
}

fn workspace_root(cwd: &Path) -> PathBuf {
    cwd.ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .unwrap_or(cwd)
        .to_path_buf()
}

pub(crate) fn discover_from_roots(
    user_root: Option<&Path>,
    project_root: &Path,
    body_mode: BodyMode<'_>,
) -> Result<Vec<SkillDocument>, String> {
    let mut skills = BTreeMap::new();
    let mut bytes = Vec::new();
    if let Some(root) = user_root {
        insert_root(&mut skills, root, SkillSource::User, body_mode, &mut bytes)?;
    }
    insert_root(
        &mut skills,
        project_root,
        SkillSource::Project,
        body_mode,
        &mut bytes,
    )?;
    if skills.len() > MAX_SKILLS {
        return Err(format!(
            "skill discovery found {} skills; maximum is {MAX_SKILLS}",
            skills.len()
        ));
    }
    Ok(skills.into_values().collect())
}

fn could_be_skill_directory(entry: &fs::DirEntry) -> bool {
    // A known non-directory cannot contain SKILL.md. Preserve links and
    // unknown types for the existing is_dir and canonical-path checks.
    !entry
        .file_type()
        .is_ok_and(|kind| !kind.is_dir() && !kind.is_symlink())
}

fn ordered_candidate_names(entries: fs::ReadDir) -> io::Result<Vec<PathBuf>> {
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry?;
        if could_be_skill_directory(&entry) {
            candidates.push(PathBuf::from(entry.file_name()));
        }
    }
    candidates.sort();
    Ok(candidates)
}

fn insert_root(
    skills: &mut BTreeMap<String, SkillDocument>,
    root: &Path,
    source: SkillSource,
    body_mode: BodyMode<'_>,
    bytes: &mut Vec<u8>,
) -> Result<(), String> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "failed to read {} skills root {}: {error}",
                source.as_str(),
                root.display()
            ));
        }
    };
    let canonical_root = root
        .canonicalize()
        .map_err(|error| format!("failed to resolve skills root {}: {error}", root.display()))?;
    let candidates = ordered_candidate_names(entries).map_err(|error| {
        format!(
            "failed to enumerate skills root {}: {error}",
            root.display()
        )
    })?;

    let mut directory = PathBuf::new();
    for name in candidates {
        directory.clear();
        directory.push(root);
        directory.push(name);
        if !directory.is_dir() {
            continue;
        }
        let path = directory.join("SKILL.md");
        let Some(size_hint) = skill_file_size(&path) else {
            continue;
        };
        let canonical_path = path
            .canonicalize()
            .map_err(|error| format!("failed to resolve {}: {error}", path.display()))?;
        if !canonical_path.starts_with(&canonical_root) {
            return Err(format!(
                "skill file escapes its {} root: {}",
                source.as_str(),
                path.display()
            ));
        }
        let directory_name = directory
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("skill directory name is not UTF-8: {}", directory.display()))?;
        let document = parse_skill_file(
            canonical_path,
            directory_name,
            source,
            body_mode,
            size_hint,
            bytes,
        )?;
        // Each source is scanned once, user before project. The selected
        // document already records both the root identity and duplicate path.
        match skills.entry(document.name.clone()) {
            Entry::Occupied(entry) if entry.get().source == source => {
                return Err(format!(
                    "duplicate skill name '{}' in {} and {}",
                    document.name,
                    entry.get().path.display(),
                    document.path.display()
                ));
            }
            Entry::Occupied(mut entry) => {
                entry.insert(document);
            }
            Entry::Vacant(entry) => {
                entry.insert(document);
            }
        }
    }
    Ok(())
}

fn skill_file_size(path: &Path) -> Option<u64> {
    // This replaces the same metadata lookup as Path::is_file(); a stale
    // size only affects the reservation, never the read or its validation.
    let metadata = path.metadata().ok()?;
    metadata.is_file().then_some(metadata.len())
}

fn parse_skill_file(
    path: PathBuf,
    directory_name: &str,
    source: SkillSource,
    body_mode: BodyMode<'_>,
    size_hint: u64,
    bytes: &mut Vec<u8>,
) -> Result<SkillDocument, String> {
    let mut file = fs::File::open(&path)
        .map_err(|error| format!("failed to open {}: {error}", path.display()))?;
    if bytes.capacity() > MAX_SKILL_FILE_BYTES as usize {
        *bytes = Vec::new();
    }
    bytes.clear();
    let mut limited = file.by_ref().take(MAX_SKILL_FILE_BYTES + 1);
    // A successful document's name must equal its directory name. Only
    // that selected document needs to retain the instruction body.
    let keep_body = body_mode.includes(directory_name);
    let (bytes_read, tail_utf8) = if keep_body {
        if size_hint >= REUSE_BODY_BYTES as u64 {
            // Include the overflow probe; an exact-cap file doesn't need
            // a geometric allocation just to detect EOF.
            bytes.reserve_exact(size_hint.min(MAX_SKILL_FILE_BYTES) as usize + 1);
        }
        limited.read_to_end(bytes).map(|count| (count, true))
    } else {
        read_skill_metadata(BufReader::new(limited), bytes)
    }
    .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    if bytes_read as u64 > MAX_SKILL_FILE_BYTES {
        return Err(format!(
            "skill file exceeds {MAX_SKILL_FILE_BYTES} bytes: {}",
            path.display()
        ));
    }
    let invalid_utf8 = || format!("skill file is not UTF-8: {}", path.display());
    if !tail_utf8 {
        return Err(invalid_utf8());
    }
    // A large selected skill can keep the bytes already read. Catalog and
    // small selections continue to reuse their caller's compact scratch buffer.
    let content = if keep_body && bytes.len() >= REUSE_BODY_BYTES {
        Cow::Owned(String::from_utf8(std::mem::take(bytes)).map_err(|error| {
            *bytes = error.into_bytes();
            invalid_utf8()
        })?)
    } else {
        Cow::Borrowed(std::str::from_utf8(bytes).map_err(|_| invalid_utf8())?)
    };
    let (yaml, body) = split_frontmatter(&content)
        .map_err(|error| format!("invalid {}: {error}", path.display()))?;
    let frontmatter: SkillFrontmatter = serde_yaml::from_str(yaml)
        .map_err(|error| format!("invalid YAML frontmatter in {}: {error}", path.display()))?;
    validate_name(&frontmatter.name)?;
    if frontmatter
        .compatibility
        .as_ref()
        .is_some_and(|value| value.is_empty() || value.chars().nth(500).is_some())
    {
        return Err("invalid skill compatibility field".into());
    }
    if frontmatter.name != directory_name {
        return Err(format!(
            "skill name '{}' must match directory '{}': {}",
            frontmatter.name,
            directory_name,
            path.display()
        ));
    }
    let description = frontmatter.description.trim();
    if description.is_empty() {
        return Err(format!(
            "skill description must not be empty: {}",
            path.display()
        ));
    }
    if description
        .chars()
        .nth(MAX_DESCRIPTION_CHARACTERS)
        .is_some()
    {
        return Err(format!(
            "skill description exceeds {MAX_DESCRIPTION_CHARACTERS} characters: {}",
            path.display()
        ));
    }
    let body = if keep_body {
        let left = body.trim_start();
        let start = content.len() - left.len();
        let end = start + left.trim_end().len();
        match content {
            Cow::Owned(mut text) if end - start >= text.len() / 2 => {
                text.truncate(end);
                text.drain(..start);
                text.shrink_to_fit();
                text
            }
            // A large header or padding must not pin a mostly empty buffer.
            content => content[start..end].to_owned(),
        }
    } else {
        String::new()
    };
    Ok(SkillDocument {
        id: frontmatter.name.clone(),
        enabled: true,
        name: frontmatter.name,
        description: if description.len() == frontmatter.description.len() {
            frontmatter.description
        } else {
            description.to_owned()
        },
        body,
        path,
        source,
    })
}

/// Keep the header but validate the whole file, including an omitted body.
fn read_skill_metadata(
    mut reader: impl BufRead,
    header: &mut Vec<u8>,
) -> io::Result<(usize, bool)> {
    reader.read_until(b'\n', header)?;
    if header.as_slice() != b"---\n" && header.as_slice() != b"---\r\n" {
        // Let the shared parser diagnose malformed frontmatter after the
        // original whole-file size and UTF-8 checks.
        reader.read_to_end(header)?;
        return Ok((header.len(), true));
    }
    loop {
        let start = header.len();
        if reader.read_until(b'\n', header)? == 0 {
            // Preserve the legacy closing-marker-at-EOF fallback.
            return Ok((header.len(), true));
        }
        if closes_frontmatter(&header[start..]) {
            let (tail_len, tail_utf8) = read_utf8_tail(reader)?;
            return Ok((header.len() + tail_len, tail_utf8));
        }
    }
}

fn closes_frontmatter(line: &[u8]) -> bool {
    let end = line
        .iter()
        .rposition(|byte| !matches!(byte, b'\r' | b'\n'))
        .map_or(0, |index| index + 1);
    &line[..end] == b"---"
}

fn read_utf8_tail(mut reader: impl Read) -> io::Result<(usize, bool)> {
    let mut buffer = [0; 8192 + 3];
    let mut carry = 0;
    let mut count = 0;
    let mut valid = true;
    loop {
        let read = match reader.read(&mut buffer[carry..]) {
            Ok(0) => return Ok((count, valid && carry == 0)),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        count += read;
        // Keep reading even past invalid UTF-8, so overflow/I/O errors
        // still take precedence over the UTF-8 diagnostic.
        if !valid {
            continue;
        }
        let end = carry + read;
        carry = 0;
        if let Err(error) = std::str::from_utf8(&buffer[..end]) {
            if error.error_len().is_some() {
                valid = false;
            } else {
                let start = error.valid_up_to();
                buffer.copy_within(start..end, 0);
                carry = end - start;
            }
        }
    }
}

fn split_frontmatter(content: &str) -> Result<(&str, &str), &'static str> {
    let opening_len = if content.starts_with("---\n") {
        4
    } else if content.starts_with("---\r\n") {
        5
    } else {
        return Err("missing opening YAML frontmatter marker");
    };
    let remainder = &content[opening_len..];
    let mut offset = opening_len;
    for line in remainder.split_inclusive('\n') {
        if closes_frontmatter(line.as_bytes()) {
            let yaml = &content[opening_len..offset];
            let body = &content[offset + line.len()..];
            return Ok((yaml, body));
        }
        offset += line.len();
    }
    if remainder.ends_with("---") {
        return Ok((&content[opening_len..content.len() - 3], ""));
    }
    Err("missing closing YAML frontmatter marker")
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 || name.contains("--") {
        return Err("skill name must contain 1..=64 ASCII characters".to_owned());
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return Err(format!(
            "invalid skill name '{name}': first and last characters must be alphanumeric"
        ));
    }
    if !bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
    {
        return Err(format!(
            "invalid skill name '{name}': use lowercase ASCII letters, digits, and hyphens"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(root: &Path, name: &str, description: &str, body: &str) {
        let directory = root.join(name);
        fs::create_dir_all(&directory).expect("skill directory");
        fs::write(
            directory.join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: {description}\nallowed-tools: Read\n---\n\n{body}\n"
            ),
        )
        .expect("skill file");
    }

    #[test]
    fn skill_roots_sort_only_possible_directories() {
        let root = tempfile::tempdir().unwrap();
        for name in ["zeta", "alpha"] {
            fs::create_dir(root.path().join(name)).unwrap();
        }
        for index in 0..128 {
            fs::File::create(root.path().join(format!("extra-{index}.txt"))).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("alpha", root.path().join("alias")).unwrap();

        let names = ordered_candidate_names(fs::read_dir(root.path()).unwrap()).unwrap();
        let mut expected = vec![PathBuf::from("alpha"), PathBuf::from("zeta")];
        #[cfg(unix)]
        expected.insert(0, PathBuf::from("alias"));
        assert_eq!(names, expected);
    }

    #[test]
    fn project_skill_overrides_user_skill_by_name() {
        let user = tempfile::tempdir().expect("user root");
        let project = tempfile::tempdir().expect("project root");
        write_skill(user.path(), "review", "user review", "user body");
        write_skill(project.path(), "review", "project review", "project body");
        write_skill(user.path(), "testing", "testing help", "testing body");

        let skills = discover_from_roots(Some(user.path()), project.path(), BodyMode::Include)
            .expect("skills");

        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].name, "review");
        assert_eq!(skills[0].body, "project body");
        assert_eq!(skills[0].source, SkillSource::Project);
        assert_eq!(skills[1].name, "testing");
    }

    #[test]
    fn skill_frontmatter_accepts_compatible_extra_fields() {
        let root = tempfile::tempdir().expect("root");
        write_skill(
            root.path(),
            "rust-check",
            "Run Rust checks",
            "Use cargo test.",
        );

        let skills = discover_from_roots(None, root.path(), BodyMode::Include).expect("skills");

        assert_eq!(skills[0].description, "Run Rust checks");
        assert_eq!(skills[0].body, "Use cargo test.");
    }

    #[test]
    fn skill_name_must_match_directory() {
        let root = tempfile::tempdir().expect("root");
        let directory = root.path().join("wrong-directory");
        fs::create_dir_all(&directory).expect("directory");
        fs::write(
            directory.join("SKILL.md"),
            "---\nname: actual-name\ndescription: Test\n---\nBody\n",
        )
        .expect("skill");

        let error = discover_from_roots(None, root.path(), BodyMode::Include)
            .expect_err("mismatch must fail");

        assert!(error.contains("must match directory"), "{error}");
    }

    #[test]
    fn metadata_discovery_preserves_precedence_order_and_freshness_without_bodies() {
        let user = tempfile::tempdir().expect("user root");
        let project = tempfile::tempdir().expect("project root");
        write_skill(user.path(), "review", "user review", "user body");
        write_skill(user.path(), "testing", "testing help", "testing body");
        write_skill(
            project.path(),
            "review",
            "project review",
            "\u{2003} Review. \u{2003}",
        );

        let mut full = discover_from_roots(Some(user.path()), project.path(), BodyMode::Include)
            .expect("full skills");
        let metadata = discover_from_roots(Some(user.path()), project.path(), BodyMode::Omit)
            .expect("metadata skills");
        assert_eq!(full[0].body, "Review.");
        assert_eq!(full[0].source, SkillSource::Project);
        assert_eq!(full[1].name, "testing");
        for skill in &mut full {
            skill.body.clear();
        }
        assert_eq!(metadata, full);

        write_skill(project.path(), "review", "changed review", "changed body");
        let changed = discover_from_roots(Some(user.path()), project.path(), BodyMode::Omit)
            .expect("fresh metadata");
        assert_eq!(changed[0].description, "changed review");
        assert!(changed[0].body.is_empty());
        let loaded = discover_from_roots(Some(user.path()), project.path(), BodyMode::Include)
            .expect("fresh bodies");
        assert_eq!(loaded[0].body, "changed body");
    }

    #[test]
    fn selected_body_mode_keeps_project_override_without_retaining_other_bodies() {
        let user = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_skill(user.path(), "review", "user review", "user body");
        write_skill(
            project.path(),
            "review",
            "project review",
            "\u{2003}Пример🙂 \n",
        );
        write_skill(
            project.path(),
            "testing",
            "test",
            &"another body ".repeat(4096),
        );

        let mut expected =
            discover_from_roots(Some(user.path()), project.path(), BodyMode::Include).unwrap();
        assert_eq!(expected[0].body, "Пример🙂");
        expected[1].body.clear();
        let selected = discover_from_roots(
            Some(user.path()),
            project.path(),
            BodyMode::Selected("review"),
        )
        .unwrap();
        assert_eq!(selected, expected);

        let invalid = project.path().join("testing/SKILL.md");
        fs::write(invalid, b"---\nname: testing\ndescription: test\n---\n\xff").unwrap();
        let expected =
            discover_from_roots(Some(user.path()), project.path(), BodyMode::Include).unwrap_err();
        let actual = discover_from_roots(
            Some(user.path()),
            project.path(),
            BodyMode::Selected("review"),
        )
        .unwrap_err();
        assert!(actual.contains("not UTF-8"));
        assert_eq!(actual, expected);
    }

    #[test]
    fn catalog_keeps_only_frontmatter_scratch_for_a_large_valid_body() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("SKILL.md");
        let header = "---\r\nname: review\r\ndescription: Review\r\n---\r\r\n";
        let body = format!("  {} after 🦀\r\n", "🙂".repeat(50_000));
        fs::write(&path, format!("{header}{body}")).unwrap();
        let mut scratch = Vec::new();
        let catalog = parse_skill_file(
            path.clone(),
            "review",
            SkillSource::Project,
            BodyMode::Omit,
            0,
            &mut scratch,
        )
        .unwrap();
        let metadata_capacity = scratch.capacity();
        assert!(catalog.body.is_empty());
        let mut selected = parse_skill_file(
            path,
            "review",
            SkillSource::Project,
            BodyMode::Selected("review"),
            0,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(selected.body, body.trim());
        selected.body.clear();
        assert_eq!(catalog, selected);
        println!(
            "unselected long skill body: catalog retained scratch capacity {metadata_capacity} bytes"
        );
        assert!(
            metadata_capacity <= 1024,
            "catalog scratch grew with a body it does not retain"
        );
    }
    #[test]
    fn selected_large_body_reuses_the_owned_input_without_retaining_scan_scratch() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("SKILL.md");
        let header = "---\r\nname: review\r\ndescription: Review\r\n---\r\n";
        let mut scratch = Vec::new();
        for body in [
            format!("\t\u{2003}{}\u{3000}\r\n", "Пример 🦀\n".repeat(11_000)),
            format!("{}Пример\r\n", "\u{3000}".repeat(8192)),
            "\u{3000}".repeat(8192),
        ] {
            fs::write(&path, format!("{header}{body}")).unwrap();
            let skill = parse_skill_file(
                path.clone(),
                "review",
                SkillSource::Plugin,
                BodyMode::Selected("review"),
                (header.len() + body.len()) as u64,
                &mut scratch,
            )
            .unwrap();
            assert_eq!(skill.body, body.trim());
            assert_eq!(skill.body.capacity(), body.trim().len());
            assert_eq!(scratch.capacity(), 0);
        }
    }

    #[test]
    fn selected_file_size_is_only_a_reservation_hint_at_the_byte_cap() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("SKILL.md");
        let header = b"---\nname: review\ndescription: Review\n---\n";
        let mut file = header.to_vec();
        file.resize(MAX_SKILL_FILE_BYTES as usize, b'a');
        let mut scratch = Vec::new();
        let mut load = |hint| {
            parse_skill_file(
                path.clone(),
                "review",
                SkillSource::Project,
                BodyMode::Selected("review"),
                hint,
                &mut scratch,
            )
        };
        fs::write(&path, &file).unwrap();
        for hint in [0, 10 * 1024, MAX_SKILL_FILE_BYTES, u64::MAX] {
            let skill = load(hint).unwrap();
            assert_eq!(skill.body.as_bytes(), &file[header.len()..]);
        }
        file.push(0xff);
        fs::write(&path, &file).unwrap();
        for hint in [0, MAX_SKILL_FILE_BYTES, u64::MAX] {
            assert!(load(hint).unwrap_err().contains("skill file exceeds"));
        }
        file.pop();
        file[header.len()] = 0xff;
        fs::write(&path, &file).unwrap();
        assert!(
            load(MAX_SKILL_FILE_BYTES)
                .unwrap_err()
                .contains("not UTF-8")
        );
    }

    #[test]
    fn body_validator_carries_scalars_and_keeps_counting_after_invalid_utf8() {
        struct Chunks<'a> {
            left: &'a [u8],
            size: usize,
        }
        impl Read for Chunks<'_> {
            fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
                let count = self.left.len().min(self.size).min(to.len());
                to[..count].copy_from_slice(&self.left[..count]);
                self.left = &self.left[count..];
                Ok(count)
            }
        }
        for input in [
            "heading	Пример 🦀 é
"
            .as_bytes(),
            "🦀
"
            .as_bytes(),
            &b"invalid\xff still counts"[..],
            &b"incomplete \xf0\x9f"[..],
            &b"\xc3invalid sequence"[..],
            &b""[..],
        ] {
            for size in 1..=12 {
                let result = read_utf8_tail(Chunks { left: input, size }).unwrap();
                assert_eq!(result, (input.len(), std::str::from_utf8(input).is_ok()));
            }
        }
    }

    #[test]
    fn metadata_mode_preserves_full_file_validation_errors() {
        let root = tempfile::tempdir().expect("root");
        let path = root.path().join("SKILL.md");
        let valid_header = "---\nname: review\ndescription: Review\n---\n";
        let mut invalid_utf8 = valid_header.as_bytes().to_vec();
        invalid_utf8.push(0xff);
        let mut oversized = valid_header.as_bytes().to_vec();
        oversized.resize(MAX_SKILL_FILE_BYTES as usize + 1, b'x');
        let mut oversized_and_invalid = oversized.clone();
        oversized_and_invalid[valid_header.len()] = 0xff;
        let cases = [
            (oversized_and_invalid, "exceeds"),
            (invalid_utf8, "not UTF-8"),
            (oversized, "exceeds"),
            (b"---\nname: [\n---\nBody".to_vec(), "invalid YAML"),
            (b"---\nname: review\n".to_vec(), "missing closing"),
            (
                b"---\nname: other\ndescription: Review\n---\nBody".to_vec(),
                "must match directory",
            ),
            (
                b"---\nname: review\ndescription: ''\n---\nBody".to_vec(),
                "must not be empty",
            ),
        ];
        let mut scratch = Vec::new();
        for (bytes, expected) in cases {
            fs::write(&path, bytes).expect("skill bytes");
            let full = parse_skill_file(
                path.clone(),
                "review",
                SkillSource::Project,
                BodyMode::Include,
                0,
                &mut scratch,
            )
            .expect_err("full mode rejects invalid file");
            let metadata = parse_skill_file(
                path.clone(),
                "review",
                SkillSource::Project,
                BodyMode::Omit,
                0,
                &mut scratch,
            )
            .expect_err("metadata mode rejects invalid file");
            assert!(full.contains(expected), "{full}");
            assert_eq!(metadata, full);

            fs::write(&path, format!("{valid_header}\nПример 🌍\n")).expect("short skill");
            let next = parse_skill_file(
                path.clone(),
                "review",
                SkillSource::Project,
                BodyMode::Selected("review"),
                0,
                &mut scratch,
            )
            .expect("short selected skill after rejected input");
            assert_eq!(next.body, "Пример 🌍");
            assert!(scratch.capacity() <= MAX_SKILL_FILE_BYTES as usize);
        }
    }

    #[cfg(unix)]
    #[test]
    fn metadata_mode_keeps_root_containment_checks() {
        let root = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside root");
        write_skill(outside.path(), "review", "outside review", "outside body");
        std::os::unix::fs::symlink(outside.path().join("review"), root.path().join("review"))
            .expect("skill symlink");

        let full = discover_from_roots(None, root.path(), BodyMode::Include)
            .expect_err("full mode rejects escape");
        let metadata = discover_from_roots(None, root.path(), BodyMode::Omit)
            .expect_err("metadata mode rejects escape");

        assert!(full.contains("escapes its project root"), "{full}");
        assert_eq!(metadata, full);
    }
}
