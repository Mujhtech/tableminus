//! AWS for the Athena and DynamoDB drivers: credentials, and calls to the
//! services' JSON APIs signed with Signature Version 4.
//!
//! Credentials come from the connection (an access key ID and secret),
//! else from a profile in `~/.aws/credentials` (or one whose
//! `credential_process` prints them, as `aws configure export-credentials`
//! and most sign-in helpers do), else from the environment
//! (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`).

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context as _, Result, bail};
use hmac::{Hmac, Mac as _};
use serde_json::Value as Json;
use sha2::{Digest as _, Sha256};
use tm_core::ConnectionConfig;
use tm_http::{Http, truncate};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

/// A service's JSON API in one region, signed as one identity.
pub struct Aws {
    http: Http,
    /// `dynamodb`, `athena`: the name requests are signed for.
    service: String,
    region: String,
    /// Where requests go: the region's endpoint, or one set (DynamoDB
    /// Local, a test server).
    endpoint: String,
    credentials: Credentials,
    /// `application/x-amz-json-1.0` or `1.1`.
    json_version: &'static str,
    /// `DynamoDB_20120810`, `AmazonAthena`: what each action's target
    /// starts with.
    target_prefix: &'static str,
}

/// The connection's region, as set, else as the profile or the
/// environment says.
pub fn region(config: &ConnectionConfig) -> Result<String> {
    let set = config.option("region").trim();
    if !set.is_empty() {
        return Ok(set.to_string());
    }
    let profile = profile_name(config);
    let from_file = dirs::home_dir()
        .and_then(|home| std::fs::read_to_string(home.join(".aws/config")).ok())
        .and_then(|text| {
            let section = if profile == "default" { "default".to_string() } else { format!("profile {profile}") };
            ini(&text).remove(&section)?.remove("region")
        });
    from_file
        .or_else(|| std::env::var("AWS_REGION").ok())
        .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
        .filter(|region| !region.is_empty())
        .context("set the AWS region (us-east-1, eu-west-1, …)")
}

fn profile_name(config: &ConnectionConfig) -> String {
    let set = config.option("profile").trim();
    if !set.is_empty() {
        return set.to_string();
    }
    std::env::var("AWS_PROFILE").ok().filter(|p| !p.is_empty()).unwrap_or_else(|| "default".into())
}

/// The connection's credentials, wherever they come from (see the module).
pub fn credentials(config: &ConnectionConfig) -> Result<Credentials> {
    if !config.user.trim().is_empty() {
        if config.password.is_empty() {
            bail!("an access key ID needs its secret access key");
        }
        return Ok(Credentials {
            access_key: config.user.trim().into(),
            secret_key: config.password.clone(),
            // Short-lived keys come from a profile, whose file holds the token.
            session_token: None,
        });
    }
    let profile = profile_name(config);
    if let Some(home) = dirs::home_dir()
        && let Some(found) = from_profile(&home, &profile)?
    {
        return Ok(found);
    }
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    if let (Some(access_key), Some(secret_key)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return Ok(Credentials { access_key, secret_key, session_token: env("AWS_SESSION_TOKEN") });
    }
    bail!(
        "no AWS credentials: give an access key, or a profile in ~/.aws with keys or a credential_process \
         (for SSO, `credential_process = aws configure export-credentials --profile NAME --format process`)"
    )
}

/// A profile's keys from `~/.aws/credentials`, or what its
/// `credential_process` (in either file) prints.
fn from_profile(home: &Path, profile: &str) -> Result<Option<Credentials>> {
    let read = |file: &str| std::fs::read_to_string(home.join(".aws").join(file)).map(|t| ini(&t)).unwrap_or_default();
    let mut credentials = read("credentials");
    let mut config = read("config");
    let section = if profile == "default" { "default".to_string() } else { format!("profile {profile}") };
    let mut entries = credentials.remove(profile).unwrap_or_default();
    for (key, value) in config.remove(&section).unwrap_or_default() {
        entries.entry(key).or_insert(value);
    }
    if let (Some(access_key), Some(secret_key)) = (entries.get("aws_access_key_id"), entries.get("aws_secret_access_key")) {
        return Ok(Some(Credentials {
            access_key: access_key.clone(),
            secret_key: secret_key.clone(),
            session_token: entries.get("aws_session_token").cloned(),
        }));
    }
    let Some(process) = entries.get("credential_process") else {
        return Ok(None);
    };
    // The AWS CLI runs it through the system's shell too.
    let (shell, flag) = if cfg!(windows) { ("cmd", "/C") } else { ("/bin/sh", "-c") };
    let output = tm_core::process::command(shell)
        .arg(flag)
        .arg(process)
        .output()
        .with_context(|| format!("running the profile {profile}'s credential_process"))?;
    if !output.status.success() {
        bail!(
            "the profile {profile}'s credential_process failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let printed: Json = serde_json::from_slice(&output.stdout).context("reading credential_process's JSON")?;
    let field = |name: &str| printed[name].as_str().map(String::from);
    match (field("AccessKeyId"), field("SecretAccessKey")) {
        (Some(access_key), Some(secret_key)) => {
            Ok(Some(Credentials { access_key, secret_key, session_token: field("SessionToken") }))
        }
        _ => bail!("the profile {profile}'s credential_process printed no AccessKeyId and SecretAccessKey"),
    }
}

/// An INI file's sections, each `key = value`.
fn ini(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            current = name.trim().to_string();
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            sections.entry(current.clone()).or_default().insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    sections
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// The `Authorization` header for a POST to `/` of `host`, with these
/// headers (lower-case names, `host` and `x-amz-date` among them) and body.
pub fn sign(
    credentials: &Credentials,
    region: &str,
    service: &str,
    amz_date: &str,
    headers: &BTreeMap<String, String>,
    body: &str,
) -> String {
    let date = &amz_date[..8];
    let canonical_headers: String = headers.iter().map(|(name, value)| format!("{name}:{}\n", value.trim())).collect();
    let signed: Vec<&str> = headers.keys().map(String::as_str).collect();
    let signed = signed.join(";");
    let request = format!("POST\n/\n\n{canonical_headers}\n{signed}\n{}", sha256(body.as_bytes()));
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", sha256(request.as_bytes()));
    let key = ["aws4_request"].iter().fold(
        hmac(&hmac(&hmac(format!("AWS4{}", credentials.secret_key).as_bytes(), date), region), service),
        |key, part| hmac(&key, part),
    );
    let signature = hex(&hmac(&key, &to_sign));
    format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}", credentials.access_key)
}

impl Aws {
    /// DynamoDB, as `config` says (an `endpoint` option for DynamoDB Local).
    pub fn dynamodb(config: &ConnectionConfig) -> Result<Self> {
        Self::from_config(config, "dynamodb", "1.0", "DynamoDB_20120810")
    }

    /// Athena, as `config` says.
    pub fn athena(config: &ConnectionConfig) -> Result<Self> {
        Self::from_config(config, "athena", "1.1", "AmazonAthena")
    }

    fn from_config(
        config: &ConnectionConfig,
        service: &str,
        json_version: &'static str,
        target_prefix: &'static str,
    ) -> Result<Self> {
        let endpoint = config.option("endpoint").trim().trim_end_matches('/');
        // A local endpoint takes any keys; it still wants some signature.
        let local = !endpoint.is_empty() && endpoint.starts_with("http://");
        let credentials = match credentials(config) {
            Err(_) if local => Credentials { access_key: "local".into(), secret_key: "local".into(), session_token: None },
            other => other?,
        };
        let region = match region(config) {
            Err(_) if local => "us-east-1".into(),
            other => other?,
        };
        let endpoint = match endpoint.is_empty() {
            true => format!("https://{service}.{region}.amazonaws.com"),
            false => endpoint.to_string(),
        };
        Ok(Self::new(service, &region, &endpoint, credentials, json_version, target_prefix))
    }

    pub fn new(
        service: &str,
        region: &str,
        endpoint: &str,
        credentials: Credentials,
        json_version: &'static str,
        target_prefix: &'static str,
    ) -> Self {
        let json_version = if json_version == "1.0" { "application/x-amz-json-1.0" } else { "application/x-amz-json-1.1" };
        Self {
            http: Http::new(),
            service: service.into(),
            region: region.into(),
            endpoint: endpoint.trim_end_matches('/').into(),
            credentials,
            json_version,
            target_prefix,
        }
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    /// Call `action` (`ListTables`, `StartQueryExecution`…) with `body`:
    /// its JSON, or the error AWS gave.
    pub fn call(&self, action: &str, body: &Json) -> Result<Json> {
        let body = body.to_string();
        let host = self.endpoint.split_once("://").map_or(self.endpoint.as_str(), |(_, rest)| rest);
        let host = host.split('/').next().unwrap_or(host);
        let amz_date = jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string();
        let mut headers = BTreeMap::from([
            ("content-type".to_string(), self.json_version.to_string()),
            ("host".to_string(), host.to_string()),
            ("x-amz-date".to_string(), amz_date.clone()),
            ("x-amz-target".to_string(), format!("{}.{action}", self.target_prefix)),
        ]);
        if let Some(token) = &self.credentials.session_token {
            headers.insert("x-amz-security-token".into(), token.clone());
        }
        let authorization = sign(&self.credentials, &self.region, &self.service, &amz_date, &headers, &body);
        let mut sent: Vec<(&str, &str)> =
            headers.iter().filter(|(name, _)| *name != "host").map(|(n, v)| (n.as_str(), v.as_str())).collect();
        sent.push(("authorization", &authorization));
        let response = self.http.post_text(&format!("{}/", self.endpoint), &sent, &body)?;
        if !response.ok() {
            let said: Option<Json> = serde_json::from_str(&response.text).ok();
            let kind = said
                .as_ref()
                .and_then(|s| s["__type"].as_str())
                .map(|t| t.rsplit('#').next().unwrap_or(t).to_string());
            let message = said.as_ref().and_then(|s| s["message"].as_str().or(s["Message"].as_str()).map(String::from));
            match (kind, message) {
                (Some(kind), Some(message)) => bail!("{message} ({kind})"),
                (_, Some(message)) => bail!("{message}"),
                (Some(kind), None) => bail!("{kind}"),
                _ => bail!("HTTP {}: {}", response.status, truncate(&response.text, 500)),
            }
        }
        if response.text.trim().is_empty() {
            return Ok(Json::Object(Default::default()));
        }
        response.json()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tm_http::mock::Server;

    fn example() -> Credentials {
        Credentials {
            access_key: "AKIDEXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        }
    }

    /// AWS's SigV4 test suite's `post-vanilla` request, and the signing
    /// key of its documentation's worked example.
    #[test]
    fn signs_as_aws_does() {
        let vanilla = BTreeMap::from([
            ("host".to_string(), "example.amazonaws.com".to_string()),
            ("x-amz-date".to_string(), "20150830T123600Z".to_string()),
        ]);
        assert_eq!(
            sign(&example(), "us-east-1", "service", "20150830T123600Z", &vanilla, ""),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, Signature=5da7c1a2acd57cee7505fc6676e4e544621c30862966e37dddb68e92efbe5d6b"
        );
        let headers = BTreeMap::from([
            ("content-type".to_string(), "application/x-amz-json-1.0".to_string()),
            ("host".to_string(), "dynamodb.us-east-1.amazonaws.com".to_string()),
            ("x-amz-date".to_string(), "20150830T123600Z".to_string()),
            ("x-amz-target".to_string(), "DynamoDB_20120810.ListTables".to_string()),
        ]);
        let auth = sign(&example(), "us-east-1", "dynamodb", "20150830T123600Z", &headers, "{}");
        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/dynamodb/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date;x-amz-target, Signature="
        ));
        // The worked example's key (20150830, us-east-1, iam).
        let key = ["aws4_request"].iter().fold(
            hmac(&hmac(&hmac(b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", "20150830"), "us-east-1"), "iam"),
            |key, part| hmac(&key, part),
        );
        assert_eq!(hex(&key), "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9");
        assert_eq!(sha256(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn profiles_and_their_processes_give_credentials() {
        let home = std::env::temp_dir().join(format!("tm-aws-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".aws")).unwrap();
        std::fs::write(
            home.join(".aws/credentials"),
            "[default]\naws_access_key_id = AKIA1\naws_secret_access_key = s1\n\n# work\n[work]\naws_access_key_id=AKIA2\naws_secret_access_key=s2\naws_session_token=t2\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".aws/config"),
            "[profile sso]\ncredential_process = echo '{\"Version\": 1, \"AccessKeyId\": \"ASIA3\", \"SecretAccessKey\": \"s3\", \"SessionToken\": \"t3\"}'\nregion = eu-west-1\n[profile broken]\ncredential_process = false\n",
        )
        .unwrap();
        let found = |profile| from_profile(&home, profile);
        assert_eq!(found("default").unwrap().unwrap().access_key, "AKIA1");
        assert_eq!(found("work").unwrap().unwrap().session_token.as_deref(), Some("t2"));
        let sso = found("sso").unwrap().unwrap();
        assert_eq!((sso.access_key.as_str(), sso.session_token.as_deref()), ("ASIA3", Some("t3")));
        assert!(found("broken").unwrap_err().to_string().contains("credential_process failed"));
        assert_eq!(found("nobody").unwrap(), None);
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn calls_carry_their_target_and_signature_and_read_errors() {
        let server = Server::start(|request| match request.header("x-amz-target") {
            Some("DynamoDB_20120810.ListTables") => (200, json!({ "TableNames": ["Orders"] }).to_string()),
            _ => (
                400,
                json!({ "__type": "com.amazonaws.dynamodb.v20120810#ResourceNotFoundException", "message": "Requested resource not found" })
                    .to_string(),
            ),
        });
        let aws = Aws::new("dynamodb", "us-east-1", server.url(), example(), "1.0", "DynamoDB_20120810");
        assert_eq!(aws.call("ListTables", &json!({})).unwrap()["TableNames"][0], "Orders");
        let error = aws.call("DescribeTable", &json!({ "TableName": "Nope" })).unwrap_err().to_string();
        assert_eq!(error, "Requested resource not found (ResourceNotFoundException)");
        let sent = &server.requests()[0];
        assert_eq!(sent.header("content-type"), Some("application/x-amz-json-1.0"));
        let auth = sent.header("authorization").unwrap();
        assert!(auth.contains("/us-east-1/dynamodb/aws4_request") && auth.contains("x-amz-target"), "{auth}");
        assert!(sent.header("x-amz-date").is_some_and(|d| d.len() == 16 && d.ends_with('Z')));
    }

    #[test]
    fn a_local_endpoint_needs_no_credentials() {
        let mut config = ConnectionConfig::new(tm_core::Driver::Sqlite);
        config.options.insert("endpoint".into(), "http://127.0.0.1:8000".into());
        config.options.insert("profile".into(), "tableminus-test-no-such-profile".into());
        let aws = Aws::dynamodb(&config).unwrap();
        assert_eq!((aws.endpoint.as_str(), aws.target_prefix), ("http://127.0.0.1:8000", "DynamoDB_20120810"));
        config.user = "AKIA9".into();
        assert!(credentials(&config).is_err(), "a key ID without its secret");
    }
}
