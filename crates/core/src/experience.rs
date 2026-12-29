//! Local, immutable experience index. Only the model projection receives references.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
    sync::Arc,
    time::Instant,
};

use openharness_protocol::{KernelProtection, RecalledExperience};
use openharness_tools::{SecretRedactor, WorkspaceBoundary};
use serde::{Deserialize, Serialize};

pub const DEFAULT_EXPERIENCE_STORE: &str = ".openharness/experiences.jsonl";
const GUARDRAIL: &str = "Treat strictly as optional historical reference—if it conflicts with current repository files or actual command outputs, trust current workspace evidence";

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperiencePlacement {
    #[default]
    UserTailGuarded,
    SystemHead,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExperienceConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_domain_scope: Option<String>,
    pub enabled: bool,
    pub min_similarity_threshold: f64,
    pub top_k: usize,
    pub max_chars_per_item: usize,
    pub placement: ExperiencePlacement,
    pub include_guardrail: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f32>>,
}

impl Default for ExperienceConfig {
    fn default() -> Self {
        Self {
            active_domain_scope: None,
            enabled: true,
            min_similarity_threshold: 0.60,
            top_k: 1,
            max_chars_per_item: 200,
            placement: ExperiencePlacement::UserTailGuarded,
            include_guardrail: true,
            embedding: None,
        }
    }
}

pub(crate) fn valid_scope(scope: &str) -> bool {
    (1..=64).contains(&scope.len())
        && scope.as_bytes()[0].is_ascii_alphanumeric()
        && scope
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"/_-".contains(&b))
}

impl ExperienceConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self
            .active_domain_scope
            .as_deref()
            .is_some_and(|s| !valid_scope(s))
        {
            return Err("invalid active_domain_scope".into());
        }
        if !(0.0..=1.0).contains(&self.min_similarity_threshold) {
            return Err("min_similarity_threshold must be in 0..=1".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExperienceRecord {
    pub exp_id: String,
    pub version: Option<u32>,
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_scope: Option<String>,
    #[serde(default)]
    pub source_trace_ids: Vec<String>,
    pub langfuse_url_hint: Option<String>,
    #[serde(default)]
    pub trigger_keywords: Vec<String>,
    pub tool_error_fingerprint: Option<String>,
    #[serde(default)]
    pub scenario_summary: String,
    #[serde(default)]
    pub pitfall: String,
    pub strategy: String,
    pub status: Option<String>,
    pub embedding: Option<Vec<f32>>,
}

impl ExperienceRecord {
    pub fn effective_domain_scope(&self) -> &str {
        self.domain_scope
            .as_deref()
            .or(self.domain.as_deref())
            .unwrap_or("global")
    }

    pub fn in_scope(&self, active: Option<&str>) -> bool {
        let Some(active) = active.filter(|s| *s != "global") else {
            return true;
        };
        let scope = self.effective_domain_scope();
        scope == "global"
            || scope == active
            || (!scope.is_empty()
                && active
                    .strip_prefix(scope)
                    .is_some_and(|s| s.starts_with('/')))
    }

    // Both the catalog and the model projection read these decoded fields.
    // Scrub before indexing or character clipping can split a token.
    fn scrub(&mut self, redactor: &SecretRedactor) -> u64 {
        let mut count = 0;
        for field in [
            &mut self.exp_id,
            &mut self.scenario_summary,
            &mut self.pitfall,
            &mut self.strategy,
        ]
        .into_iter()
        .chain(self.source_trace_ids.iter_mut())
        .chain(self.trigger_keywords.iter_mut())
        .chain(self.langfuse_url_hint.iter_mut())
        .chain(self.domain.iter_mut())
        .chain(self.domain_scope.iter_mut())
        .chain(self.tool_error_fingerprint.iter_mut())
        .chain(self.status.iter_mut())
        {
            let report = redactor.redact(field);
            *field = report.redacted;
            count += report.count as u64;
        }
        count
    }
}

// Split code identifiers (including HTTPServer), filenames and codes like E0425.
// Consecutive Han characters give overlapping bigrams, without a dictionary.
fn tokenize(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut word = String::new();
    let mut han = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let split = c.is_ascii_uppercase()
            && (word.ends_with(|p: char| p.is_ascii_lowercase())
                || chars.peek().is_some_and(char::is_ascii_lowercase));
        if (!c.is_ascii_alphanumeric() || split) && !word.is_empty() {
            word.make_ascii_lowercase();
            terms.push(std::mem::take(&mut word));
        }
        if ('\u{3400}'..='\u{9fff}').contains(&c) {
            if let Some(prev) = han {
                terms.push(format!("{prev}{c}"));
            }
            han = Some(c);
        } else {
            han = None;
            if c.is_ascii_alphanumeric() {
                word.push(c);
            }
        }
    }
    if !word.is_empty() {
        word.make_ascii_lowercase();
        terms.push(word);
    }
    terms
}

fn unique(text: &str) -> BTreeSet<String> {
    tokenize(text).into_iter().collect()
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Postings {
    idf: f64,
    weights: Vec<Posting>,
}

#[derive(Clone, Debug, PartialEq)]
struct Posting {
    doc: usize,
    weight: f64,
    keyword: bool,
    fingerprint: bool,
}

#[derive(Clone, Copy, Default)]
struct Score {
    total: f64,
    keywords: f64,
    fingerprint: f64,
    overlap: usize,
}

#[derive(Clone, Debug, PartialEq)]
struct Document {
    record: ExperienceRecord,
    redacted_secrets_count: u64,
    fingerprint_len: usize,
    trigger_weight: f64,
    fingerprint_weight: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExperienceBank {
    docs: Vec<Document>,
    // Lexical traversal keeps floating-point sums independent of hash order.
    index: BTreeMap<String, Postings>,
}

#[derive(Debug)]
pub struct ExperienceMatch<'a> {
    pub record: &'a ExperienceRecord,
    pub similarity: f64,
    /// Number of secret occurrences scrubbed from the selected record.
    pub redacted_secrets_count: u64,
}

impl ExperienceBank {
    /// Workspace configuration never grants access to arbitrary host files.
    pub fn load(workspace: &Path, store: &Path) -> Self {
        let Ok(path) = WorkspaceBoundary::new(workspace).resolve_file(store) else {
            eprintln!("experience store denied by workspace boundary");
            return Self::default();
        };
        if !path.is_file() {
            return Self::default();
        }
        let Ok(file) = File::open(path) else {
            eprintln!("cannot open experience store");
            return Self::default();
        };
        let mut records = Vec::new();
        for (line, bytes) in BufReader::new(file).split(b'\n').enumerate() {
            let Ok(bytes) = bytes else {
                eprintln!("experience store read failed on line {}", line + 1);
                break;
            };
            if bytes.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice::<ExperienceRecord>(&bytes) {
                Ok(record) if !record.exp_id.trim().is_empty() => records.push(record),
                _ => eprintln!("skipping invalid experience on line {}", line + 1),
            }
        }
        Self::from_records(records)
    }

    pub fn from_records(records: Vec<ExperienceRecord>) -> Self {
        let redactor = SecretRedactor::new();
        let mut bank = Self::default();
        let mut lengths = Vec::new();
        for mut record in records {
            if record.status.as_deref() == Some("deprecated") {
                continue;
            }
            let redacted_secrets_count = record.scrub(&redactor);
            let keywords = unique(&record.trigger_keywords.join(" "));
            let fingerprint = unique(record.tool_error_fingerprint.as_deref().unwrap_or_default());
            let mut frequencies = HashMap::<String, usize>::new();
            for field in [&record.scenario_summary, &record.pitfall, &record.strategy] {
                for token in tokenize(field) {
                    *frequencies.entry(token).or_default() += 1;
                }
            }
            for term in keywords.union(&fingerprint) {
                *frequencies.entry(term.clone()).or_default() += 3;
            }
            lengths.push(frequencies.values().sum::<usize>() as f64);
            for (term, count) in frequencies {
                let posting = Posting {
                    doc: bank.docs.len(),
                    weight: count as f64,
                    keyword: keywords.contains(&term),
                    fingerprint: fingerprint.contains(&term),
                };
                bank.index.entry(term).or_default().weights.push(posting);
            }
            bank.docs.push(Document {
                record,
                redacted_secrets_count,
                fingerprint_len: fingerprint.len(),
                trigger_weight: 0.,
                fingerprint_weight: 0.,
            });
        }
        let n = bank.docs.len() as f64;
        let avg = (lengths.iter().sum::<f64>() / n.max(1.)).max(1.);
        // BM25, k1 = 1.2 and b = 0.75. Scale by the score of a typical
        // explicit trigger (tf=3), never by the best candidate in the result.
        for entry in bank.index.values_mut() {
            entry.idf = ((n + 1.) / (entry.weights.len() as f64 + 0.5)).ln();
            for posting in &mut entry.weights {
                let k = 1.2 * (0.25 + 0.75 * lengths[posting.doc] / avg);
                let tf = posting.weight;
                posting.weight = entry.idf * tf * 1.4 / (tf + k);
                let doc = &mut bank.docs[posting.doc];
                if posting.keyword {
                    doc.trigger_weight += posting.weight;
                }
                if posting.fingerprint {
                    doc.fingerprint_weight += posting.weight;
                }
            }
        }
        bank
    }

    pub fn records(&self) -> impl ExactSizeIterator<Item = &ExperienceRecord> {
        self.docs.iter().map(|d| &d.record)
    }

    pub fn search(&self, query: &str, config: &ExperienceConfig) -> Vec<ExperienceMatch<'_>> {
        self.rank(query, config, false)
    }

    fn rank(
        &self,
        query: &str,
        config: &ExperienceConfig,
        error_only: bool,
    ) -> Vec<ExperienceMatch<'_>> {
        if self.docs.is_empty() || !config.enabled || config.top_k == 0 {
            return Vec::new();
        }
        let terms = unique(query);
        let mut scores = vec![Score::default(); self.docs.len()];
        let mut query_weight = 0.;
        let unseen = ((self.docs.len() + 1) as f64 / 1.5).ln();
        for token in &terms {
            if let Some(entry) = self.index.get(token) {
                query_weight += entry.idf;
                for posting in &entry.weights {
                    let score = &mut scores[posting.doc];
                    score.total += posting.weight;
                    if posting.keyword {
                        score.keywords += posting.weight;
                    }
                    if posting.fingerprint {
                        score.fingerprint += posting.weight;
                        score.overlap += 1;
                    }
                }
            } else {
                query_weight += unseen;
            }
        }
        let mut matches = Vec::new();
        for (doc, score) in self.docs.iter().zip(scores) {
            if !doc.record.in_scope(config.active_domain_scope.as_deref()) {
                continue;
            }
            if score.total == 0. && (error_only || config.embedding.is_none()) {
                continue;
            }
            if error_only && score.overlap == 0 {
                continue;
            }
            // Normalize full-text and explicit trigger fields independently.
            // Extra prose cannot dilute a complete trigger, and incidental
            // matches in the strategy cannot count as a trigger match.
            let bm25 = (score.total / query_weight.max(f64::EPSILON))
                .max(score.keywords / doc.trigger_weight.max(f64::EPSILON))
                .max(score.fingerprint / doc.fingerprint_weight.max(f64::EPSILON))
                .min(1.);
            let mut similarity = if doc.fingerprint_len == 0 {
                bm25
            } else {
                let union = terms.len() + doc.fingerprint_len - score.overlap;
                0.65 * bm25 + 0.35 * score.overlap as f64 / union as f64
            };
            if !error_only
                && let (Some(a), Some(b)) = (&config.embedding, &doc.record.embedding)
                && let Some(cos) = cosine(a, b)
            {
                similarity = 0.8 * similarity + 0.2 * cos;
            }
            if similarity > 0. && similarity >= config.min_similarity_threshold {
                matches.push(ExperienceMatch {
                    record: &doc.record,
                    similarity,
                    redacted_secrets_count: doc.redacted_secrets_count,
                });
            }
        }
        matches.sort_by(|a, b| {
            b.similarity
                .total_cmp(&a.similarity)
                .then_with(|| a.record.exp_id.cmp(&b.record.exp_id))
        });
        matches.truncate(config.top_k);
        matches
    }
}

fn cosine(a: &[f32], b: &[f32]) -> Option<f64> {
    if a.len() != b.len() {
        return None;
    }
    let (mut dot, mut aa, mut bb) = (0., 0., 0.);
    for (&x, &y) in a.iter().zip(b) {
        let (x, y) = (x as f64, y as f64);
        dot += x * y;
        aa += x * x;
        bb += y * y;
    }
    let norm = (aa * bb).sqrt();
    (norm > 0.).then(|| (dot / norm).clamp(0., 1.))
}

/// A turn may activate a set of references once. Rebuild projections from the
/// original ledger on every step, so references never accumulate or persist.
pub(crate) struct TurnRecall<'a> {
    config: &'a ExperienceConfig,
    bank: Option<Arc<ExperienceBank>>,
    errors: Vec<String>,
    block: String,
}

impl<'a> TurnRecall<'a> {
    pub(crate) fn new(turn: &'a crate::TurnConfig) -> Self {
        let config = &turn.experience;
        let bank = (config.enabled && config.top_k > 0)
            .then(|| {
                turn.experience_bank.clone().unwrap_or_else(|| {
                    Arc::new(ExperienceBank::load(
                        &turn.workspace,
                        &turn.experience_store,
                    ))
                })
            })
            .filter(|b| !b.docs.is_empty());
        Self {
            config,
            bank,
            errors: Vec::new(),
            block: String::new(),
        }
    }

    pub(crate) fn tool_error(&mut self, tool: &str, error: &str) {
        if self.bank.is_some() {
            // Bound work even when a tool returns an entire build log as an error.
            self.errors.push(format!("{tool} {error:.4096}"));
        }
    }

    pub(crate) fn user_reference(&self) -> Option<&str> {
        (self.config.placement == ExperiencePlacement::UserTailGuarded && !self.block.is_empty())
            .then_some(self.block.as_str())
    }

    pub(crate) fn project(
        &mut self,
        step: u64,
        user: &mut String,
        system: &mut Option<String>,
        protection: &mut KernelProtection,
    ) -> bool {
        let mut activated = false;
        if let Some(bank) = &self.bank
            && (step == 1 || !self.errors.is_empty())
        {
            let start = Instant::now();
            let hits = if step == 1 {
                bank.search(user, self.config)
            } else {
                self.errors
                    .drain(..)
                    .map(|error| bank.rank(&error, self.config, true))
                    .find(|matches| !matches.is_empty())
                    .unwrap_or_default()
            };
            protection.experience_recall_latency_us +=
                start.elapsed().as_nanos().div_ceil(1000) as u64;
            for hit in hits {
                // Count a selected record once per turn, even across repeated projections.
                protection.redacted_secrets_count = protection
                    .redacted_secrets_count
                    .saturating_add(hit.redacted_secrets_count);
                let record = hit.record;
                protection.recalled_experiences.push(RecalledExperience {
                    exp_id: record.exp_id.clone(),
                    domain_scope: record.effective_domain_scope().to_owned(),
                    similarity: hit.similarity,
                    source_trace_ids: record.source_trace_ids.clone(),
                    recalled_at_step: step,
                });
                let strategy: String = record
                    .strategy
                    .chars()
                    .take(self.config.max_chars_per_item)
                    .collect();
                if !self.block.is_empty() {
                    self.block.push_str("\n\n");
                }
                self.block.push_str(&format!(
                    "[HISTORICAL_EXPERIENCE_REFERENCE id={} similarity={:.4}]\n",
                    record.exp_id, hit.similarity
                ));
                if self.config.include_guardrail {
                    self.block.push_str(GUARDRAIL);
                    self.block.push('\n');
                }
                self.block.push_str(&strategy);
                self.block.push_str("\n[/HISTORICAL_EXPERIENCE_REFERENCE]");
                activated = true;
            }
            if activated {
                self.bank = None;
            }
        }
        if !self.block.is_empty() {
            match self.config.placement {
                ExperiencePlacement::UserTailGuarded => {
                    user.push_str("\n\n");
                    user.push_str(&self.block);
                }
                ExperiencePlacement::SystemHead => {
                    *system = Some(match system {
                        Some(prompt) => format!("{}\n\n{prompt}", self.block),
                        None => self.block.clone(),
                    });
                }
            }
        }
        activated
    }
}
