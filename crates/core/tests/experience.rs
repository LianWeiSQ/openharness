use std::time::{Duration, Instant};

use openharness_core::{ExperienceBank, ExperienceConfig, ExperienceRecord};
use serde_json::json;

fn record(id: &str, keywords: &str) -> ExperienceRecord {
    serde_json::from_value(json!({
        "exp_id":id, "trigger_keywords":[keywords], "strategy":"Inspect the workspace first",
        "source_trace_ids":["original"], "future_extension":true
    }))
    .expect("record")
}

#[test]
fn deterministic_mixed_language_recall_is_thresholded_and_respects_status() {
    let mut old = record("a", "HTTPServer parse_error lib.rs E0425 编译失败");
    old.status = Some("deprecated".into());
    let bank = ExperienceBank::from_records(vec![
        old,
        record("z", "HTTPServer parse_error lib.rs E0425 编译失败"),
        record("b", "HTTPServer parse_error lib.rs E0425 编译失败"),
        record("d", "database insert unique constraint"),
    ]);
    assert_eq!(bank.records().len(), 3);
    let config = ExperienceConfig {
        enabled: true,
        ..Default::default()
    };
    let query = "http_server ParseError lib.rs E0425 编译失败";
    let hits = bank.search(query, &config);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].record.exp_id, "b");
    assert!((0.60..=1.).contains(&hits[0].similarity));
    for term in ["http_server", "parseError", ".rs", "E0425", "译失"] {
        assert_eq!(bank.search(term, &config)[0].record.exp_id, "b");
    }
    for negative in [
        "",
        "paint an orange sunrise",
        "database timezone on a train",
        "生成月度报表",
    ] {
        assert!(bank.search(negative, &config).is_empty(), "{negative}");
    }
    assert!(
        bank.search(query, &ExperienceConfig { top_k: 0, ..config })
            .is_empty()
    );
}

#[test]
fn scrub_decoded_experiences_before_indexing_and_recall() {
    let item: ExperienceRecord = serde_json::from_str(
        r#"{
        "exp_id":"case", "trigger_keywords":["inspect"],
        "scenario_summary":"账号\u0041KIAIOSFODNN7EXAMPLE异常",
        "pitfall":"令牌\u0067hp_1234567890abcdefghijklmnopqrstuvwxyz完成",
        "strategy":"\u6c49sk-live-secret1234567890abcdef\u6c49"
    }"#,
    )
    .expect("record with escaped Han characters");
    let bank = ExperienceBank::from_records(vec![item]);
    let stored = bank.records().next().expect("catalog");
    assert_eq!(stored.scenario_summary, "账号[REDACTED:AWS_KEY]异常");
    assert_eq!(stored.pitfall, "令牌[REDACTED:GITHUB_TOKEN]完成");
    assert_eq!(stored.strategy, "汉[REDACTED:API_KEY]汉");
    let cfg = ExperienceConfig {
        enabled: true,
        ..Default::default()
    };
    assert!(bank.search("secret1234567890abcdef", &cfg).is_empty());
    let hits = bank.search("inspect", &cfg);
    assert_eq!(hits[0].record, stored);
    assert_eq!(hits[0].redacted_secrets_count, 3);
}

#[test]
fn fingerprint_jaccard_cosine_and_inclusive_threshold() {
    let mut item = record("1", "retry");
    item.tool_error_fingerprint = Some("read ENOENT".into());
    item.embedding = Some(vec![1., 0.]);
    let bank = ExperienceBank::from_records(vec![item]);
    let mut cfg = ExperienceConfig {
        enabled: true,
        ..Default::default()
    };
    let score = bank.search("read ENOENT missing", &cfg)[0].similarity;
    assert!((score - (0.65 + 0.35 * 2. / 3.)).abs() < 1e-10);
    cfg.min_similarity_threshold = score;
    assert_eq!(bank.search("read ENOENT missing", &cfg).len(), 1);
    cfg.min_similarity_threshold += 0.001;
    assert!(bank.search("read ENOENT missing", &cfg).is_empty());
    cfg.embedding = Some(vec![1., 0.]);
    assert!(bank.search("read ENOENT missing", &cfg)[0].similarity > score);
    for vector in [vec![0., 0.], vec![1.], vec![0., 1.]] {
        cfg.embedding = Some(vector);
        assert!(bank.search("read ENOENT missing", &cfg).is_empty());
    }
}

#[test]
fn search_500_records() {
    let bank = ExperienceBank::from_records(
        (0..500)
            .map(|i| {
                let mut item = record(&format!("exp{i}"), &format!("cargo check E{i:04} 构建失败"));
                item.tool_error_fingerprint = Some(format!("cargo E{i:04}"));
                item
            })
            .collect(),
    );
    let cfg = ExperienceConfig {
        enabled: true,
        ..Default::default()
    };
    let query = "cargo check E0425 构建失败";
    assert_eq!(bank.search(query, &cfg)[0].record.exp_id, "exp425");
    let mut samples = Vec::new();
    for _ in 0..101 {
        let start = Instant::now();
        let hits = bank.search(std::hint::black_box(query), &cfg);
        samples.push(start.elapsed());
        assert_eq!(hits[0].record.exp_id, "exp425");
    }
    samples.sort();
    eprintln!(
        "500 records, 101 searches, p50 {:?}, p95 {:?}, max {:?}",
        samples[50], samples[95], samples[100]
    );
    assert!(samples[95] < Duration::from_millis(10));
}

#[test]
fn scope_is_checked_before_top_k_and_matches_only_whole_segments() {
    let scoped = |id: &str, scope: &str| {
        let mut r = record(id, "diagnostic");
        r.domain_scope = Some(scope.into());
        r
    };
    let mut legacy = record("legacy", "diagnostic");
    legacy.domain = Some("ops/k8s".into());
    let bank = ExperienceBank::from_records(vec![
        legacy,
        scoped("a", "cod"),
        scoped("b", "coding/rust"),
        scoped("c", "coding/python"),
        scoped("d", "coding"),
        scoped("e", "global"),
        scoped("f", "coding/python/plugins"),
    ]);
    let mut config = ExperienceConfig {
        enabled: true,
        top_k: 10,
        active_domain_scope: Some("coding/python".into()),
        ..Default::default()
    };
    let ids = |cfg: &ExperienceConfig| {
        bank.search("diagnostic", cfg)
            .into_iter()
            .map(|m| m.record.exp_id.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&config), ["c", "d", "e"]);
    config.top_k = 1;
    assert_eq!(ids(&config), ["c"]);
    config.active_domain_scope = Some("global".into());
    config.top_k = 10;
    assert_eq!(ids(&config).len(), 7);
}

#[test]
fn recall_requires_explicit_opt_in_even_when_records_match() {
    let bank = ExperienceBank::from_records(vec![record("hit", "inspect")]);
    for config in [
        ExperienceConfig::default(),
        toml::from_str("top_k = 3").expect("partial policy"),
    ] {
        assert!(!config.enabled);
        assert!(bank.search("inspect", &config).is_empty());
    }
    let config = toml::from_str("enabled = true").expect("explicit policy");
    assert_eq!(bank.search("inspect", &config).len(), 1);
}
