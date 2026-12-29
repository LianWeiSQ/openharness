//! Canonical workspace path & symlink jail with sensitive credential file protection.

use std::{
    collections::VecDeque,
    ffi::{OsStr, OsString},
    fmt, fs, io,
    path::{Component, Path, PathBuf},
};

use regex::Regex;
use serde::{Deserialize, Serialize};

const MAX_SYMLINK_HOPS: usize = 40;

const DEFAULT_SENSITIVE_FILENAMES: &[&str] = &[
    "kubeconfig",
    ".env",
    "auth.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    ".git-credentials",
    ".netrc",
    ".npmrc",
    ".pypirc",
];

const DEFAULT_SENSITIVE_EXTENSIONS: &[&str] = &[".kubeconfig", ".pem", ".key", ".p12", ".pfx"];

const DEFAULT_SENSITIVE_RELATIVE_PATHS: &[&str] = &[
    ".git/credentials",
    ".git/config",
    ".git/hooks",
    ".kube/config",
    "serviceaccount/token",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryErrorKind {
    PathEscape,
    SymlinkEscape,
    SymlinkLoop,
    SensitiveFileDenied,
    InvalidPath,
}

impl BoundaryErrorKind {
    #[must_use]
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::PathEscape => "workspace_path_escape",
            Self::SymlinkEscape => "workspace_symlink_escape",
            Self::SymlinkLoop => "workspace_symlink_loop",
            Self::SensitiveFileDenied => "sensitive_file_denied",
            Self::InvalidPath => "invalid_workspace_path",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoundaryError {
    pub kind: BoundaryErrorKind,
    pub message: String,
    pub requested_path: String,
}

impl BoundaryError {
    fn path_escape(requested: &Path) -> Self {
        let displayed = requested.display().to_string();
        Self {
            kind: BoundaryErrorKind::PathEscape,
            message: format!("Path escapes session root: {displayed}"),
            requested_path: displayed,
        }
    }

    fn symlink_escape(requested: &Path) -> Self {
        let displayed = requested.display().to_string();
        Self {
            kind: BoundaryErrorKind::SymlinkEscape,
            message: format!("Path escapes session root via symlink: {displayed}"),
            requested_path: displayed,
        }
    }

    fn symlink_loop(requested: &Path) -> Self {
        let displayed = requested.display().to_string();
        Self {
            kind: BoundaryErrorKind::SymlinkLoop,
            message: format!("Path contains too many symlink levels (possible loop): {displayed}"),
            requested_path: displayed,
        }
    }

    fn sensitive_file_denied(requested: &Path, matched_path: &str) -> Self {
        let displayed = requested.display().to_string();
        Self {
            kind: BoundaryErrorKind::SensitiveFileDenied,
            message: format!(
                "Access to sensitive credential file denied by workspace boundary: {matched_path} (error_code={})",
                BoundaryErrorKind::SensitiveFileDenied.as_code()
            ),
            requested_path: displayed,
        }
    }

    fn invalid_path(requested: &Path, reason: &str) -> Self {
        let displayed = requested.display().to_string();
        Self {
            kind: BoundaryErrorKind::InvalidPath,
            message: format!("Invalid workspace path ({reason}): {displayed}"),
            requested_path: displayed,
        }
    }
}

impl fmt::Display for BoundaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BoundaryError {}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WorkspaceBoundaryConfig {
    /// Block reads/writes of sensitive credential files (`.env`, `.env.*`,
    /// `auth.json`, `id_rsa`, `id_ed25519`, `*.pem`, `.git/credentials`, etc.).
    pub block_sensitive_files: bool,
    /// Explicit allowlist patterns (relative path or glob) permitted even when
    /// matching default sensitive patterns.
    pub allow_sensitive_patterns: Vec<String>,
    /// Additional sensitive patterns to deny beyond the built-in defaults.
    pub extra_sensitive_patterns: Vec<String>,
}

impl Default for WorkspaceBoundaryConfig {
    fn default() -> Self {
        Self {
            block_sensitive_files: true,
            allow_sensitive_patterns: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceBoundary {
    canonical_root: PathBuf,
    config: WorkspaceBoundaryConfig,
}

impl WorkspaceBoundary {
    #[must_use]
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self::with_config(root, WorkspaceBoundaryConfig::default())
    }

    #[must_use]
    pub fn with_config(root: impl AsRef<Path>, config: WorkspaceBoundaryConfig) -> Self {
        Self {
            canonical_root: canonicalize_root(root.as_ref()),
            config,
        }
    }

    #[must_use]
    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    #[must_use]
    pub fn config(&self) -> &WorkspaceBoundaryConfig {
        &self.config
    }

    /// Resolves `target` strictly inside the canonical workspace root, expanding
    /// every symlink component (including dangling symlinks and existing
    /// ancestor symlinks for new files) to prevent symlink escapes.
    pub fn resolve(&self, target: impl AsRef<Path>) -> Result<PathBuf, BoundaryError> {
        let (resolved, _) = self.resolve_physical(target.as_ref())?;
        Ok(resolved)
    }

    /// Resolves `target` inside the workspace jail and rejects sensitive
    /// credential files unless explicitly allowlisted.
    pub fn resolve_file(&self, target: impl AsRef<Path>) -> Result<PathBuf, BoundaryError> {
        let target_ref = target.as_ref();
        let (resolved, _) = self.resolve_physical(target_ref)?;
        self.check_sensitive(target_ref, &resolved)?;
        Ok(resolved)
    }

    /// Resolves an optional path (defaulting to the workspace root) and rejects
    /// direct access to sensitive credential files.
    pub fn resolve_optional(&self, target: Option<&str>) -> Result<PathBuf, BoundaryError> {
        match target {
            Some(raw) => {
                let target_path = Path::new(raw);
                let (resolved, _) = self.resolve_physical(target_path)?;
                if !resolved.is_dir() {
                    self.check_sensitive(target_path, &resolved)?;
                }
                Ok(resolved)
            }
            None => Ok(self.canonical_root.clone()),
        }
    }

    /// Returns true if `resolved` is a sensitive credential file blocked by
    /// this boundary's policy.
    #[must_use]
    pub fn is_sensitive_path(&self, resolved: &Path) -> bool {
        if !self.config.block_sensitive_files {
            return false;
        }
        let relative = self.relative_slash_path(resolved);
        let name = resolved
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or_default();
        self.matches_sensitive_rules(&relative, name)
    }

    fn check_sensitive(&self, requested: &Path, resolved: &Path) -> Result<(), BoundaryError> {
        if !self.config.block_sensitive_files {
            return Ok(());
        }
        let resolved_rel = self.relative_slash_path(resolved);
        let resolved_name = resolved
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or_default();
        if self.matches_sensitive_rules(&resolved_rel, resolved_name) {
            return Err(BoundaryError::sensitive_file_denied(
                requested,
                if resolved_rel.is_empty() {
                    resolved_name
                } else {
                    &resolved_rel
                },
            ));
        }

        // Also check the requested relative spelling when it differs (e.g. a
        // symlink alias or non-existent sensitive path target) unless the
        // canonical resolved path was explicitly allowlisted.
        if !self.is_explicitly_allowlisted(&resolved_rel, resolved_name) {
            let requested_rel = normalized_relative_slash_path(requested);
            let requested_name = requested
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or_default();
            if self.matches_sensitive_rules(&requested_rel, requested_name) {
                return Err(BoundaryError::sensitive_file_denied(
                    requested,
                    if requested_rel.is_empty() {
                        requested_name
                    } else {
                        &requested_rel
                    },
                ));
            }
        }
        Ok(())
    }

    fn matches_sensitive_rules(&self, relative: &str, name: &str) -> bool {
        if relative.is_empty() && name.is_empty() {
            return false;
        }
        if self.is_explicitly_allowlisted(relative, name) {
            return false;
        }
        let lower_rel = relative.to_ascii_lowercase();
        let lower_name = name.to_ascii_lowercase();

        if DEFAULT_SENSITIVE_FILENAMES.contains(&lower_name.as_str()) {
            return true;
        }
        if lower_name.starts_with(".env.") {
            return true;
        }
        if DEFAULT_SENSITIVE_EXTENSIONS
            .iter()
            .any(|ext| lower_name.ends_with(ext))
        {
            return true;
        }
        if lower_rel.starts_with(".git/hooks/") || lower_rel.contains("/.git/hooks/") {
            return true;
        }
        if DEFAULT_SENSITIVE_RELATIVE_PATHS
            .iter()
            .any(|pattern| lower_rel == *pattern || lower_rel.ends_with(&format!("/{pattern}")))
        {
            return true;
        }
        self.config
            .extra_sensitive_patterns
            .iter()
            .any(|pattern| pattern_matches_case_insensitive(pattern, &lower_rel, &lower_name))
    }

    fn is_explicitly_allowlisted(&self, relative: &str, name: &str) -> bool {
        let lower_rel = relative.to_ascii_lowercase();
        let lower_name = name.to_ascii_lowercase();
        self.config
            .allow_sensitive_patterns
            .iter()
            .any(|pattern| pattern_matches_case_insensitive(pattern, &lower_rel, &lower_name))
    }

    fn relative_slash_path(&self, resolved: &Path) -> String {
        resolved
            .strip_prefix(&self.canonical_root)
            .map(slash_path)
            .unwrap_or_else(|_| slash_path(resolved))
    }

    fn resolve_physical(&self, target: &Path) -> Result<(PathBuf, bool), BoundaryError> {
        if target.to_string_lossy().contains('\0') {
            return Err(BoundaryError::invalid_path(target, "contains NUL byte"));
        }

        let mut pending = VecDeque::new();
        let mut current = if target.is_absolute() {
            PathBuf::new()
        } else {
            self.canonical_root.clone()
        };
        push_components_back(&mut pending, target);

        let mut traversed_symlink = false;
        let mut symlink_hops = 0usize;

        while let Some(component) = pending.pop_front() {
            match component {
                OwnedComponent::Prefix(prefix) => current.push(prefix),
                OwnedComponent::RootDir => current.push(Component::RootDir.as_os_str()),
                OwnedComponent::ParentDir => {
                    pop_normal_component(&mut current);
                }
                OwnedComponent::Normal(segment) => {
                    current.push(&segment);
                    match fs::symlink_metadata(&current) {
                        Ok(metadata) if metadata.file_type().is_symlink() => {
                            traversed_symlink = true;
                            symlink_hops += 1;
                            if symlink_hops > MAX_SYMLINK_HOPS {
                                return Err(BoundaryError::symlink_loop(target));
                            }
                            let link_target = fs::read_link(&current).map_err(|error| {
                                BoundaryError::invalid_path(
                                    target,
                                    &format!("failed to read symlink: {error}"),
                                )
                            })?;
                            current.pop();
                            if link_target.is_absolute() {
                                current.clear();
                            }
                            push_components_front(&mut pending, &link_target);
                        }
                        Ok(_) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(_) => {}
                    }
                }
            }
        }

        let resolved = canonicalize_with_existing_ancestor(&current);
        if resolved == self.canonical_root || resolved.starts_with(&self.canonical_root) {
            Ok((resolved, traversed_symlink))
        } else if traversed_symlink {
            Err(BoundaryError::symlink_escape(target))
        } else {
            Err(BoundaryError::path_escape(target))
        }
    }
}

enum OwnedComponent {
    Prefix(OsString),
    RootDir,
    ParentDir,
    Normal(OsString),
}

fn push_components_back(queue: &mut VecDeque<OwnedComponent>, path: &Path) {
    for component in path.components() {
        if let Some(owned) = owned_component(component) {
            queue.push_back(owned);
        }
    }
}

fn push_components_front(queue: &mut VecDeque<OwnedComponent>, path: &Path) {
    let items = path
        .components()
        .filter_map(owned_component)
        .collect::<Vec<_>>();
    for item in items.into_iter().rev() {
        queue.push_front(item);
    }
}

fn owned_component(component: Component<'_>) -> Option<OwnedComponent> {
    match component {
        Component::Prefix(prefix) => {
            Some(OwnedComponent::Prefix(prefix.as_os_str().to_os_string()))
        }
        Component::RootDir => Some(OwnedComponent::RootDir),
        Component::CurDir => None,
        Component::ParentDir => Some(OwnedComponent::ParentDir),
        Component::Normal(part) => Some(OwnedComponent::Normal(part.to_os_string())),
    }
}

fn pop_normal_component(path: &mut PathBuf) {
    if matches!(path.components().next_back(), Some(Component::Normal(_))) {
        path.pop();
    }
}

fn canonicalize_root(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    canonicalize_with_existing_ancestor(&normalize_lexical(&absolute))
}

fn canonicalize_with_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    let mut tail = Vec::new();
    let mut cursor = path.to_path_buf();
    loop {
        if let Ok(canonical) = fs::canonicalize(&cursor) {
            let mut joined = canonical;
            for segment in tail.into_iter().rev() {
                joined.push(segment);
            }
            return joined;
        }
        let Some(name) = cursor.file_name().map(OsStr::to_os_string) else {
            return normalize_lexical(path);
        };
        tail.push(name);
        if !cursor.pop() {
            return normalize_lexical(path);
        }
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => pop_normal_component(&mut normalized),
            Component::Normal(part) => normalized.push(part),
            Component::RootDir | Component::Prefix(_) => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn normalized_relative_slash_path(path: &Path) -> String {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::ParentDir => {
                parts.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    parts.join("/")
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn pattern_matches_case_insensitive(pattern: &str, lower_rel: &str, lower_name: &str) -> bool {
    let cleaned = pattern
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        return false;
    }
    let target = if cleaned.contains('/') {
        lower_rel
    } else {
        lower_name
    };
    let regex_source = format!("^{}$", glob_pattern_to_regex(&cleaned));
    Regex::new(&regex_source)
        .map(|regex| regex.is_match(target))
        .unwrap_or(false)
}

fn glob_pattern_to_regex(pattern: &str) -> String {
    let mut regex = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' if chars.peek() == Some(&'*') => {
                let _ = chars.next();
                regex.push_str(".*");
            }
            '*' => regex.push_str("[^/]*"),
            '?' => regex.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '[' | ']' | '{' | '}' | '\\' => {
                regex.push('\\');
                regex.push(ch);
            }
            other => regex.push(other),
        }
    }
    regex
}
