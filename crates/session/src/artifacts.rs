//! Durable session artifact store for large tool/MCP outputs folded out of model context.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{FileSessionStore, SessionResult};

const ARTIFACTS_DIR: &str = "artifacts";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionArtifactRecord {
    pub artifact_id: String,
    pub session_id: String,
    pub run_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub path: String,
    pub bytes: u64,
    pub lines: u64,
    pub sha256: String,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ArtifactSlice {
    pub artifact_id: String,
    pub total_bytes: u64,
    pub total_lines: u64,
    pub offset_line: usize,
    pub limit_lines: usize,
    pub returned_lines: usize,
    pub has_more: bool,
    pub content: String,
}

impl FileSessionStore {
    #[must_use]
    pub fn artifacts_dir(&self, session_id: &str) -> PathBuf {
        self.root.join(session_id).join(ARTIFACTS_DIR)
    }

    pub fn write_artifact(
        &self,
        session_id: &str,
        run_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        content: &str,
    ) -> SessionResult<SessionArtifactRecord> {
        validate_artifact_component(session_id, "session_id")?;
        let dir = self.artifacts_dir(session_id);
        fs::create_dir_all(&dir)?;

        let digest = format!("{:x}", Sha256::digest(content.as_bytes()));
        let safe_call = sanitize_artifact_id(tool_call_id);
        let short_hash = &digest[..12];
        let artifact_id = if safe_call.is_empty() {
            format!("art_{short_hash}")
        } else {
            format!("art_{safe_call}_{short_hash}")
        };

        let content_path = dir.join(format!("{artifact_id}.txt"));
        let meta_path = dir.join(format!("{artifact_id}.json"));
        fs::write(&content_path, content.as_bytes())?;

        let record = SessionArtifactRecord {
            artifact_id: artifact_id.clone(),
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            tool_call_id: tool_call_id.to_string(),
            tool_name: tool_name.to_string(),
            path: content_path.to_string_lossy().to_string(),
            bytes: content.len() as u64,
            lines: content.lines().count() as u64,
            sha256: digest,
            created_at_ms: now_ms(),
        };
        let meta_bytes = serde_json::to_vec_pretty(&record)?;
        fs::write(&meta_path, meta_bytes)?;
        Ok(record)
    }

    pub fn read_artifact_metadata(
        &self,
        session_id: &str,
        artifact_id: &str,
    ) -> SessionResult<SessionArtifactRecord> {
        validate_artifact_component(session_id, "session_id")?;
        validate_artifact_component(artifact_id, "artifact_id")?;
        let meta_path = self
            .artifacts_dir(session_id)
            .join(format!("{artifact_id}.json"));
        let raw = fs::read_to_string(meta_path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn read_artifact_slice(
        &self,
        session_id: &str,
        artifact_id: &str,
        offset_line: usize,
        limit_lines: usize,
    ) -> SessionResult<ArtifactSlice> {
        validate_artifact_component(session_id, "session_id")?;
        validate_artifact_component(artifact_id, "artifact_id")?;
        let content_path = self
            .artifacts_dir(session_id)
            .join(format!("{artifact_id}.txt"));
        let raw = fs::read_to_string(&content_path)?;
        Ok(slice_artifact_text(
            artifact_id,
            &raw,
            offset_line,
            limit_lines,
        ))
    }

    pub fn list_artifacts(&self, session_id: &str) -> SessionResult<Vec<SessionArtifactRecord>> {
        validate_artifact_component(session_id, "session_id")?;
        let dir = self.artifacts_dir(session_id);
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut records = Vec::new();
        for entry in fs::read_dir(dir)?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path)
                && let Ok(record) = serde_json::from_str::<SessionArtifactRecord>(&raw)
            {
                records.push(record);
            }
        }
        records.sort_by(|left, right| {
            left.created_at_ms
                .cmp(&right.created_at_ms)
                .then_with(|| left.artifact_id.cmp(&right.artifact_id))
        });
        Ok(records)
    }
}

#[must_use]
pub fn slice_artifact_text(
    artifact_id: &str,
    raw: &str,
    offset_line: usize,
    limit_lines: usize,
) -> ArtifactSlice {
    let limit = limit_lines.clamp(1, 2000);
    let all_lines: Vec<&str> = raw.lines().collect();
    let total_lines = all_lines.len();
    let start = offset_line.min(total_lines);
    let end = start.saturating_add(limit).min(total_lines);
    let returned = &all_lines[start..end];
    let numbered = returned
        .iter()
        .enumerate()
        .map(|(idx, line)| format!("{}: {line}", start + idx + 1))
        .collect::<Vec<_>>()
        .join("\n");
    ArtifactSlice {
        artifact_id: artifact_id.to_string(),
        total_bytes: raw.len() as u64,
        total_lines: total_lines as u64,
        offset_line: start,
        limit_lines: limit,
        returned_lines: returned.len(),
        has_more: end < total_lines,
        content: numbered,
    }
}

pub fn read_artifact_file_slice(
    path: impl AsRef<Path>,
    artifact_id: &str,
    offset_line: usize,
    limit_lines: usize,
) -> SessionResult<ArtifactSlice> {
    let raw = fs::read_to_string(path)?;
    Ok(slice_artifact_text(
        artifact_id,
        &raw,
        offset_line,
        limit_lines,
    ))
}

fn sanitize_artifact_id(raw: &str) -> String {
    raw.chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-')
        .take(32)
        .collect()
}

fn validate_artifact_component(value: &str, label: &str) -> SessionResult<()> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
    {
        return Err(format!("invalid {label}: {value}").into());
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
