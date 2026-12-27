//! Verify the manifest and load only the exact bytes that passed validation.
//! The digest provides integrity. Authenticating the issuer requires a trusted
//! distribution channel or separately pinned digest.
use crate::{ExperienceBank, ExperienceConfig, ExperienceRecord};
use openharness_protocol::canonical_json_fingerprint;
use openharness_tools::{CommandPolicy, WorkspaceBoundary};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path, PathBuf},
};

pub const BUNDLE_MANIFEST_SCHEMA_VERSION: &str = "openharness.bundle.v1";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleFileRole {
    Policy,
    Experiences,
    Rbac,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BundleFileEntry {
    pub path: String,
    pub role: BundleFileRole,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BundleManifestV1 {
    pub schema_version: String,
    pub bundle_id: String,
    pub version: String,
    pub domain: String,
    pub preset: Option<String>,
    pub issuer: String,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_summary: Option<serde_json::Value>,
    pub files: Vec<BundleFileEntry>,
    pub bundle_sha256: String,
}

#[derive(Clone, Debug)]
pub struct VerifiedAssetBundle {
    pub root: PathBuf,
    pub manifest: BundleManifestV1,
    pub command_policy: Option<openharness_tools::CommandPolicy>,
    pub experience_bank: Option<crate::ExperienceBank>,
    pub experience_config: Option<crate::ExperienceConfig>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BundleError {
    Io(String),
    InvalidManifest(String),
    UnsupportedSchema(String),
    UnsafeFilePath(String),
    ExecutableFileForbidden(String),
    ChecksumMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    BundleDigestMismatch {
        expected: String,
        actual: String,
    },
    InvalidPolicy(String),
}

impl std::fmt::Display for BundleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for BundleError {}
impl From<std::io::Error> for BundleError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    preset: Option<String>,
    command_policy: Option<CommandPolicy>,
    experience: Option<ExperienceConfig>,
}

fn text_file(boundary: &WorkspaceBoundary, name: &str) -> Result<Vec<u8>, BundleError> {
    let unsafe_path = || BundleError::UnsafeFilePath(name.into());
    let path = Path::new(name);
    if name.is_empty()
        || name.contains('\\')
        || !path.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(unsafe_path());
    }
    let resolved = boundary.resolve_file(path).map_err(|_| unsafe_path())?;
    if resolved != boundary.canonical_root().join(path) {
        return Err(unsafe_path());
    }
    let ext = resolved
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "sh" | "py" | "js" | "rb" | "pl" | "exe" | "so" | "dylib" | "bat" | "cmd" | "ps1" | "dll"
    ) {
        return Err(BundleError::ExecutableFileForbidden(name.into()));
    }
    let metadata = fs::symlink_metadata(&resolved)?;
    if !metadata.is_file() {
        return Err(unsafe_path());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 != 0 {
            return Err(BundleError::ExecutableFileForbidden(name.into()));
        }
    }
    Ok(fs::read(resolved)?)
}

impl VerifiedAssetBundle {
    pub fn load_and_verify(bundle_dir: &Path) -> Result<Self, BundleError> {
        let boundary = WorkspaceBoundary::new(bundle_dir);
        let bytes = text_file(&boundary, "manifest.json")?;
        let manifest: BundleManifestV1 = serde_json::from_slice(&bytes)
            .map_err(|_| BundleError::InvalidManifest("invalid manifest.json".into()))?;
        if manifest.schema_version != BUNDLE_MANIFEST_SCHEMA_VERSION {
            return Err(BundleError::UnsupportedSchema(manifest.schema_version));
        }
        let mut paths = BTreeSet::new();
        if manifest.files.is_empty()
            || manifest
                .files
                .iter()
                .any(|e| !paths.insert(Path::new(&e.path)) || e.path == "manifest.json")
        {
            return Err(BundleError::InvalidManifest(
                "empty or duplicate files".into(),
            ));
        }
        let actual = canonical_json_fingerprint(&serde_json::json!(manifest.files));
        if actual != manifest.bundle_sha256 {
            return Err(BundleError::BundleDigestMismatch {
                expected: manifest.bundle_sha256,
                actual,
            });
        }
        let mut preset = manifest.preset.clone();
        let mut policy = None;
        let mut config = None;
        let mut bank = None;
        let mut has_policy = false;
        for entry in &manifest.files {
            let data = text_file(&boundary, &entry.path)?;
            let actual = format!("{:x}", Sha256::digest(&data));
            if entry.bytes != data.len() as u64 || entry.sha256 != actual {
                return Err(BundleError::ChecksumMismatch {
                    path: entry.path.clone(),
                    expected: entry.sha256.clone(),
                    actual,
                });
            }
            let text = std::str::from_utf8(&data)
                .map_err(|_| BundleError::InvalidManifest("non-UTF8 file".into()))?;
            if text.contains('\0') || text.starts_with("#!") {
                return Err(BundleError::ExecutableFileForbidden(entry.path.clone()));
            }
            match entry.role {
                BundleFileRole::Policy if !has_policy && entry.path == "policy.toml" => {
                    has_policy = true;
                    let file: PolicyFile = toml::from_str(text)
                        .map_err(|_| BundleError::InvalidPolicy("invalid policy.toml".into()))?;
                    if file.preset.is_some() && preset.is_some() && preset != file.preset {
                        return Err(BundleError::InvalidPolicy("preset mismatch".into()));
                    }
                    preset = preset.or(file.preset);
                    policy = file.command_policy;
                    config = file.experience;
                    if let Some(c) = &config {
                        c.validate().map_err(BundleError::InvalidPolicy)?;
                    }
                }
                BundleFileRole::Experiences
                    if bank.is_none() && entry.path == "experiences.jsonl" =>
                {
                    let records = text
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .map(|line| {
                            serde_json::from_str::<ExperienceRecord>(line)
                                .ok()
                                .filter(|r| !r.exp_id.trim().is_empty())
                                .ok_or_else(|| {
                                    BundleError::InvalidManifest("invalid experience record".into())
                                })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    bank = Some(ExperienceBank::from_records(records));
                }
                BundleFileRole::Rbac
                    if entry.path.ends_with(".yaml") || entry.path.ends_with(".yml") => {}
                _ => {
                    return Err(BundleError::InvalidManifest(
                        "unexpected file for role".into(),
                    ));
                }
            }
        }
        if let Some(name) = preset.as_deref() {
            crate::scenario_preset(name).map_err(BundleError::InvalidPolicy)?;
        }
        let command_policy = CommandPolicy::for_configuration(preset.as_deref(), policy)
            .map_err(BundleError::InvalidPolicy)?;
        if has_policy && command_policy.is_none() {
            return Err(BundleError::InvalidPolicy("missing cluster policy".into()));
        }
        Ok(Self {
            root: boundary.canonical_root().to_owned(),
            manifest,
            command_policy,
            experience_bank: bank,
            experience_config: config,
        })
    }
}
