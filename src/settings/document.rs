//! Source-preserving, validated transactions for the native settings window.
//!
//! Singleton sections cannot be repeated in a physical KDL file. Scalar changes
//! therefore live in immutable, same-directory ConfigParts whose includes are
//! appended in source order. Only requested fields enter those parts. Existing root and
//! user include bytes are never serialized from Config. Old parts and preimage
//! backups intentionally remain available; automatic compaction is not performed.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, ensure, Context, Result};

use crate::config::decode::{self, Decoded, ValidationSeverity};
use crate::config::kdl::{self, Node, Pos};
use crate::config::Config;

#[derive(Debug)]
pub struct SettingsDocument {
    pub path: PathBuf,
    pub config: Config,
    /// Non-fatal decoder findings, with their source file, line and column.
    pub warnings: Vec<String>,
    text: String,
    encoding: Encoding,
    root: Fingerprint,
    includes: Vec<Fingerprint>,
    last_backup: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct RuleSource {
    pub ordinal: usize,
    pub raw: String,
    pub summary: String,
}

/// Change only the direct common properties owned by Applications. Matching,
/// advanced fields, and neighboring trivia keep their exact source. Comments
/// inside a replaced owned block belong to that block; outside comments survive.
pub fn update_rule_properties(raw: &str, properties: &str) -> Result<String> {
    check_controls(properties)?;
    let parsed = kdl::parse(raw).context("Invalid window rule")?;
    ensure!(
        parsed.nodes.len() == 1 && norm(&parsed.nodes[0].name) == "window-rule",
        "Expected exactly one window-rule"
    );
    let properties_parsed = kdl::parse(properties).context("Invalid common rule properties")?;
    let owned = |name: &str| {
        matches!(
            norm(name).as_str(),
            "open-floating" | "open-on-workspace" | "default-column-width"
        )
    };
    let mut names = std::collections::HashSet::new();
    for property in &properties_parsed.nodes {
        ensure!(
            owned(&property.name),
            "The common editor does not own '{}'",
            property.name
        );
        ensure!(
            names.insert(norm(&property.name)),
            "Duplicate common rule property '{}'",
            property.name
        );
    }
    let rule = &parsed.nodes[0];
    let close = rule_range(raw, rule)?.end - 1;
    let mut ranges = rule
        .kids()
        .iter()
        .filter(|node| owned(&node.name))
        .map(|node| node_range(raw, node))
        .collect::<Result<Vec<_>>>()?;
    ranges.sort_by_key(|range| std::cmp::Reverse(range.start));
    let mut candidate = raw.to_owned();
    if !properties_parsed.nodes.is_empty() {
        let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
        candidate.insert_str(close, &format!("{newline}{}{newline}", properties.trim()));
    }
    for range in ranges {
        candidate.replace_range(range, "");
    }
    validate(Path::new("window-rule.kdl"), &candidate)?;
    Ok(candidate)
}

impl SettingsDocument {
    pub fn load(path: &Path) -> Result<Self> {
        let path = if path.is_absolute() {
            path.to_owned()
        } else {
            std::env::current_dir()?.join(path)
        };
        let root = Fingerprint::capture(&path)?;
        let bytes = root
            .bytes
            .as_deref()
            .with_context(|| format!("Configuration does not exist: {}", path.display()))?;
        let text = decode::decode_config_bytes(bytes).map_err(anyhow::Error::msg)?;
        let encoding = Encoding::of(bytes);
        ensure!(
            encoding.encode(&text) == bytes,
            "Configuration encoding is incomplete or would lose bytes: {}",
            path.display()
        );
        let (decoded, includes) = validate_stable(&path, &text)?;
        root.require_unchanged()?;
        let warnings = located_warnings(&path, &decoded);
        Ok(Self {
            path,
            config: decoded.config,
            warnings,
            text,
            encoding,
            root,
            includes,
            last_backup: None,
        })
    }

    /// Save only the caller's intentional KDL changes, after validating the complete
    /// effective config. A rule/include-only fragment stays in the editable root.
    pub fn save_fragment(&mut self, fragment: &str) -> Result<()> {
        self.save_changes(fragment, &[])
    }

    /// Validate all page drafts and replace the root once, so a bad Applications
    /// draft cannot partially save the Layout or Input pages. Ordinals refer to the
    /// loaded root, regardless of replacement text length or caller update order.
    pub fn save_changes(&mut self, fragment: &str, rule_updates: &[(usize, String)]) -> Result<()> {
        check_controls(fragment)?;
        let parsed = kdl::parse(fragment).context("Invalid settings fragment")?;
        let mut candidate = self.replaced_rules(rule_updates)?;
        if parsed.nodes.is_empty() {
            return self.commit(candidate);
        }
        self.require_unchanged()?;
        let newline = self.newline();
        let mut owned_fragments = Vec::new();
        if parsed
            .nodes
            .iter()
            .all(|node| matches!(norm(&node.name).as_str(), "window-rule" | "include"))
        {
            append_source(&mut candidate, fragment.trim(), newline);
        } else if !parsed
            .nodes
            .iter()
            .any(|node| norm(&node.name) == "window-rule")
        {
            self.append_part(&mut candidate, fragment, &mut owned_fragments)?;
        } else {
            // First validate the original physical fragment in its complete effective
            // context. Splitting around root rules must not accidentally permit two
            // singleton definitions that production rejects within one ConfigPart.
            {
                let whole = self.stage_part(fragment)?;
                let mut unsplit = candidate.clone();
                append_source(&mut unsplit, &part_include(&whole)?, newline);
                validate(&self.path, &unsplit)?;
            }
            let mut cursor = 0;
            for node in parsed
                .nodes
                .iter()
                .filter(|node| norm(&node.name) == "window-rule")
            {
                let range = rule_range(fragment, node)?;
                self.append_part(
                    &mut candidate,
                    &fragment[cursor..range.start],
                    &mut owned_fragments,
                )?;
                append_source(&mut candidate, &fragment[range.clone()], newline);
                cursor = range.end;
            }
            self.append_part(&mut candidate, &fragment[cursor..], &mut owned_fragments)?;
        }
        self.commit(candidate)?;
        for mut part in owned_fragments {
            part.retain();
        }
        Ok(())
    }

    fn stage_part(&self, source: &str) -> Result<OwnedFile> {
        OwnedFile::write_new(
            self.path
                .parent()
                .context("Configuration has no directory")?,
            self.path
                .file_name()
                .context("Configuration has no file name")?,
            "kdl",
            source.as_bytes(),
        )
    }

    fn append_part(
        &self,
        candidate: &mut String,
        source: &str,
        owned: &mut Vec<OwnedFile>,
    ) -> Result<()> {
        if source.trim().is_empty() {
            return Ok(());
        }
        if kdl::parse(source)?.nodes.is_empty() {
            append_source(candidate, source, self.newline());
        } else {
            let part = self.stage_part(source)?;
            append_source(candidate, &part_include(&part)?, self.newline());
            owned.push(part);
        }
        Ok(())
    }

    /// Only rules physically present in the root are returned, in source order.
    /// Included advanced rules stay at their external source and are never flattened.
    pub fn root_rules(&self) -> Result<Vec<RuleSource>> {
        let parsed = kdl::parse(&self.text)?;
        parsed
            .nodes
            .iter()
            .filter(|node| norm(&node.name) == "window-rule")
            .enumerate()
            .map(|(ordinal, node)| {
                let range = rule_range(&self.text, node)?;
                Ok(RuleSource {
                    ordinal,
                    raw: self.text[range].to_owned(),
                    summary: rule_summary(node),
                })
            })
            .collect()
    }

    /// Replace a zero-based root-rule ordinal, preserving every neighboring byte.
    pub fn replace_root_rule(&mut self, ordinal: usize, replacement: &str) -> Result<()> {
        self.save_changes("", &[(ordinal, replacement.to_owned())])
    }

    fn replaced_rules(&self, updates: &[(usize, String)]) -> Result<String> {
        let root = kdl::parse(&self.text)?;
        let rules = root
            .nodes
            .iter()
            .filter(|node| norm(&node.name) == "window-rule")
            .collect::<Vec<_>>();
        let mut edits = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (ordinal, replacement) in updates {
            ensure!(
                seen.insert(*ordinal),
                "The same root rule was edited more than once"
            );
            check_controls(replacement)?;
            let replacement = replacement.trim();
            let parsed = kdl::parse(replacement).context("Invalid replacement rule")?;
            ensure!(
                parsed.nodes.len() == 1 && norm(&parsed.nodes[0].name) == "window-rule",
                "Replacement must contain exactly one window-rule"
            );
            let replacement_range = rule_range(replacement, &parsed.nodes[0])?;
            // Outside comments could swallow the original semicolon or adjacent source.
            ensure!(
                replacement[..replacement_range.start].trim().is_empty()
                    && replacement[replacement_range.end..].trim().is_empty(),
                "Replacement must contain only the rule, without outside comments or delimiters"
            );
            let node = rules.get(*ordinal).with_context(|| {
                format!(
                    "Root window rule {} does not exist",
                    ordinal.saturating_add(1)
                )
            })?;
            edits.push((rule_range(&self.text, node)?, replacement));
        }
        edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
        let mut candidate = self.text.clone();
        for (range, replacement) in edits {
            candidate.replace_range(range, replacement);
        }
        Ok(candidate)
    }

    /// Whether the root or an included file changed on disk since it was loaded or saved
    /// here (an editor, another tool).
    pub fn changed_on_disk(&self) -> bool {
        self.require_unchanged().is_err()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn last_backup_path(&self) -> Option<&Path> {
        self.last_backup.as_deref()
    }

    fn newline(&self) -> &'static str {
        if self.text.contains("\r\n") {
            "\r\n"
        } else if self.text.contains('\r') && !self.text.contains('\n') {
            "\r"
        } else {
            "\n"
        }
    }

    fn require_unchanged(&self) -> Result<()> {
        ensure!(
            self.path == self.root.path,
            "Configuration path changed; reload the document before saving"
        );
        self.root.require_unchanged()?;
        for include in &self.includes {
            include.require_unchanged()?;
        }
        Ok(())
    }

    fn commit(&mut self, candidate: String) -> Result<()> {
        if candidate == self.text {
            return Ok(());
        }
        self.require_unchanged()?;
        // Windows share restrictions keep current root contents and existing include
        // contents stable while validating and staging. Root delete sharing permits
        // the atomic replacement itself; there is deliberately no truncate fallback.
        let _read_guards = self.read_guards()?;
        self.require_unchanged()?;
        let (decoded, includes) = validate_stable(&self.path, &candidate)?;
        let bytes = self.encoding.encode(&candidate);
        let target = self
            .root
            .resolved
            .as_deref()
            .context("Loaded configuration has no physical target")?;
        let directory = target.parent().context("Configuration has no directory")?;
        let name = target
            .file_name()
            .context("Configuration has no file name")?;
        let stage = OwnedFile::write_new(directory, name, "tmp", &bytes)?;
        self.require_unchanged()?;
        for include in &includes {
            include.require_unchanged()?;
        }
        let mut backup = OwnedFile::write_new(
            directory,
            name,
            "bak",
            self.root
                .bytes
                .as_deref()
                .context("Loaded config is absent")?,
        )?;
        // A completed, flushed preimage survives even if Windows refuses replacement.
        backup.retain();
        self.require_unchanged()?;
        for include in &includes {
            include.require_unchanged()?;
        }
        atomic_replace(target, &stage.path).with_context(|| {
            format!(
                "Could not atomically save {}. Original backup: {}",
                self.path.display(),
                backup.path.display()
            )
        })?;
        self.warnings = located_warnings(&self.path, &decoded);
        self.config = decoded.config;
        self.text = candidate;
        self.root.bytes = Some(bytes);
        self.includes = includes;
        self.last_backup = Some(backup.path.clone());
        Ok(())
    }

    fn read_guards(&self) -> Result<Vec<fs::File>> {
        let mut guards = Vec::new();
        for (is_root, source) in std::iter::once((true, &self.root))
            .chain(self.includes.iter().map(|source| (false, source)))
        {
            if source.bytes.is_none() {
                continue;
            }
            let mut options = fs::OpenOptions::new();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                const FILE_SHARE_READ: u32 = 1;
                const FILE_SHARE_DELETE: u32 = 4;
                options.share_mode(FILE_SHARE_READ | if is_root { FILE_SHARE_DELETE } else { 0 });
            }
            #[cfg(not(windows))]
            let _ = is_root;
            guards.push(options.open(&source.path).with_context(|| {
                format!(
                    "Configuration changed or is in use: {}",
                    source.path.display()
                )
            })?);
        }
        Ok(guards)
    }
}

fn norm(name: &str) -> String {
    name.replace('_', "-").to_ascii_lowercase()
}

fn check_controls(text: &str) -> Result<()> {
    ensure!(
        !text
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\r' | '\n' | '\t')),
        "Settings fragment contains an unexpected control character"
    );
    Ok(())
}

fn quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn append_source(candidate: &mut String, source: &str, newline: &str) {
    // Boundaries also protect final // comments without a newline.
    candidate.push_str(newline);
    candidate.push_str(source);
    candidate.push_str(newline);
}

fn part_include(part: &OwnedFile) -> Result<String> {
    let name = part
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Settings fragment file name is not Unicode")?;
    Ok(format!("include {}", quote(name)))
}

fn byte_offset(text: &str, wanted: Pos) -> Result<usize> {
    let mut current = Pos { line: 1, col: 1 };
    let mut characters = text.char_indices().peekable();
    while let Some((offset, character)) = characters.next() {
        if current == wanted {
            return Ok(offset);
        }
        if character == '\r' && characters.peek().map(|(_, c)| *c) == Some('\n') {
            current.col += 1;
        } else if matches!(
            character,
            '\r' | '\n' | '\u{85}' | '\u{c}' | '\u{2028}' | '\u{2029}'
        ) {
            current.line += 1;
            current.col = 1;
        } else {
            current.col += 1;
        }
    }
    bail!("Rule source position is no longer available")
}

fn rule_range(text: &str, node: &Node) -> Result<Range<usize>> {
    ensure!(
        node.children_pos.is_some(),
        "A window-rule needs a children block"
    );
    node_range(text, node)
}

fn node_range(text: &str, node: &Node) -> Result<Range<usize>> {
    let name_start = byte_offset(text, node.pos)?;
    let mut end = None;
    if let Some(open) = node.children_pos {
        let open = byte_offset(text, open)?;
        // Probe with the production parser rather than implementing a second
        // lexer for raw strings, literal Windows paths and nested comments.
        for (offset, _) in text[open..].match_indices('}') {
            let candidate_end = open + offset + 1;
            if let Ok(parsed) = kdl::parse(&text[name_start..candidate_end]) {
                if parsed.nodes.len() == 1 {
                    end = Some(candidate_end);
                    break;
                }
            }
        }
    } else {
        // Stop exactly after the last value, leaving trailing comments, spaces,
        // semicolons and line endings outside the owned property edit.
        for (offset, character) in text[name_start..].char_indices() {
            let candidate_end = name_start + offset + character.len_utf8();
            if let Ok(parsed) = kdl::parse(&text[name_start..candidate_end]) {
                if parsed.nodes.len() == 1 && same_leaf(&parsed.nodes[0], node) {
                    end = Some(candidate_end);
                    break;
                }
            }
        }
    }
    let end = end.context("Cannot determine the end of the selected config node")?;
    let mut start = name_start;
    if node.ty.is_some() {
        start = text[..name_start]
            .rmatch_indices('(')
            .find_map(|(offset, _)| {
                let parsed = kdl::parse(&text[offset..end]).ok()?;
                (parsed.nodes.len() == 1
                    && parsed.nodes[0].name == node.name
                    && parsed.nodes[0].ty == node.ty)
                    .then_some(offset)
            })
            .context("Cannot determine the start of the node's type annotation")?;
    }
    Ok(start..end)
}

fn same_leaf(candidate: &Node, actual: &Node) -> bool {
    let same_value =
        |left: &kdl::Value, right: &kdl::Value| left.scalar == right.scalar && left.ty == right.ty;
    candidate.name == actual.name
        && candidate.children.is_none()
        && candidate.args.len() == actual.args.len()
        && candidate
            .args
            .iter()
            .zip(&actual.args)
            .all(|(left, right)| same_value(left, right))
        && candidate.props.len() == actual.props.len()
        && candidate
            .props
            .iter()
            .zip(&actual.props)
            .all(|(left, right)| left.key == right.key && same_value(&left.value, &right.value))
}

fn rule_summary(node: &Node) -> String {
    fn group_description(node: &Node) -> String {
        node.props
            .iter()
            .map(|property| format!("{}={}", property.key, property.value.to_text()))
            .chain(node.kids().iter().map(|child| {
                let arguments = child
                    .args
                    .iter()
                    .map(|value| value.to_text())
                    .collect::<Vec<_>>()
                    .join(" ");
                if child.children.is_some() {
                    format!("{} {{ {} }}", child.name, group_description(child))
                } else if arguments.is_empty() {
                    child.name.clone()
                } else {
                    format!("{}={arguments}", child.name)
                }
            }))
            .collect::<Vec<_>>()
            .join(", ")
    }

    let descriptions = node
        .kids()
        .iter()
        .filter(|child| {
            matches!(
                norm(&child.name).as_str(),
                "match"
                    | "exclude"
                    | "class-name"
                    | "class"
                    | "title"
                    | "instance"
                    | "process-name"
            )
        })
        .map(|child| {
            let kind = norm(&child.name);
            if matches!(kind.as_str(), "match" | "exclude") {
                let description = group_description(child);
                let description = if description.is_empty() {
                    "all applications".to_owned()
                } else {
                    description
                };
                if kind == "exclude" {
                    format!("except {description}")
                } else {
                    format!("match {description}")
                }
            } else {
                format!(
                    "{}={}",
                    child.name,
                    child
                        .args
                        .first()
                        .map(|value| value.to_text())
                        .unwrap_or_default()
                )
            }
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if descriptions.is_empty() {
        "All applications".to_owned()
    } else {
        descriptions.join("; ")
    }
}

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

/// Only files successfully opened with create_new enter this guard. Failure cleanup
/// never touches a preexisting path; retained parts and flushed backups are explicit.
struct OwnedFile {
    path: PathBuf,
    retained: bool,
}

impl OwnedFile {
    fn write_new(
        directory: &Path,
        root_name: &std::ffi::OsStr,
        kind: &str,
        bytes: &[u8],
    ) -> Result<Self> {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        for _ in 0..128 {
            let mut name = OsString::from(".");
            name.push(root_name);
            name.push(format!(
                ".wiri-settings-{}-{}-{}.{}",
                std::process::id(),
                timestamp,
                NEXT_FILE.fetch_add(1, Ordering::Relaxed),
                kind
            ));
            let path = directory.join(name);
            let mut file = match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("Cannot create {}", path.display()))
                }
            };
            let owned = Self {
                path,
                retained: false,
            };
            file.write_all(bytes)?;
            file.sync_all()?;
            return Ok(owned);
        }
        bail!("Cannot allocate a unique settings transaction file")
    }

    fn retain(&mut self) {
        self.retained = true;
    }
}

impl Drop for OwnedFile {
    fn drop(&mut self) {
        if !self.retained {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(windows)]
fn atomic_replace(target: &Path, replacement: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        #[link_name = "ReplaceFileW"]
        fn replace_file(
            replaced: *const u16,
            replacement: *const u16,
            backup: *const u16,
            flags: u32,
            exclude: *const std::ffi::c_void,
            reserved: *const std::ffi::c_void,
        ) -> i32;
    }

    let target: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
    let replacement: Vec<u16> = replacement
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let succeeded = unsafe {
        replace_file(
            target.as_ptr(),
            replacement.as_ptr(),
            std::ptr::null(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if succeeded == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn atomic_replace(target: &Path, replacement: &Path) -> Result<()> {
    fs::rename(replacement, target)?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum Encoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

impl Encoding {
    fn of(bytes: &[u8]) -> Self {
        if bytes.starts_with(&[0xFF, 0xFE]) {
            Self::Utf16Le
        } else if bytes.starts_with(&[0xFE, 0xFF]) {
            Self::Utf16Be
        } else if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            Self::Utf8Bom
        } else {
            Self::Utf8
        }
    }

    fn encode(self, text: &str) -> Vec<u8> {
        let mut bytes = match self {
            Self::Utf8 => Vec::new(),
            Self::Utf8Bom => vec![0xEF, 0xBB, 0xBF],
            Self::Utf16Le => vec![0xFF, 0xFE],
            Self::Utf16Be => vec![0xFE, 0xFF],
        };
        match self {
            Self::Utf8 | Self::Utf8Bom => bytes.extend_from_slice(text.as_bytes()),
            Self::Utf16Le | Self::Utf16Be => {
                for unit in text.encode_utf16() {
                    let pair = if matches!(self, Self::Utf16Le) {
                        unit.to_le_bytes()
                    } else {
                        unit.to_be_bytes()
                    };
                    bytes.extend_from_slice(&pair);
                }
            }
        }
        bytes
    }
}

/// Exact bytes avoid hash collisions; the resolved path also detects retargeted includes.
/// Missing optional includes are deliberately fingerprints too.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    path: PathBuf,
    resolved: Option<PathBuf>,
    bytes: Option<Vec<u8>>,
}

impl Fingerprint {
    fn capture(path: &Path) -> Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("Cannot read {}", path.display()))
            }
        };
        let resolved = if bytes.is_some() {
            Some(fs::canonicalize(path).with_context(|| {
                format!("Configuration changed while resolving {}", path.display())
            })?)
        } else {
            None
        };
        Ok(Self {
            path: path.to_owned(),
            resolved,
            bytes,
        })
    }

    fn require_unchanged(&self) -> Result<()> {
        let current = Self::capture(&self.path).with_context(|| {
            format!(
                "Configuration changed or is unavailable: {}",
                self.path.display()
            )
        })?;
        ensure!(
            current == *self,
            "Configuration changed on disk: {}. Reload before saving; your draft has been kept.",
            self.path.display()
        );
        Ok(())
    }
}

fn located_warnings(path: &Path, decoded: &Decoded) -> Vec<String> {
    let label = path.display().to_string();
    decoded
        .issues
        .iter()
        .filter(|issue| issue.severity == ValidationSeverity::Warning)
        .map(|issue| issue.located(&label))
        .collect()
}

fn validate(path: &Path, text: &str) -> Result<Decoded> {
    let label = path.display().to_string();
    let decoded = decode::decode_text(text, &label, path.parent());
    if decoded.has_errors() {
        let errors = decoded
            .issues
            .iter()
            .filter(|issue| issue.severity == ValidationSeverity::Error)
            .map(|issue| issue.located(&label))
            .collect::<Vec<_>>()
            .join("\n");
        bail!("Invalid configuration:\n{errors}");
    }
    Ok(decoded)
}

/// Capture includes before the authoritative decode and confirm them afterwards, so
/// the effective Config and dependency preimages describe the same stable files.
fn validate_stable(path: &Path, text: &str) -> Result<(Decoded, Vec<Fingerprint>)> {
    let first = validate(path, text)?;
    let includes = first
        .includes
        .iter()
        .map(|path| Fingerprint::capture(path))
        .collect::<Result<Vec<_>>>()?;
    let decoded = validate(path, text)?;
    ensure!(
        decoded.includes == first.includes,
        "Configuration includes changed while validating. Reload before saving."
    );
    for include in &includes {
        include.require_unchanged()?;
    }
    Ok((decoded, includes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::config::decode;

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        dir: PathBuf,
        root: PathBuf,
    }

    impl Fixture {
        fn new(text: impl AsRef<[u8]>) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "wiri-settings-document-{}-{}-\u{8a2d}\u{5b9a}",
                std::process::id(),
                NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            let root = dir.join("my settings.kdl");
            fs::write(&root, text).unwrap();
            Self { dir, root }
        }

        fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.dir.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, text).unwrap();
            path
        }

        fn files(&self) -> Vec<PathBuf> {
            let mut paths = fs::read_dir(&self.dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<Vec<_>>();
            paths.sort();
            paths
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.dir).unwrap();
        }
    }

    #[test]
    fn warnings_keep_root_and_include_locations_and_refresh_after_successful_saves() {
        // A valid configuration can still contain Windows-unapplied options that
        // Settings must explain without hiding them after an unrelated save.
        let fixture =
            Fixture::new("input {\n    mouse { scroll-button 99; }\n}\ninclude \"extra.kdl\"\n");
        let included = fixture.write(
            "extra.kdl",
            "input {\n    touchpad { scroll-button 100; }\n}\n",
        );
        let mut document = SettingsDocument::load(&fixture.root).unwrap();

        assert_eq!(document.warnings.len(), 2, "{:?}", document.warnings);
        for (path, position) in [(&fixture.root, "2:13"), (&included, "2:16")] {
            let prefix = format!("{}:{position}: warning: scroll-button", path.display());
            assert!(
                document
                    .warnings
                    .iter()
                    .any(|warning| warning.starts_with(&prefix) && warning.contains("unsupported")),
                "Missing {prefix}: {:?}",
                document.warnings
            );
        }
        let loaded_warnings = document.warnings.clone();

        document
            .save_fragment("layout { inner-gaps 33 }\n")
            .unwrap();
        assert_eq!(document.warnings, loaded_warnings);
        assert_eq!(document.config.layout.inner_gaps, 33.0);

        document
            .save_fragment("input { trackpoint { scroll-button 101; } }\n")
            .unwrap();
        assert_eq!(document.warnings.len(), 3, "{:?}", document.warnings);
        assert!(document.warnings.iter().any(|warning| {
            warning.contains(".wiri-settings-")
                && warning.contains(": warning: scroll-button")
                && warning.contains("unsupported")
        }));
        assert_eq!(
            document.warnings,
            SettingsDocument::load(&fixture.root).unwrap().warnings
        );
    }

    #[test]
    fn saving_changes_preserves_original_crlf_unicode_paths_and_advanced_configuration() {
        // A typed Config rewrite, duplicate singleton append, or wrong include base breaks this.
        let original = concat!(
            "// caf\u{e9} \u{8a2d}\u{5b9a}\r\n",
            "spawn-at-startup \"C:\\Program Files\\\u{e9}diteur\\tool.exe\" \"--keep\"\r\n",
            "layout { gaps { inner 11; outer 7 }; column-width 700 }\r\n",
            "input { mod-key \"ctrl-alt\"; focus { follows-mouse true; focus-delay-ms 240 } }\r\n",
            "window-rule { match app-id=r#\"^\u{5de5}\u{5177}$\"#; open-floating true; opacity 0.82 }\r\n",
            "include \"extra.kdl\"\r\n"
        );
        let fixture = Fixture::new(original);
        let included = "workspace \"chat\" { layout { gaps 9 } }\r\n";
        fixture.write("extra.kdl", included);
        let mut document = SettingsDocument::load(&fixture.root).unwrap();

        document
            .save_fragment(
                "layout { inner-gaps 26 }\ninput { focus { follows-mouse false; focus-delay-ms 120 } }\n",
            )
            .unwrap();

        let saved = fs::read(&fixture.root).unwrap();
        assert!(saved.starts_with(original.as_bytes()));
        let suffix = std::str::from_utf8(&saved[original.len()..]).unwrap();
        assert!(!suffix.replace("\r\n", "").contains('\n'));
        assert_eq!(
            fs::read(fixture.dir.join("extra.kdl")).unwrap(),
            included.as_bytes()
        );
        let reloaded = decode::decode_file(&fixture.root);
        assert!(!reloaded.has_errors(), "{:?}", reloaded.issues);
        assert_eq!(reloaded.config.layout.inner_gaps, 26.0);
        assert_eq!(reloaded.config.layout.outer_gaps, 7.0);
        assert_eq!(reloaded.config.layout.column_width, 700);
        assert!(!reloaded.config.input.focus_follows_mouse);
        assert_eq!(reloaded.config.input.focus_delay_ms, 120);
        assert_eq!(reloaded.config.input.mod_key, "ctrl-alt");
        assert_eq!(reloaded.config.window_rules.len(), 1);
        assert_eq!(reloaded.config.window_rules[0].opacity, Some(0.82));
        assert_eq!(
            reloaded.config.spawn_at_startup[0][0],
            "C:\\Program Files\\\u{e9}diteur\\tool.exe"
        );
        assert_eq!(document.config.layout.inner_gaps, 26.0);
        assert_eq!(document.text().as_bytes(), saved);
    }

    #[test]
    fn saves_keep_exact_preimage_backups_and_refresh_the_loaded_state() {
        // Missing durable backup or retaining the old fingerprint breaks a second save.
        let fixture = Fixture::new("layout { gaps 10 }\n");
        let original = fs::read(&fixture.root).unwrap();
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        document
            .save_fragment("layout { inner-gaps 20 }\n")
            .unwrap();
        let first_saved = fs::read(&fixture.root).unwrap();
        let first_backup = document.last_backup_path().unwrap().to_owned();
        assert_eq!(fs::read(&first_backup).unwrap(), original);

        document
            .save_fragment("layout { outer-gaps 30 }\n")
            .unwrap();

        assert_eq!(document.config.layout.inner_gaps, 20.0);
        assert_eq!(document.config.layout.outer_gaps, 30.0);
        let second_backup = document.last_backup_path().unwrap();
        assert_ne!(second_backup, first_backup);
        assert_eq!(fs::read(second_backup).unwrap(), first_saved);
        assert_eq!(fs::read(first_backup).unwrap(), original);
        assert_eq!(
            SettingsDocument::load(&fixture.root)
                .unwrap()
                .config
                .layout
                .outer_gaps,
            30.0
        );
    }

    #[test]
    fn successful_save_tracks_new_includes_for_the_next_conflict_check() {
        // Keeping only the initial include graph misses later edits to a settings fragment.
        let fixture = Fixture::new("layout { gaps 10 }\n");
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        document
            .save_fragment("layout { inner-gaps 20 }\n")
            .unwrap();
        let saved_root = fs::read(&fixture.root).unwrap();
        let included_paths = decode::decode_file(&fixture.root).includes;
        assert_eq!(included_paths.len(), 1);
        fs::write(&included_paths[0], "layout { inner-gaps 37 }\n").unwrap();
        let before = fixture.files();

        assert!(document
            .save_fragment("layout { outer-gaps 30 }\n")
            .is_err());

        assert_eq!(fs::read(&fixture.root).unwrap(), saved_root);
        assert_eq!(fixture.files(), before);
        assert_eq!(document.config.layout.inner_gaps, 20.0);
    }

    #[test]
    fn saving_after_a_final_line_comment_does_not_hide_the_changes() {
        // Appending without a line boundary leaves the final include inside the user's comment.
        let original = "layout { gaps 8 }\r\n// final comment without a newline";
        let fixture = Fixture::new(original);
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        document.save_fragment("layout { gaps 24 }\n").unwrap();
        assert!(fs::read(&fixture.root)
            .unwrap()
            .starts_with(original.as_bytes()));
        assert_eq!(
            decode::decode_file(&fixture.root).config.layout.inner_gaps,
            24.0
        );
    }

    #[test]
    fn empty_and_comment_only_fragments_do_not_write_or_create_files() {
        // A save with no intentional nodes must not add backups or touch the source.
        let original = "// retained\r\nlayout { gaps 8 }\r\n";
        let fixture = Fixture::new(original);
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        for empty in ["", " \r\n\t", "// nothing to change\n", "/* comment */"] {
            document.save_fragment(empty).unwrap();
        }
        assert_eq!(fs::read(&fixture.root).unwrap(), original.as_bytes());
        assert_eq!(fixture.files(), vec![fixture.root.clone()]);
        assert!(document.last_backup_path().is_none());
    }

    #[test]
    fn external_root_edits_reject_a_stale_save_without_creating_files() {
        // Overwriting the root from the loaded copy would discard this external edit.
        let fixture = Fixture::new("layout { gaps 10 }\n");
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        let external = "// external edit\nlayout { gaps 19 }\n";
        fs::write(&fixture.root, external).unwrap();
        let error = document
            .save_fragment("layout { inner-gaps 20 }\n")
            .unwrap_err();
        assert!(error.to_string().contains("changed"), "{error:#}");
        assert_eq!(fs::read(&fixture.root).unwrap(), external.as_bytes());
        assert_eq!(fixture.files(), vec![fixture.root.clone()]);
        assert_eq!(document.config.layout.inner_gaps, 10.0);
    }

    #[test]
    fn changed_nested_include_rejects_a_stale_save() {
        // Watching only root or direct includes misses the effective nested configuration change.
        let original = "include \"parts/first.kdl\"\n";
        let fixture = Fixture::new(original);
        fixture.write("parts/first.kdl", "include \"deep.kdl\"\n");
        let nested = fixture.write("parts/deep.kdl", "layout { gaps 8 }\n");
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        fs::write(&nested, "layout { gaps 17 }\n").unwrap();
        let before = fixture.files();

        let error = document
            .save_fragment("layout { inner-gaps 20 }\n")
            .unwrap_err();

        assert!(error.to_string().contains("changed"), "{error:#}");
        assert_eq!(fs::read(&fixture.root).unwrap(), original.as_bytes());
        assert_eq!(fs::read(nested).unwrap(), b"layout { gaps 17 }\n");
        assert_eq!(fixture.files(), before);
    }

    #[test]
    fn an_optional_include_appearing_after_load_rejects_a_stale_save() {
        // A fingerprint that omits absent optional includes would silently change the draft's base.
        let original = "include \"optional.kdl\" optional=true\n";
        let fixture = Fixture::new(original);
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        fixture.write("optional.kdl", "layout { gaps 44 }\n");
        let before = fixture.files();
        assert!(document.save_fragment("layout { gaps 20 }\n").is_err());
        assert_eq!(fs::read(&fixture.root).unwrap(), original.as_bytes());
        assert_eq!(fixture.files(), before);
    }

    #[test]
    fn invalid_fragments_preserve_source_and_create_no_backup_or_partial_files() {
        // Syntax-only validation would accept unknown keys, bad ranges, and invalid regular expressions.
        let original = "layout { gaps 10 }\n";
        let fixture = Fixture::new(original);
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        for invalid in [
            "layout { gaps -1 }",
            "input { focus-delay-ms -20 }",
            "layout { mystery 3 }",
            "layout { gaps 20 }\nlayout { gaps 30 }",
            "layout { gaps 20 }\nwindow-rule { open-floating true }\nlayout { gaps 30 }",
            "window-rule { match app-id=\"(\" }",
            "layout { gaps 20",
            "}\nlayout { gaps 20 }",
            "// control\0\nlayout { gaps 20 }",
        ] {
            assert!(
                document.save_fragment(invalid).is_err(),
                "accepted {invalid:?}"
            );
            assert_eq!(fs::read(&fixture.root).unwrap(), original.as_bytes());
            assert_eq!(fixture.files(), vec![fixture.root.clone()]);
        }
        assert_eq!(document.config.layout.inner_gaps, 10.0);
    }

    #[test]
    fn load_reports_production_validation_errors_from_included_files() {
        // Treating included text as opaque would accept this invalid effective config.
        let fixture = Fixture::new("include \"broken.kdl\"\n");
        fixture.write("broken.kdl", "layout { gaps -20 }\n");
        let error = SettingsDocument::load(&fixture.root).err().unwrap();
        assert!(format!("{error:#}").contains("broken.kdl"), "{error:#}");
    }

    #[test]
    fn fragments_resolve_new_includes_relative_to_the_original_config_directory() {
        // Validating relative to a staging directory or cwd makes the new include unavailable.
        let fixture = Fixture::new("// root\n");
        fixture.write("parts/new.kdl", "input { focus { focus-delay-ms 412 } }\n");
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        document
            .save_fragment("include \"parts/new.kdl\"\n")
            .unwrap();
        assert_eq!(document.config.input.focus_delay_ms, 412);
        assert_eq!(
            decode::decode_file(&fixture.root)
                .config
                .input
                .focus_delay_ms,
            412
        );
    }

    #[test]
    fn selected_root_rule_replacement_preserves_neighbors_comments_and_included_rules() {
        // Searching text for braces or indexing effective rules would select the comment or included rule.
        let before = concat!(
            "// \u{5de5}\u{5177} before rules\r\n",
            "/- window-rule { match app-id=\"disabled\"; open-floating true }\r\n",
            "window-rule { match title=r#\"literal [}] [{]\"#; open-floating true } // first\r\n",
            "include \"external.kdl\"\r\n",
            "// keep second's introduction\r\n",
            "window-rule /* } comment */ {\r\n",
            "    match app-id=\"selected\"\r\n",
            "    default-column-width { fixed 640 }\r\n",
            "} ; // keep second's end\r\n",
            "window-rule { match app-id=\"last\"; opacity 0.5 }\r\n"
        );
        let old_rule = concat!(
            "window-rule /* } comment */ {\r\n",
            "    match app-id=\"selected\"\r\n",
            "    default-column-width { fixed 640 }\r\n",
            "}"
        );
        let new_rule = "window-rule { match app-id=\"selected\"; open-floating true }";
        let fixture = Fixture::new(before);
        let included = "window-rule { match app-id=\"external\"; open-floating false }\n";
        fixture.write("external.kdl", included);
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        let rules = document.root_rules().unwrap();
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[1].ordinal, 1);
        assert_eq!(rules[1].raw, old_rule);
        assert!(rules[1].summary.contains("selected"));

        document.replace_root_rule(1, new_rule).unwrap();

        assert_eq!(
            fs::read(&fixture.root).unwrap(),
            before.replacen(old_rule, new_rule, 1).as_bytes()
        );
        assert_eq!(
            fs::read(fixture.dir.join("external.kdl")).unwrap(),
            included.as_bytes()
        );
        assert_eq!(document.root_rules().unwrap()[1].raw, new_rule);
        let reloaded = decode::decode_file(&fixture.root);
        assert!(!reloaded.has_errors(), "{:?}", reloaded.issues);
        assert_eq!(reloaded.config.window_rules.len(), 4);
        assert_eq!(reloaded.config.window_rules[2].open_floating, Some(true));
    }

    #[test]
    fn rule_summaries_show_legacy_nested_matches_and_exclusions() {
        // Calling a restricted rule "All applications" hides its real targeting in the editor.
        let fixture = Fixture::new(concat!(
            "window-rule { match { class-name \"Calculator\" }; open-floating true }\n",
            "window-rule { exclude title=\"Private\"; opacity 0.5 }\n"
        ));
        let document = SettingsDocument::load(&fixture.root).unwrap();
        let rules = document.root_rules().unwrap();
        assert!(
            rules[0].summary.contains("Calculator"),
            "{}",
            rules[0].summary
        );
        assert!(rules[1].summary.contains("Private"), "{}", rules[1].summary);
        assert!(rules[1].summary.contains("except"), "{}", rules[1].summary);
    }

    #[test]
    fn invalid_rule_replacements_leave_the_root_unchanged() {
        // Accepting an unrelated or extra top-level node can silently change neighboring settings.
        let original = "window-rule { match app-id=\"keep\"; open-floating false }\n";
        let fixture = Fixture::new(original);
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        for invalid in [
            "layout { gaps 22 }",
            "window-rule {}\nwindow-rule {}",
            "window-rule { match app-id=\"(\" }",
            "window-rule { open-floating maybe }",
            "window-rule { open-floating true } // \0",
            "",
        ] {
            assert!(
                document.replace_root_rule(0, invalid).is_err(),
                "accepted {invalid:?}"
            );
            assert_eq!(fs::read(&fixture.root).unwrap(), original.as_bytes());
            assert_eq!(fixture.files(), vec![fixture.root.clone()]);
        }
        assert!(document.replace_root_rule(1, "window-rule {}").is_err());
    }

    #[test]
    fn a_new_root_rule_is_editable_after_saving_a_fragment() {
        // Placing newly created common rules in an external override would make them disappear from the editor.
        let fixture = Fixture::new("layout { gaps 10 }\n");
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        document
            .save_fragment("window-rule { match app-id=\"new\"; open-floating true }\n")
            .unwrap();
        assert_eq!(document.root_rules().unwrap().len(), 1);
        document
            .replace_root_rule(
                0,
                "window-rule { match app-id=\"new\"; open-floating false }",
            )
            .unwrap();
        assert_eq!(document.config.window_rules[0].open_floating, Some(false));
    }

    #[test]
    fn mixed_fragments_keep_new_rules_root_editable_in_effective_source_order() {
        // A whole mixed fragment include hides created rules from Applications; regrouping includes reorders rules.
        let original =
            "layout { gaps 10 }\nwindow-rule { match app-id=\"existing\"; opacity 0.5 }\n";
        let fixture = Fixture::new(original);
        let external = "window-rule { match app-id=\"external\"; open-floating true }\n";
        fixture.write("external.kdl", external);
        let mut document = SettingsDocument::load(&fixture.root).unwrap();

        document
            .save_changes(
                concat!(
                    "window-rule { match app-id=\"before\"; open-floating true }\n",
                    "layout { inner-gaps 29 }\n",
                    "include \"external.kdl\"\n",
                    "window-rule { match app-id=\"after\"; open-floating true }\n",
                    "input { mod-key \"super\" }\n"
                ),
                &[],
            )
            .unwrap();

        assert!(fs::read(&fixture.root)
            .unwrap()
            .starts_with(original.as_bytes()));
        let root_rules = document.root_rules().unwrap();
        assert_eq!(root_rules.len(), 3);
        assert!(root_rules[1].summary.contains("before"));
        assert!(root_rules[2].summary.contains("after"));
        assert_eq!(document.config.layout.inner_gaps, 29.0);
        assert_eq!(document.config.input.mod_key, "super");
        assert_eq!(document.config.window_rules.len(), 4);
        document
            .replace_root_rule(
                2,
                "window-rule { match app-id=\"after\"; open-floating false }",
            )
            .unwrap();
        assert_eq!(document.config.window_rules[1].open_floating, Some(true));
        assert_eq!(document.config.window_rules[2].open_floating, Some(true));
        assert_eq!(document.config.window_rules[3].open_floating, Some(false));
        assert_eq!(
            fs::read(fixture.dir.join("external.kdl")).unwrap(),
            external.as_bytes()
        );
    }

    #[test]
    fn common_rule_patching_preserves_matches_advanced_properties_and_neighboring_comments() {
        // Rebuilding a common rule from three UI fields discards advanced matching, effects, and comments.
        let raw = concat!(
            "(custom)window-rule {\r\n",
            "    match app-id=r#\"^\u{5de5}\u{5177}$\"#; // keep match\r\n",
            "    exclude title=\"Private\"; // keep exclude\r\n",
            "    /* advanced } { */ opacity 0.77\r\n",
            "    (owned)open-floating false // keep floating explanation\r\n",
            "    open-on-workspace \"old\" // keep placement explanation\r\n",
            "    default-column-width { fixed 640 } // keep width explanation\r\n",
            "    min-width 300\r\n",
            "}"
        );
        let fixture = Fixture::new(format!(
            "// header\r\n{raw}\r\n// neighbor\r\nwindow-rule {{ opacity 0.4 }}\r\n"
        ));
        let mut document = SettingsDocument::load(&fixture.root).unwrap();

        let updated = update_rule_properties(raw, "open-floating true\nopen-on-workspace \"chat\"\ndefault-column-width { proportion 0.6 }\n").unwrap();

        for kept in [
            "(custom)window-rule",
            "match app-id=r#\"^\u{5de5}\u{5177}$\"#; // keep match\r\n",
            "exclude title=\"Private\"; // keep exclude\r\n",
            "/* advanced } { */ opacity 0.77\r\n",
            "// keep floating explanation\r\n",
            "// keep placement explanation\r\n",
            "// keep width explanation\r\n",
            "min-width 300\r\n",
        ] {
            assert!(updated.contains(kept), "lost {kept:?}: {updated}");
        }
        document.replace_root_rule(0, &updated).unwrap();
        let rule = &document.config.window_rules[0];
        assert_eq!(rule.open_floating, Some(true));
        assert_eq!(rule.open_on_workspace.as_deref(), Some("chat"));
        assert_eq!(
            rule.default_column_width,
            Some(Some(crate::config::SizeSpec::Proportion(0.6)))
        );
        assert_eq!(rule.opacity, Some(0.77));
        assert_eq!(rule.min_width, Some(300));
        assert!(document
            .text()
            .starts_with("// header\r\n(custom)window-rule"));
        assert!(document
            .text()
            .ends_with("\r\n// neighbor\r\nwindow-rule { opacity 0.4 }\r\n"));
    }

    #[test]
    fn common_rule_patching_can_clear_owned_properties_and_rejects_unowned_edits() {
        // Empty/inherit fields must remove old common values; unsupported field fragments must not mutate advanced source.
        let raw = "window-rule { match app-id=\"keep\"; open-floating true; open-on-workspace \"old\"; default-column-width { fixed 640 }; opacity 0.7 }";
        let cleared = update_rule_properties(raw, "").unwrap();
        let fixture = Fixture::new(&cleared);
        let document = SettingsDocument::load(&fixture.root).unwrap();
        let rule = &document.config.window_rules[0];
        assert_eq!(rule.open_floating, None);
        assert_eq!(rule.open_on_workspace, None);
        assert_eq!(rule.default_column_width, None);
        assert_eq!(rule.opacity, Some(0.7));
        for unowned in [
            "opacity 0.1",
            "match app-id=\"changed\"",
            "include \"other.kdl\"",
            "open-floating maybe",
            "default-column-width { fixed \"wide\" }",
        ] {
            assert!(
                update_rule_properties(raw, unowned).is_err(),
                "accepted {unowned}"
            );
        }
    }

    #[test]
    fn combined_changes_validate_and_commit_layout_and_multiple_selected_rules_together() {
        // Sequential per-page saves can leave an intermediate config and stale rule ordinals.
        let original = concat!(
            "layout { gaps 10 }\r\n",
            "window-rule { match app-id=\"first\"; open-floating false } // keep one\r\n",
            "window-rule { match app-id=\"second\"; opacity 0.5 } // keep two\r\n"
        );
        let fixture = Fixture::new(original);
        let mut document = SettingsDocument::load(&fixture.root).unwrap();

        document
            .save_changes(
                "layout { inner-gaps 29 }\n",
                &[
                    (
                        0,
                        "window-rule { match app-id=\"first\"; open-floating true; opacity 0.7 }"
                            .to_owned(),
                    ),
                    (
                        1,
                        "window-rule { match app-id=\"second\"; opacity 0.9 }".to_owned(),
                    ),
                ],
            )
            .unwrap();

        let reloaded = decode::decode_file(&fixture.root);
        assert!(!reloaded.has_errors(), "{:?}", reloaded.issues);
        assert_eq!(reloaded.config.layout.inner_gaps, 29.0);
        assert_eq!(reloaded.config.layout.outer_gaps, 10.0);
        assert_eq!(reloaded.config.window_rules[0].open_floating, Some(true));
        assert_eq!(reloaded.config.window_rules[1].opacity, Some(0.9));
        let saved = decode::read_config_text(&fixture.root).unwrap();
        assert!(saved.contains("} // keep one\r\n"));
        assert!(saved.contains("} // keep two\r\n"));
        assert_eq!(
            fs::read(document.last_backup_path().unwrap()).unwrap(),
            original.as_bytes()
        );
        assert_eq!(
            fixture
                .files()
                .iter()
                .filter(|path| path.extension().is_some_and(|ext| ext == "bak"))
                .count(),
            1
        );
    }

    #[test]
    fn combined_changes_reject_an_invalid_rule_without_saving_the_valid_layout() {
        // Saving general fields before validating Applications would partially apply an invalid draft.
        let original = "layout { gaps 10 }\nwindow-rule { open-floating false }\n";
        let fixture = Fixture::new(original);
        let mut document = SettingsDocument::load(&fixture.root).unwrap();

        assert!(document
            .save_changes(
                "layout { gaps 29 }\n",
                &[(
                    0,
                    "window-rule { match app-id=\"(\"; open-floating true }".to_owned()
                ),]
            )
            .is_err());

        assert_eq!(fs::read(&fixture.root).unwrap(), original.as_bytes());
        assert_eq!(fixture.files(), vec![fixture.root.clone()]);
        assert_eq!(document.config.layout.inner_gaps, 10.0);
        assert_eq!(document.config.window_rules[0].open_floating, Some(false));
    }

    #[test]
    fn rule_replacement_also_rejects_stale_included_configuration() {
        // Rule editing must use the same include conflict protection as scalar saves.
        let original = "include \"base.kdl\"\nwindow-rule { open-floating true }\n";
        let fixture = Fixture::new(original);
        let base = fixture.write("base.kdl", "layout { gaps 10 }\n");
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        fs::write(base, "layout { gaps 20 }\n").unwrap();
        let before = fixture.files();
        assert!(document
            .replace_root_rule(0, "window-rule { open-floating false }")
            .is_err());
        assert_eq!(fs::read(&fixture.root).unwrap(), original.as_bytes());
        assert_eq!(fixture.files(), before);
    }

    #[test]
    fn saving_preserves_utf8_bom_and_both_utf16_encodings() {
        // Normalizing to UTF-8 silently rewrites all original bytes, even if decoded text looks unchanged.
        let text = "// \u{8a2d}\u{5b9a} \u{1f30d}\r\nlayout { gaps 8 }\r\n";
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(text.as_bytes());
        let mut utf16_le = vec![0xFF, 0xFE];
        let mut utf16_be = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            utf16_le.extend_from_slice(&unit.to_le_bytes());
            utf16_be.extend_from_slice(&unit.to_be_bytes());
        }
        for original in [utf8_bom, utf16_le, utf16_be] {
            let fixture = Fixture::new(&original);
            let mut document = SettingsDocument::load(&fixture.root).unwrap();
            document.save_fragment("layout { gaps 17 }\n").unwrap();
            assert!(fs::read(&fixture.root).unwrap().starts_with(&original));
            assert_eq!(
                fs::read(document.last_backup_path().unwrap()).unwrap(),
                original
            );
            assert_eq!(
                decode::decode_file(&fixture.root).config.layout.inner_gaps,
                17.0
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn atomic_replacement_failure_keeps_the_original_and_cleans_unreferenced_files() {
        // Falling back to truncate/write after ReplaceFile fails destroys the loaded preimage.
        use std::os::windows::fs::OpenOptionsExt;

        let original = "layout { gaps 10 }\n";
        let fixture = Fixture::new(original);
        let mut document = SettingsDocument::load(&fixture.root).unwrap();
        let held_reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&fixture.root)
            .unwrap();

        assert!(document.save_fragment("layout { gaps 20 }\n").is_err());

        assert_eq!(fs::read(&fixture.root).unwrap(), original.as_bytes());
        assert_eq!(document.config.layout.inner_gaps, 10.0);
        for file in fixture.files() {
            if file != fixture.root {
                assert_eq!(fs::read(file).unwrap(), original.as_bytes());
            }
        }
        drop(held_reader);
    }
}
