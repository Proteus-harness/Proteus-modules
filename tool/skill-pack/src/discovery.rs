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

// User/project rows only append or override an existing key. Once the
// catalog exceeds its cap it cannot succeed, but later rows must still be
// validated for duplicate/override diagnostics and the exact final count.
enum CatalogDraft {
    Full(BTreeMap<String, SkillDocument>),
    OverLimit(BTreeMap<String, SkillIdentity>),
}
struct SkillIdentity {
    path: PathBuf,
    source: SkillSource,
}
impl CatalogDraft {
    fn insert(&mut self, document: SkillDocument) -> Result<(), String> {
        fn duplicate(name: &str, old: &Path, new: &Path) -> String {
            format!(
                "duplicate skill name '{}' in {} and {}",
                name,
                old.display(),
                new.display()
            )
        }
        match self {
            Self::Full(skills) => {
                match skills.entry(document.name.clone()) {
                    Entry::Occupied(entry) if entry.get().source == document.source => {
                        return Err(duplicate(&document.name, &entry.get().path, &document.path));
                    }
                    Entry::Occupied(mut entry) => {
                        entry.insert(document);
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(document);
                    }
                }
                if skills.len() > MAX_SKILLS {
                    *self = Self::OverLimit(
                        std::mem::take(skills)
                            .into_iter()
                            .map(|(name, doc)| {
                                (
                                    name,
                                    SkillIdentity {
                                        path: doc.path,
                                        source: doc.source,
                                    },
                                )
                            })
                            .collect(),
                    );
                }
            }
            Self::OverLimit(identities) => {
                let SkillDocument {
                    name, path, source, ..
                } = document;
                match identities.entry(name) {
                    Entry::Occupied(entry) if entry.get().source == source => {
                        return Err(duplicate(entry.key(), &entry.get().path, &path));
                    }
                    Entry::Occupied(mut entry) => {
                        entry.insert(SkillIdentity { path, source });
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(SkillIdentity { path, source });
                    }
                }
            }
        }
        Ok(())
    }
    fn finish(self) -> Result<Vec<SkillDocument>, String> {
        match self {
            Self::Full(skills) => Ok(skills.into_values().collect()),
            Self::OverLimit(identities) => Err(format!(
                "skill discovery found {} skills; maximum is {MAX_SKILLS}",
                identities.len()
            )),
        }
    }
}

#[derive(Debug, Deserialize)]
struct SkillFrontmatter {
    name: String,
    description: String,
    #[serde(rename = "license")]
    _license: Option<String>,
    compatibility: Option<String>,
    #[serde(rename = "metadata")]
    _metadata: Option<ValidatedSkillMetadata>,
    #[serde(rename = "allowed-tools")]
    _allowed_tools: Option<String>,
}

/// Optional metadata is currently schema-validated, not consumed. Validate
/// the same String keys and values as BTreeMap without retaining sorted nodes.
#[derive(Debug)]
struct ValidatedSkillMetadata;

impl<'de> Deserialize<'de> for ValidatedSkillMetadata {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MetadataVisitor;

        impl<'de> serde::de::Visitor<'de> for MetadataVisitor {
            type Value = ValidatedSkillMetadata;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a map")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                // Reuse one validated key and value buffer instead of
                // retaining all pairs or building a sorted map.
                struct StringSeed<'a>(&'a mut String);
                impl<'de> serde::de::DeserializeSeed<'de> for StringSeed<'_> {
                    type Value = ();
                    fn deserialize<D: serde::Deserializer<'de>>(
                        self,
                        deserializer: D,
                    ) -> Result<(), D::Error> {
                        String::deserialize_in_place(deserializer, self.0)
                    }
                }
                let mut key = String::new();
                let mut value = String::new();
                while map
                    .next_entry_seed(StringSeed(&mut key), StringSeed(&mut value))?
                    .is_some()
                {}
                Ok(ValidatedSkillMetadata)
            }
        }

        deserializer.deserialize_map(MetadataVisitor)
    }
}

// A directory can be very large even when none of its entries is a skill.
// Keep cancellation checks on enumeration as well as the actual file reads.
const ENUMERATE_CANCEL_INTERVAL: usize = 128;
// Each skill read is already bounded to 256 KiB. Amortize the local
// cancellation probe over at most four candidate files.
const SKILL_CANCEL_INTERVAL: usize = 4;
type StopCheck<'a> = dyn FnMut() -> Result<(), String> + 'a;

pub(crate) fn discover_skills(
    cwd: &Path,
    settings: &SkillRuntimeSettings,
    body_mode: BodyMode<'_>,
    mut warnings: Option<&mut Vec<String>>,
    check_stop: &mut StopCheck<'_>,
) -> Result<Vec<SkillDocument>, String> {
    // The catalog supplies a warning sink. Other consumers still validate
    // every entry but never retain diagnostics they cannot return.
    let project_root = workspace_root(cwd).join(".proteus/skills");
    let user_root = user_skills_root();
    let mut skills =
        discover_from_roots_checked(user_root.as_deref(), &project_root, body_mode, check_stop)?;
    let mut bytes = Vec::new();
    for package in &settings.packages {
        check_stop()?;
        let body_mode = body_mode.for_package(&package.id);
        let root = package.root.join("skills");
        let entries = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                if let Some(warnings) = warnings.as_mut() {
                    warnings.push(plugin_warning(
                        &package.id,
                        format_args!("{}: {error}", root.display()),
                    ));
                }
                continue;
            }
        };
        for (index, entry) in entries.enumerate() {
            if index % SKILL_CANCEL_INTERVAL == 0 {
                check_stop()?;
            }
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
                Err(error) => {
                    if let Some(warnings) = warnings.as_mut() {
                        warnings.push(plugin_warning(&package.id, format_args!("{error}")));
                    }
                }
            }
        }
    }
    for skill in &mut skills {
        skill.enabled &= !settings.disabled.contains(&skill.id);
    }
    skills.sort_by(|a, b| a.id.cmp(&b.id));
    check_stop()?;
    Ok(skills)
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

#[cfg(test)]
pub(crate) fn discover_from_roots(
    user_root: Option<&Path>,
    project_root: &Path,
    body_mode: BodyMode<'_>,
) -> Result<Vec<SkillDocument>, String> {
    discover_from_roots_checked(user_root, project_root, body_mode, &mut || Ok(()))
}

fn discover_from_roots_checked(
    user_root: Option<&Path>,
    project_root: &Path,
    body_mode: BodyMode<'_>,
    check_stop: &mut StopCheck<'_>,
) -> Result<Vec<SkillDocument>, String> {
    let mut skills = CatalogDraft::Full(BTreeMap::new());
    let mut bytes = Vec::new();
    if let Some(root) = user_root {
        insert_root(
            &mut skills,
            root,
            SkillSource::User,
            body_mode,
            &mut bytes,
            check_stop,
        )?;
    }
    insert_root(
        &mut skills,
        project_root,
        SkillSource::Project,
        body_mode,
        &mut bytes,
        check_stop,
    )?;
    check_stop()?;
    skills.finish()
}

fn could_be_skill_directory(entry: &fs::DirEntry) -> bool {
    // A known non-directory cannot contain SKILL.md. Preserve links and
    // unknown types for the existing is_dir and canonical-path checks.
    !entry
        .file_type()
        .is_ok_and(|kind| !kind.is_dir() && !kind.is_symlink())
}

fn ordered_candidate_names(
    mut entries: fs::ReadDir,
    root: &Path,
    check_stop: &mut StopCheck<'_>,
) -> Result<Vec<PathBuf>, String> {
    let mut candidates = Vec::new();
    let mut visited = 0usize;
    loop {
        if visited % ENUMERATE_CANCEL_INTERVAL == 0 {
            check_stop()?;
        }
        let Some(entry) = entries.next() else {
            break;
        };
        visited += 1;
        let entry = entry.map_err(|error| {
            format!(
                "failed to enumerate skills root {}: {error}",
                root.display()
            )
        })?;
        if could_be_skill_directory(&entry) {
            candidates.push(PathBuf::from(entry.file_name()));
        }
    }
    check_stop()?;
    candidates.sort();
    Ok(candidates)
}

fn insert_root(
    skills: &mut CatalogDraft,
    root: &Path,
    source: SkillSource,
    body_mode: BodyMode<'_>,
    bytes: &mut Vec<u8>,
    check_stop: &mut StopCheck<'_>,
) -> Result<(), String> {
    check_stop()?;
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
    let candidates = ordered_candidate_names(entries, root, check_stop)?;

    let mut directory = PathBuf::new();
    for (index, name) in candidates.into_iter().enumerate() {
        if index % SKILL_CANCEL_INTERVAL == 0 {
            check_stop()?;
        }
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
        skills.insert(document)?;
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
    // A normal opening marker fits in the reader's first window. Borrow
    // it directly; malformed headers only need a bounded prefix.
    const INVALID_PREFIX_BYTES: usize = 4096;
    let opening = loop {
        match reader.fill_buf() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
            Ok(bytes) => {
                let (len, opening) = if bytes.starts_with(b"---\n") {
                    (4, Some(true))
                } else if bytes.starts_with(b"---\r\n") {
                    (5, Some(true))
                } else if bytes.len() >= 5 {
                    (bytes.len().min(INVALID_PREFIX_BYTES), Some(false))
                } else {
                    (0, None)
                };
                header.extend_from_slice(&bytes[..len]);
                reader.consume(len);
                break opening;
            }
        }
    };
    let opening = match opening {
        Some(opening) => opening,
        None => {
            reader.by_ref().take(5).read_until(b'\n', header)?;
            header.as_slice() == b"---\n" || header.as_slice() == b"---\r\n"
        }
    };
    if !opening {
        // Small invalid files keep their ordinary read-to-end path. Once
        // the bounded prefix fills, validate it with the remaining stream
        // (it may end within a UTF-8 scalar) without retaining the body.
        reader
            .by_ref()
            .take((INVALID_PREFIX_BYTES - header.len()) as u64)
            .read_to_end(header)?;
        if header.len() < INVALID_PREFIX_BYTES {
            return Ok((header.len(), true));
        }
        let result = read_utf8_tail(header.as_slice().chain(reader));
        header.clear();
        return result;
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

    #[test]
    fn discarded_metadata_preserves_string_map_schema_and_errors() {
        for raw in [
            "null",
            "{}",
            "x: value",
            "x: 42",
            "x: true",
            "x: first\nx: second",
            "x: &v text\ny: *v",
            "\"🦀\": \"Пример\"",
            "x: [one, two]",
            "? [one, two]\n: value",
            "x: {nested: value}",
            "x: *missing",
            "not a map",
            "x: [",
        ] {
            let expected = serde_yaml::from_str::<Option<BTreeMap<String, String>>>(raw)
                .map(|_| ())
                .map_err(|error| error.to_string());
            let actual = serde_yaml::from_str::<Option<ValidatedSkillMetadata>>(raw)
                .map(|_| ())
                .map_err(|error| error.to_string());
            assert_eq!(actual, expected, "{raw:?}");
        }

        let mut frontmatter = String::from("name: review\ndescription: Review\nmetadata:\n");
        for i in 0..10_000 {
            use std::fmt::Write;
            writeln!(&mut frontmatter, "  k{i:07}: value000").unwrap();
        }
        assert!(frontmatter.len() <= MAX_SKILL_FILE_BYTES as usize);
        let skill: SkillFrontmatter = serde_yaml::from_str(&frontmatter).unwrap();
        assert_eq!(skill.name, "review");
        assert_eq!(skill.description, "Review");
        assert!(skill._metadata.is_some());
    }

    #[test]
    fn plugin_diagnostics_can_be_omitted_without_changing_discovered_skills() {
        use proteus_contracts::domain::SkillPackageRoot;

        let workspace = tempfile::tempdir().unwrap();
        let package = tempfile::tempdir().unwrap();
        let blocked = tempfile::tempdir().unwrap();
        let skills = package.path().join("skills");
        write_skill(&skills, "valid", "Review files", "instruction body");
        let invalid = skills.join("invalid");
        fs::create_dir_all(&invalid).unwrap();
        fs::write(invalid.join("SKILL.md"), "not frontmatter").unwrap();
        fs::write(blocked.path().join("skills"), "not a directory").unwrap();
        let settings = SkillRuntimeSettings {
            disabled: vec!["kit:valid".to_owned()],
            packages: vec![
                SkillPackageRoot {
                    id: "blocked".into(),
                    root: blocked.path().canonicalize().unwrap(),
                    enabled: true,
                },
                SkillPackageRoot {
                    id: "kit".into(),
                    root: package.path().canonicalize().unwrap(),
                    enabled: true,
                },
            ],
        };
        let mode = BodyMode::Selected("kit:valid");
        let mut warnings = Vec::new();
        let observed = discover_skills(
            workspace.path(),
            &settings,
            mode,
            Some(&mut warnings),
            &mut || Ok(()),
        )
        .unwrap();
        let unobserved =
            discover_skills(workspace.path(), &settings, mode, None, &mut || Ok(())).unwrap();
        assert_eq!(observed, unobserved);
        let valid = observed.iter().find(|doc| doc.id == "kit:valid").unwrap();
        assert!(!valid.enabled);
        assert_eq!(valid.body, "instruction body");
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].starts_with("plugin \"blocked\": "));
        assert!(warnings[1].starts_with("plugin \"kit\": "));
        assert!(warnings[1].contains("missing opening YAML frontmatter marker"));
    }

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

        let names =
            ordered_candidate_names(fs::read_dir(root.path()).unwrap(), root.path(), &mut || {
                Ok(())
            })
            .unwrap();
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

    #[test]
    fn invalid_opening_does_not_retain_the_file_and_preserves_validation() {
        let root = tempfile::tempdir().expect("root");
        let path = root.path().join("SKILL.md");
        for prefix in [
            &b"missing marker\n"[..],
            &b"invalid first line without a delimiter"[..],
            "abc🦀".as_bytes(), // bounded prefix can bisect UTF-8
            &b"---\rx"[..],
        ] {
            for tail in [None, Some(0xff)] {
                for oversized in [false, true] {
                    let mut bytes = prefix.to_vec();
                    bytes.resize(MAX_SKILL_FILE_BYTES as usize + usize::from(oversized), b'x');
                    if let Some(byte) = tail {
                        *bytes.last_mut().unwrap() = byte;
                    }
                    fs::write(&path, &bytes).unwrap();
                    let mut full = Vec::new();
                    let expected = parse_skill_file(
                        path.clone(),
                        "review",
                        SkillSource::Project,
                        BodyMode::Selected("review"),
                        0,
                        &mut full,
                    )
                    .unwrap_err();
                    let mut scratch = Vec::new();
                    let actual = parse_skill_file(
                        path.clone(),
                        "review",
                        SkillSource::Project,
                        BodyMode::Omit,
                        0,
                        &mut scratch,
                    )
                    .unwrap_err();
                    assert_eq!(actual, expected);
                    assert!(
                        scratch.capacity() <= 8192,
                        "retained {} bytes",
                        scratch.capacity()
                    );
                }
            }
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
    #[test]
    fn oversized_root_discards_payloads_without_changing_later_diagnostics() {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("user");
        let project = root.path().join("project");
        let desc = "🦀".repeat(MAX_DESCRIPTION_CHARACTERS);
        for i in 0..MAX_SKILLS {
            write_skill(&user, &format!("skill-{i:03}"), &desc, "instructions");
        }
        let admitted =
            discover_from_roots(Some(&user), &project, BodyMode::Selected("skill-000")).unwrap();
        assert_eq!(admitted.len(), MAX_SKILLS);
        assert_eq!(admitted[0].description, desc);
        assert_eq!(admitted[0].body, "instructions");

        write_skill(&user, "skill-over-limit", &desc, "body");
        let mut retained = CatalogDraft::Full(BTreeMap::new());
        let mut scratch = Vec::new();
        insert_root(
            &mut retained,
            &user,
            SkillSource::User,
            BodyMode::Selected("skill-000"),
            &mut scratch,
            &mut || Ok(()),
        )
        .unwrap();
        let CatalogDraft::OverLimit(identities) = &retained else {
            panic!("overflow must retain only identities");
        };
        assert_eq!(identities.len(), MAX_SKILLS + 1);
        assert_eq!(identities["skill-000"].source, SkillSource::User);

        write_skill(&project, "skill-000", "project override", "new body");
        insert_root(
            &mut retained,
            &project,
            SkillSource::Project,
            BodyMode::Selected("skill-000"),
            &mut scratch,
            &mut || Ok(()),
        )
        .unwrap();
        let CatalogDraft::OverLimit(identities) = &retained else {
            panic!("overrides must not restore payloads");
        };
        assert_eq!(identities.len(), MAX_SKILLS + 1);
        let overridden = &identities["skill-000"];
        assert_eq!(overridden.source, SkillSource::Project);
        assert!(overridden.path.starts_with(project.canonicalize().unwrap()));
        let override_path = overridden.path.clone();

        let duplicate = insert_root(
            &mut retained,
            &project,
            SkillSource::Project,
            BodyMode::Omit,
            &mut scratch,
            &mut || Ok(()),
        )
        .unwrap_err();
        assert_eq!(
            duplicate,
            format!(
                "duplicate skill name 'skill-000' in {} and {}",
                override_path.display(),
                override_path.display(),
            )
        );
        assert_eq!(
            discover_from_roots(Some(&user), &project, BodyMode::Omit).unwrap_err(),
            format!(
                "skill discovery found {} skills; maximum is {MAX_SKILLS}",
                MAX_SKILLS + 1
            ),
        );

        let malformed = project.join("zz-invalid");
        fs::create_dir_all(&malformed).unwrap();
        fs::write(malformed.join("SKILL.md"), "not frontmatter").unwrap();
        let error = discover_from_roots(Some(&user), &project, BodyMode::Omit).unwrap_err();
        assert!(
            error.contains("missing opening YAML frontmatter marker"),
            "{error}"
        );
    }
    #[test]
    fn discovery_stop_does_not_parse_the_remaining_sorted_candidates() {
        let root = tempfile::tempdir().unwrap();
        for i in 0..128 {
            write_skill(
                root.path(),
                &format!("skill-{i:03}"),
                "Check source",
                "body",
            );
        }
        let mut retained = CatalogDraft::Full(BTreeMap::new());
        let mut scratch = Vec::new();
        let mut probes = 0;
        let error = insert_root(
            &mut retained,
            root.path(),
            SkillSource::Project,
            BodyMode::Omit,
            &mut scratch,
            &mut || {
                probes += 1;
                if probes == 6 {
                    Err("fixture canceled".to_owned())
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert_eq!(error, "fixture canceled");
        let CatalogDraft::Full(partial) = retained else {
            panic!("stopped before catalog cap");
        };
        assert_eq!(partial.len(), SKILL_CANCEL_INTERVAL);
        assert_eq!(partial.keys().next().unwrap(), "skill-000");
        assert_eq!(probes, 6);
        assert_eq!(
            discover_from_roots(None, root.path(), BodyMode::Omit)
                .unwrap()
                .len(),
            128,
        );
    }

    #[test]
    fn discovery_stop_interrupts_directory_enumeration_before_sorting() {
        let root = tempfile::tempdir().unwrap();
        for i in 0..257 {
            fs::create_dir(root.path().join(format!("candidate-{i:03}"))).unwrap();
        }
        let mut probes = 0;
        let error =
            ordered_candidate_names(fs::read_dir(root.path()).unwrap(), root.path(), &mut || {
                probes += 1;
                if probes == 2 {
                    Err("fixture canceled".to_owned())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert_eq!(error, "fixture canceled");
        assert_eq!(probes, 2);
        assert_eq!(
            ordered_candidate_names(fs::read_dir(root.path()).unwrap(), root.path(), &mut || Ok(
                ()
            ))
            .unwrap()
            .len(),
            257,
        );
    }
}
