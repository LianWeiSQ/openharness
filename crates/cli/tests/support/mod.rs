use serde_json::json;
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

pub fn experience_snapshot(dir: &Path, policy: &str, records: &str) {
    fs::create_dir_all(dir).expect("snapshot");
    let files: Vec<_> = [
        ("policy.toml", "policy", policy),
        ("experiences.jsonl", "experiences", records),
    ]
    .into_iter()
    .map(|(path, role, data)| {
        fs::write(dir.join(path), data).expect("asset");
        json!({"path":path,"role":role,"bytes":data.len(),"sha256":format!("{:x}",Sha256::digest(data))})
    })
    .collect();
    let manifest = json!({
        "schema_version":"openharness.bundle.v2","bundle_id":"test","version":"1",
        "domain":"global","domain_scope":"global","parent_sha256":null,"preset":"guarded-fix",
        "issuer":"test","created_at_ms":1,"gate_summary":null,"files":files,
        "bundle_sha256":openharness_protocol::canonical_json_fingerprint(&json!(files))
    });
    fs::write(dir.join("manifest.json"), manifest.to_string()).expect("manifest");
}
