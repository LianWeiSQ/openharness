//! Bounded HTTP transport shared with the existing provider dependency.
//! Construct and use this blocking client only on the export worker.
use std::{io::Read, time::Duration};

use reqwest::{Url, blocking::Client, redirect::Policy};
use serde_json::Value;

pub fn valid_host(host: &str) -> bool {
    Url::parse(host).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

pub struct IngestionClient {
    client: Client,
    url: String,
}

impl IngestionClient {
    pub fn new(host: &str) -> Option<Self> {
        if !valid_host(host) {
            return None;
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_millis(750))
            .timeout(Duration::from_millis(1250))
            .build()
            .ok()?;
        Some(Self {
            client,
            url: format!("{}/api/public/ingestion", host.trim_end_matches('/')),
        })
    }

    /// A multi-status response can acknowledge only part of a batch.
    /// Discard response details, which may contain sensitive request data.
    pub fn accepted(&self, public: &str, secret: &str, batch: &[Vec<u8>]) -> Option<usize> {
        // The producer already serialized and bounded each event before enqueue.
        let mut body = br#"{"batch":["#.to_vec();
        for (index, event) in batch.iter().enumerate() {
            if index > 0 {
                body.push(b',');
            }
            body.extend_from_slice(event);
        }
        body.extend_from_slice(b"]}");
        let response = self
            .client
            .post(&self.url)
            .basic_auth(public, Some(secret))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        if response.status().as_u16() != 207 {
            return Some(batch.len());
        }
        let result: Value = serde_json::from_reader(response.take(64 * 1024)).ok()?;
        let errors = result.get("errors")?.as_array()?.len();
        Some(
            batch
                .len()
                .checked_sub(errors)?
                .min(result.get("successes")?.as_array()?.len()),
        )
    }
}
