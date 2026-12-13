//! A small blocking HTTP client for the drivers that talk to HTTP APIs
//! (ClickHouse, Cloudflare D1, BigQuery, Snowflake) and for the AI
//! assistant's providers, plus a mock server for their tests.

use std::{
    io::{BufRead as _, BufReader},
    time::Duration,
};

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
        Self::with_tls(None, true).expect("the default TLS setup")
    }

    /// A client that trusts the certificate authority in `root_pem` (a
    /// server's own, such as Elasticsearch's self-signed one) instead of the
    /// usual ones, or, without `verify`, any certificate at all.
    pub fn with_tls(root_pem: Option<&[u8]>, verify: bool) -> Result<Self> {
        let mut tls = ureq::tls::TlsConfig::builder().disable_verification(!verify);
        if let Some(pem) = root_pem {
            let root = ureq::tls::Certificate::from_pem(pem).context("reading the CA file")?;
            tls = tls.root_certs(ureq::tls::RootCerts::new_with_certs(&[root]));
        }
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(600)))
            .user_agent("TableMinus")
            .tls_config(tls.build())
            .build()
            .into();
        Ok(Self { agent })
    }

    /// A request of any `method`, with `body` (JSON unless `headers` say
    /// otherwise) when there is one. A GET with a body, which some APIs
    /// take, goes out with it.
    pub fn send(&self, method: &str, url: &str, headers: &[(&str, &str)], body: Option<&str>) -> Result<Response> {
        let what = || format!("{method} {}", host(url));
        let typed = headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-type"));
        macro_rules! go {
            ($request:expr) => {{
                let mut request = $request;
                for (name, value) in headers {
                    request = request.header(*name, *value);
                }
                if body.is_some() && !typed {
                    request = request.header("Content-Type", "application/json");
                }
                read(request.send(body.unwrap_or_default()).with_context(what)?)
            }};
        }
        macro_rules! bare {
            ($request:expr) => {{
                let mut request = $request;
                for (name, value) in headers {
                    request = request.header(*name, *value);
                }
                read(request.call().with_context(what)?)
            }};
        }
        match (method.to_ascii_uppercase().as_str(), body) {
            ("POST", _) => go!(self.agent.post(url)),
            ("PUT", _) => go!(self.agent.put(url)),
            ("PATCH", _) => go!(self.agent.patch(url)),
            ("GET", Some(_)) => go!(self.agent.get(url).force_send_body()),
            ("DELETE", Some(_)) => go!(self.agent.delete(url).force_send_body()),
            ("GET", None) => bare!(self.agent.get(url)),
            ("DELETE", None) => bare!(self.agent.delete(url)),
            ("HEAD", _) => bare!(self.agent.head(url)),
            (other, _) => anyhow::bail!("unknown HTTP method {other}"),
        }
    }

    /// GET `url` into the file `to`, telling `progress` the bytes so far
    /// and, when the server says, how many in all. Redirects are followed;
    /// a slow link may take as long as it needs.
    pub fn download(&self, url: &str, to: &std::path::Path, progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<()> {
        use std::io::{Read as _, Write as _};
        let what = || format!("GET {}", host(url));
        let request = self.agent.get(url).config().timeout_global(None).timeout_recv_body(None).build();
        let mut response = request.call().with_context(what)?;
        let status = response.status().as_u16();
        anyhow::ensure!((200..300).contains(&status), "{} answered {status}", what());
        let total = (response.headers().get("content-length"))
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        let mut reader = response.body_mut().with_config().limit(BODY_LIMIT).reader();
        let mut file = std::fs::File::create(to).with_context(|| format!("creating {}", to.display()))?;
        let mut buffer = vec![0; 64 * 1024];
        let mut done = 0;
        loop {
            let read = reader.read(&mut buffer).with_context(what)?;
            if read == 0 {
                break;
            }
            file.write_all(&buffer[..read])?;
            done += read as u64;
            progress(done, total);
        }
        file.flush()?;
        if let Some(total) = total {
            anyhow::ensure!(done == total, "{} stopped at {done} of {total} bytes", what());
        }
        Ok(())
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

    /// POST `body` and hand each line of a successful response to `line`
    /// as it arrives, as server-sent events come; `line` returns false to
    /// stop reading. A response that failed comes back whole, in `text`.
    pub fn post_json_lines(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &Value,
        line: &mut dyn FnMut(&str) -> bool,
    ) -> Result<Response> {
        let mut request = self.agent.post(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.send_json(body).with_context(|| format!("POST {}", host(url)))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return read(response);
        }
        let headers = header_list(&response);
        let reader = BufReader::new(response.body_mut().as_reader());
        for text in reader.lines() {
            let text = text.with_context(|| format!("reading from {}", host(url)))?;
            if !line(&text) {
                break;
            }
        }
        Ok(Response { status, headers, text: String::new() })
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

fn header_list(response: &ureq::http::Response<ureq::Body>) -> Vec<(String, String)> {
    response
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str().to_string(), value.to_str().unwrap_or_default().to_string()))
        .collect()
}

fn read(mut response: ureq::http::Response<ureq::Body>) -> Result<Response> {
    let status = response.status().as_u16();
    let headers = header_list(&response);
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

    #[test]
    fn sends_any_method_with_or_without_a_body() {
        let server = mock::Server::start(|request| (200, format!("{{\"got\": {:?}}}", request.body)));
        let http = Http::new();
        let url = format!("{}/idx/_search", server.url());
        assert!(http.send("get", &url, &[], Some("{\"size\": 1}")).unwrap().ok());
        http.send("PUT", &url, &[("Content-Type", "application/x-ndjson")], Some("{}\n")).unwrap();
        http.send("DELETE", &url, &[], None).unwrap();
        assert!(http.send("BREW", &url, &[], None).is_err());
        let seen: Vec<_> = server
            .requests()
            .iter()
            .map(|r| (r.method.clone(), r.body.clone(), r.header("content-type").map(String::from)))
            .collect();
        assert_eq!(seen[0], ("GET".into(), "{\"size\": 1}".into(), Some("application/json".into())));
        assert_eq!(seen[1], ("PUT".into(), "{}\n".into(), Some("application/x-ndjson".into())));
        assert_eq!(seen[2], ("DELETE".into(), String::new(), None));
        assert!(Http::with_tls(Some(b"not a certificate"), true).is_err());
    }

    #[test]
    fn downloads_into_a_file_as_it_comes() {
        let body = "x".repeat(200_000);
        let sent = body.clone();
        let server = mock::Server::start(move |request| match request.url.as_str() {
            "/missing" => (404, "no".into()),
            _ => (200, sent.clone()),
        });
        let dir = std::env::temp_dir().join(format!("tm-http-download-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("got.bin");
        let http = Http::new();
        let mut seen = Vec::new();
        http.download(&format!("{}/file", server.url()), &file, &mut |done, total| seen.push((done, total))).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), body);
        // The mock server sends it chunked, with no length to report.
        assert_eq!(seen.last().map(|(done, _)| *done), Some(200_000));
        assert!(seen.len() > 1, "{seen:?}");
        let err = http.download(&format!("{}/missing", server.url()), &file, &mut |_, _| {}).unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn streams_lines_and_stops_when_asked() {
        let server = mock::Server::start(|request| match request.url.as_str() {
            "/fail" => (401, r#"{"error": "no key"}"#.to_string()),
            _ => (200, "data: 1\n\ndata: 2\ndata: 3\n".to_string()),
        });
        let http = Http::new();
        let mut seen = Vec::new();
        let response = http
            .post_json_lines(&format!("{}/s", server.url()), &[], &serde_json::json!({}), &mut |line| {
                seen.push(line.to_string());
                line != "data: 2"
            })
            .unwrap();
        assert!(response.ok());
        assert_eq!(seen, ["data: 1", "", "data: 2"]);

        let failed = http
            .post_json_lines(&format!("{}/fail", server.url()), &[], &serde_json::json!({}), &mut |_| true)
            .unwrap();
        assert_eq!((failed.status, failed.text.as_str()), (401, r#"{"error": "no key"}"#));
    }
}
