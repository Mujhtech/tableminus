//! A small blocking HTTP client for the drivers that talk to HTTP APIs
//! (ClickHouse, Cloudflare D1, BigQuery, Snowflake), plus a mock server for
//! their tests.

use std::time::Duration;

use anyhow::{Context as _, Result};
use serde_json::Value;

#[cfg(feature = "mock")]
pub mod mock;

/// Responses can be large result sets.
const BODY_LIMIT: u64 = 1 << 30;

pub struct Http {
    agent: ureq::Agent,
}

/// A response of any status: the drivers decide what an error looks like.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    /// Header names are lower case.
    pub headers: Vec<(String, String)>,
    pub text: String,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Result<Value> {
        serde_json::from_str(&self.text).with_context(|| {
            format!("HTTP {}: not JSON: {}", self.status, truncate(&self.text, 300))
        })
    }
}

pub fn truncate(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

impl Default for Http {
    fn default() -> Self {
        Self::new()
    }
}

impl Http {
    pub fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(600)))
            .user_agent("TableMinus")
            .build()
            .into();
        Self { agent }
    }

    pub fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Response> {
        let mut request = self.agent.get(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        read(request.call().with_context(|| format!("GET {}", host(url)))?)
    }

    pub fn post_json(&self, url: &str, headers: &[(&str, &str)], body: &Value) -> Result<Response> {
        let mut request = self.agent.post(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        read(request.send_json(body).with_context(|| format!("POST {}", host(url)))?)
    }

    pub fn post_text(&self, url: &str, headers: &[(&str, &str)], body: &str) -> Result<Response> {
        let mut request = self.agent.post(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        read(request.send(body).with_context(|| format!("POST {}", host(url)))?)
    }

    pub fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<Response> {
        let request = self.agent.post(url);
        read(
            request
                .send_form(form.iter().copied())
                .with_context(|| format!("POST {}", host(url)))?,
        )
    }
}

fn read(mut response: ureq::http::Response<ureq::Body>) -> Result<Response> {
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str().to_string(), value.to_str().unwrap_or_default().to_string()))
        .collect();
    let text = response
        .body_mut()
        .with_config()
        .limit(BODY_LIMIT)
        .read_to_string()?;
    Ok(Response { status, headers, text })
}

/// The host part of a URL, for error messages (no paths or query strings,
/// which can carry tokens).
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    rest.split(['/', '?']).next().unwrap_or(rest)
}

/// Percent-encode a query-string value.
pub fn encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(all(test, feature = "mock"))]
mod tests {
    use super::*;

    #[test]
    fn talks_to_the_mock_server() {
        let server = mock::Server::start(|request| {
            assert_eq!(request.header("authorization"), Some("Bearer t"));
            (200, format!("{{\"echo\": {}}}", request.body))
        });
        let http = Http::new();
        let response = http
            .post_json(&format!("{}/x?a=1", server.url()), &[("Authorization", "Bearer t")], &serde_json::json!({"q": 1}))
            .unwrap();
        assert!(response.ok());
        assert_eq!(response.json().unwrap()["echo"]["q"], 1);
        let requests = server.requests();
        assert_eq!((requests[0].method.as_str(), requests[0].url.as_str()), ("POST", "/x?a=1"));
        assert_eq!(encode("a b/é"), "a%20b%2F%C3%A9");
    }
}
