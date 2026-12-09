//! Adding the server to agents' own settings: where each agent on this Mac
//! keeps its MCP servers, and adding, updating or removing TableMinus
//! there, with the server's token when it asks for one. Everything else in
//! those files stays as it was, in its order.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use serde_json::{Value, json};

/// The name the server goes by in agents' settings.
pub const NAME: &str = "tableminus";

/// An agent that can use the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Client {
    ClaudeCode,
    Codex,
    Cursor,
    Windsurf,
    /// GitHub Copilot, in VS Code and on the command line.
    Copilot,
    Gemini,
}

/// Where an agent stands with the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Nothing of it on this Mac.
    NotInstalled,
    /// Installed, without TableMinus among its servers.
    Missing,
    /// TableMinus is among its servers, at `url` (empty when the entry has
    /// none: one written by hand some other way), sending `token` when its
    /// entry has an `Authorization: Bearer` header.
    Added { url: String, token: Option<String> },
    /// Its settings can't be read or changed here: why.
    Unreadable(String),
}

impl Client {
    pub const ALL: [Client; 6] =
        [Client::ClaudeCode, Client::Codex, Client::Cursor, Client::Windsurf, Client::Copilot, Client::Gemini];

    pub fn label(self) -> &'static str {
        match self {
            Client::ClaudeCode => "Claude Code",
            Client::Codex => "Codex",
            Client::Cursor => "Cursor",
            Client::Windsurf => "Windsurf",
            Client::Copilot => "GitHub Copilot",
            Client::Gemini => "Gemini CLI",
        }
    }

    /// Its settings file, from the home folder.
    fn file(self) -> &'static str {
        match self {
            Client::ClaudeCode => ".claude.json",
            Client::Codex => ".codex/config.toml",
            Client::Cursor => ".cursor/mcp.json",
            Client::Windsurf => ".codeium/windsurf/mcp_config.json",
            Client::Copilot => ".copilot/mcp-config.json",
            Client::Gemini => ".gemini/settings.json",
        }
    }

    pub fn config_path(self, home: &Path) -> PathBuf {
        home.join(self.file())
    }

    /// Whether it is on this Mac: its folder in the home folder, or its app.
    pub fn installed(self, home: &Path) -> bool {
        let (folders, app): (&[&str], Option<&str>) = match self {
            Client::ClaudeCode => (&[".claude", ".claude.json"], None),
            Client::Codex => (&[".codex"], Some("Codex.app")),
            Client::Cursor => (&[".cursor"], Some("Cursor.app")),
            Client::Windsurf => (&[".codeium/windsurf"], Some("Windsurf.app")),
            Client::Copilot => (&[".copilot"], Some("Visual Studio Code.app")),
            Client::Gemini => (&[".gemini"], None),
        };
        folders.iter().any(|folder| home.join(folder).exists())
            || app.is_some_and(|app| {
                [Path::new("/Applications"), &home.join("Applications")].iter().any(|dir| dir.join(app).exists())
            })
    }

    /// When it starts using a server added to its settings.
    pub fn takes_effect(self) -> &'static str {
        match self {
            Client::ClaudeCode => "New Claude Code sessions can use it",
            Client::Codex => "New Codex sessions can use it",
            Client::Cursor => "Cursor picks it up; restart Cursor if it doesn't",
            Client::Windsurf => "Refresh Windsurf's MCP servers to use it",
            Client::Copilot => "Restart VS Code or Copilot to use it",
            Client::Gemini => "New Gemini CLI sessions can use it",
        }
    }

    /// The key of its servers in a JSON settings file, and the field of an
    /// entry that holds the URL. Each of these takes `headers` beside it.
    fn json_keys(self) -> Option<(&'static str, &'static str)> {
        match self {
            Client::ClaudeCode | Client::Cursor | Client::Copilot => Some(("mcpServers", "url")),
            Client::Windsurf => Some(("mcpServers", "serverUrl")),
            // `url` would be an SSE server's.
            Client::Gemini => Some(("mcpServers", "httpUrl")),
            Client::Codex => None,
        }
    }

    /// Its entry for a server at `url`, without headers.
    fn json_entry(self, url: &str) -> Value {
        match self {
            Client::ClaudeCode | Client::Copilot => json!({ "type": "http", "url": url }),
            Client::Cursor => json!({ "url": url }),
            Client::Windsurf => json!({ "serverUrl": url }),
            Client::Gemini => json!({ "httpUrl": url }),
            // Its TOML table holds the same.
            Client::Codex => json!({ "url": url }),
        }
    }

    /// What to add to its settings by hand.
    pub fn snippet(self, url: &str, token: Option<&str>) -> String {
        match self.json_keys() {
            Some((key, _)) => {
                let mut entry = self.json_entry(url);
                if let Some(token) = token {
                    entry["headers"] = json!({ AUTHORIZATION: format!("Bearer {token}") });
                }
                let snippet = json!({ key: { NAME: entry } });
                serde_json::to_string_pretty(&snippet).unwrap_or_default()
            }
            None => {
                let headers = token
                    .map(|token| format!("http_headers = {{ \"{AUTHORIZATION}\" = \"Bearer {token}\" }}\n"))
                    .unwrap_or_default();
                format!("[mcp_servers.{NAME}]\nurl = \"{url}\"\n{headers}")
            }
        }
    }

    pub fn status(self, home: &Path) -> Status {
        let missing = || if self.installed(home) { Status::Missing } else { Status::NotInstalled };
        let text = match fs::read_to_string(self.config_path(home)) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => return missing(),
            Err(err) => return Status::Unreadable(err.to_string()),
        };
        match self.read_entry(&text) {
            Ok(Some((url, token))) => Status::Added { url, token },
            Ok(None) => missing(),
            // The reason alone, without the parser's position.
            Err(err) => Status::Unreadable(err.to_string()),
        }
    }

    /// TableMinus's URL in settings `text`, and the token its entry sends,
    /// if it is there.
    fn read_entry(self, text: &str) -> Result<Option<(String, Option<String>)>> {
        let url = |entry: Option<&str>| entry.unwrap_or_default().to_string();
        match self.json_keys() {
            Some((key, field)) => {
                let settings = parse_json(text)?;
                Ok(settings.get(key).and_then(|servers| servers.get(NAME)).map(|entry| {
                    let headers = entry.get("headers").and_then(Value::as_object);
                    let authorization = headers
                        .and_then(|headers| headers.iter().find(|(name, _)| name.eq_ignore_ascii_case(AUTHORIZATION)))
                        .and_then(|(_, value)| value.as_str());
                    (url(entry.get(field).and_then(Value::as_str)), authorization.and_then(bearer_token))
                }))
            }
            None => {
                let settings = parse_toml(text)?;
                let entry = settings.get("mcp_servers").and_then(|servers| servers.get(NAME));
                Ok(entry.map(|entry| {
                    let headers = entry.get("http_headers").and_then(|headers| headers.as_table_like());
                    let authorization = headers
                        .and_then(|headers| headers.iter().find(|(name, _)| name.eq_ignore_ascii_case(AUTHORIZATION)))
                        .and_then(|(_, value)| value.as_str());
                    (url(entry.get("url").and_then(|url| url.as_str())), authorization.and_then(bearer_token))
                }))
            }
        }
    }

    /// Add TableMinus at `url` to its servers, or point its entry there,
    /// sending `token` (or no longer sending one). The entry's other fields
    /// and headers stay.
    pub fn add(self, home: &Path, url: &str, token: Option<&str>) -> Result<()> {
        self.edit(home, |text| match self.json_keys() {
            Some((key, _)) => {
                let mut settings = parse_json(text)?;
                let root = settings.as_object_mut().context("its settings aren't a JSON object")?;
                let servers = root.entry(key).or_insert_with(|| json!({}));
                let servers =
                    servers.as_object_mut().with_context(|| format!("its \"{key}\" isn't a JSON object"))?;
                let entry = servers.entry(NAME).or_insert_with(|| json!({}));
                let Value::Object(fields) = self.json_entry(url) else { unreachable!() };
                match entry.as_object_mut() {
                    Some(entry) => entry.extend(fields),
                    None => *entry = Value::Object(fields),
                }
                let entry = entry.as_object_mut().expect("an object");
                let mut headers = match entry.shift_remove("headers") {
                    Some(Value::Object(headers)) => headers,
                    _ => serde_json::Map::new(),
                };
                headers.retain(|name, _| !name.eq_ignore_ascii_case(AUTHORIZATION));
                if let Some(token) = token {
                    headers.insert(AUTHORIZATION.into(), format!("Bearer {token}").into());
                }
                if !headers.is_empty() {
                    entry.insert("headers".into(), Value::Object(headers));
                }
                write_json(&settings)
            }
            None => {
                let mut settings = parse_toml(text)?;
                let servers = settings.entry("mcp_servers").or_insert_with(|| {
                    // `[mcp_servers.tableminus]` alone, without an empty
                    // `[mcp_servers]` above it.
                    let mut table = toml_edit::Table::new();
                    table.set_implicit(true);
                    toml_edit::Item::Table(table)
                });
                let servers = servers.as_table_mut().context("its mcp_servers isn't a table")?;
                let entry = servers.entry(NAME).or_insert_with(|| {
                    let mut table = toml_edit::Table::new();
                    // A blank line from what comes before.
                    if !text.trim().is_empty() {
                        table.decor_mut().set_prefix("\n");
                    }
                    toml_edit::Item::Table(table)
                });
                let entry = entry.as_table_mut().context("its tableminus entry isn't a table")?;
                entry.insert("url", toml_edit::value(url));
                let mut headers = match entry.remove("http_headers") {
                    Some(item) => item.into_value().ok().and_then(|value| value.as_inline_table().cloned()),
                    None => None,
                }
                .unwrap_or_default();
                let named: Vec<String> = headers
                    .iter()
                    .map(|(name, _)| name.to_string())
                    .filter(|name| name.eq_ignore_ascii_case(AUTHORIZATION))
                    .collect();
                for name in named {
                    headers.remove(&name);
                }
                if let Some(token) = token {
                    headers.insert(AUTHORIZATION, format!("Bearer {token}").into());
                }
                if !headers.is_empty() {
                    entry.insert("http_headers", toml_edit::value(headers));
                }
                Ok(settings.to_string())
            }
        })
    }

    /// Take TableMinus out of its servers.
    pub fn remove(self, home: &Path) -> Result<()> {
        self.edit(home, |text| match self.json_keys() {
            Some((key, _)) => {
                let mut settings = parse_json(text)?;
                if let Some(servers) = settings.get_mut(key).and_then(Value::as_object_mut) {
                    servers.shift_remove(NAME);
                }
                write_json(&settings)
            }
            None => {
                let mut settings = parse_toml(text)?;
                if let Some(servers) = settings.get_mut("mcp_servers").and_then(|item| item.as_table_like_mut()) {
                    servers.remove(NAME);
                }
                Ok(settings.to_string())
            }
        })
    }

    /// Rewrite its settings file with `change`, which gets the file's text
    /// ("" when there is none).
    fn edit(self, home: &Path, change: impl FnOnce(&str) -> Result<String>) -> Result<()> {
        let path = self.config_path(home);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let text = change(&text)?;
        write_replacing(&path, &text).with_context(|| format!("writing {}", path.display()))
    }
}

/// The header an entry sends its token in.
const AUTHORIZATION: &str = "Authorization";

/// The token of an `Authorization` header's `Bearer TOKEN`.
fn bearer_token(authorization: &str) -> Option<String> {
    let (scheme, token) = authorization.trim().split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim().to_string()).filter(|token| !token.is_empty())
}

fn parse_json(text: &str) -> Result<Value> {
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    // Comments (JSONC) don't parse: better left alone than lost.
    serde_json::from_str(text).context("Its settings have comments or aren't JSON: add it by hand")
}

fn write_json(settings: &Value) -> Result<String> {
    Ok(serde_json::to_string_pretty(settings)? + "\n")
}

fn parse_toml(text: &str) -> Result<toml_edit::DocumentMut> {
    text.parse().context("Its config.toml doesn't parse: add it by hand")
}

/// Write `text` to `path` in one step, as the file's own owner and mode: a
/// reader sees the old file or the new one, never part of one.
fn write_replacing(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().context("no folder")?;
    fs::create_dir_all(dir)?;
    let name = path.file_name().context("no file name")?.to_string_lossy();
    let temp = dir.join(format!(".{name}.tableminus-{}", std::process::id()));
    fs::write(&temp, text)?;
    if let Ok(metadata) = fs::metadata(path) {
        fs::set_permissions(&temp, metadata.permissions())?;
    }
    fs::rename(&temp, path).inspect_err(|_| {
        fs::remove_file(&temp).ok();
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://127.0.0.1:59931/mcp";

    /// An empty home folder of its own.
    fn home(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("tm-clients-{name}-{}", std::process::id()));
        fs::remove_dir_all(&home).ok();
        fs::create_dir_all(&home).unwrap();
        home
    }

    #[test]
    fn each_agent_gets_its_own_shape_of_entry() {
        let home = home("shapes");
        for client in Client::ALL {
            client.add(&home, URL, None).unwrap();
            assert_eq!(client.status(&home), Status::Added { url: URL.into(), token: None }, "{client:?}");
        }
        let read = |client: Client| fs::read_to_string(client.config_path(&home)).unwrap();
        let json = |client: Client| serde_json::from_str::<Value>(&read(client)).unwrap();
        assert_eq!(json(Client::ClaudeCode)["mcpServers"][NAME], json!({ "type": "http", "url": URL }));
        assert_eq!(json(Client::Cursor)["mcpServers"][NAME], json!({ "url": URL }));
        assert_eq!(json(Client::Windsurf)["mcpServers"][NAME], json!({ "serverUrl": URL }));
        assert_eq!(json(Client::Copilot)["mcpServers"][NAME], json!({ "type": "http", "url": URL }));
        assert_eq!(json(Client::Gemini)["mcpServers"][NAME], json!({ "httpUrl": URL }));
        assert_eq!(read(Client::Codex), format!("[mcp_servers.{NAME}]\nurl = \"{URL}\"\n"));
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn the_rest_of_a_json_file_stays_in_its_order() {
        let home = home("json");
        let path = Client::ClaudeCode.config_path(&home);
        let before = r#"{"numStartups": 7, "mcpServers": {"other": {"command": "x"}}, "projects": {"/a": {}}}"#;
        fs::write(&path, before).unwrap();
        Client::ClaudeCode.add(&home, URL, None).unwrap();
        let after: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let keys: Vec<&String> = after.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["numStartups", "mcpServers", "projects"]);
        let servers: Vec<&String> = after["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(servers, ["other", NAME]);

        // Another port: the URL moves, a field added by hand stays.
        let mut edited = after.clone();
        edited["mcpServers"][NAME]["headers"] = json!({ "X": "1" });
        fs::write(&path, edited.to_string()).unwrap();
        Client::ClaudeCode.add(&home, "http://127.0.0.1:1/mcp", None).unwrap();
        let after: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after["mcpServers"][NAME]["url"], "http://127.0.0.1:1/mcp");
        assert_eq!(after["mcpServers"][NAME]["headers"], json!({ "X": "1" }));

        Client::ClaudeCode.remove(&home).unwrap();
        let after: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after["mcpServers"], json!({ "other": { "command": "x" } }));
        assert_eq!(Client::ClaudeCode.status(&home), Status::Missing);
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn a_token_goes_in_each_agents_headers_and_out_again() {
        let home = home("token");
        let token = "tm_0123abcd";
        for client in Client::ALL {
            client.add(&home, URL, Some(token)).unwrap();
            let added = Status::Added { url: URL.into(), token: Some(token.into()) };
            assert_eq!(client.status(&home), added, "{client:?}");
        }
        let read = |client: Client| fs::read_to_string(client.config_path(&home)).unwrap();
        let json = |client: Client| serde_json::from_str::<Value>(&read(client)).unwrap();
        let headers = json!({ "Authorization": format!("Bearer {token}") });
        assert_eq!(json(Client::ClaudeCode)["mcpServers"][NAME], json!({ "type": "http", "url": URL, "headers": headers }));
        assert_eq!(json(Client::Windsurf)["mcpServers"][NAME], json!({ "serverUrl": URL, "headers": headers }));
        assert_eq!(json(Client::Gemini)["mcpServers"][NAME], json!({ "httpUrl": URL, "headers": headers }));
        let codex = format!("[mcp_servers.{NAME}]\nurl = \"{URL}\"\nhttp_headers = {{ Authorization = \"Bearer {token}\" }}\n");
        assert_eq!(read(Client::Codex), codex);
        assert_eq!(Client::Codex.snippet(URL, Some(token)).replace("\"Authorization\"", "Authorization"), codex);

        // A header of its own stays; the token goes once there is none.
        let path = Client::Cursor.config_path(&home);
        let mut edited = json(Client::Cursor);
        edited["mcpServers"][NAME]["headers"]["X-Team"] = json!("db");
        fs::write(&path, edited.to_string()).unwrap();
        Client::Cursor.add(&home, URL, None).unwrap();
        assert_eq!(json(Client::Cursor)["mcpServers"][NAME], json!({ "url": URL, "headers": { "X-Team": "db" } }));
        assert_eq!(Client::Cursor.status(&home), Status::Added { url: URL.into(), token: None });
        Client::Codex.add(&home, URL, None).unwrap();
        assert_eq!(read(Client::Codex), format!("[mcp_servers.{NAME}]\nurl = \"{URL}\"\n"));
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn a_toml_file_keeps_its_comments_and_tables() {
        let home = home("toml");
        let path = Client::Codex.config_path(&home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let before = "# mine\nmodel = \"o4\"\n\n[mcp_servers.other]\ncommand = \"x\"\n";
        fs::write(&path, before).unwrap();
        Client::Codex.add(&home, URL, None).unwrap();
        let after = fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(before), "{after}");
        assert!(after.ends_with(&format!("[mcp_servers.{NAME}]\nurl = \"{URL}\"\n")), "{after}");
        Client::Codex.remove(&home).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn settings_with_comments_are_left_alone() {
        let home = home("jsonc");
        let path = Client::Gemini.config_path(&home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let before = "{\n  // mine\n  \"theme\": \"x\"\n}\n";
        fs::write(&path, before).unwrap();
        assert!(matches!(Client::Gemini.status(&home), Status::Unreadable(_)));
        assert!(Client::Gemini.add(&home, URL, None).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn an_agent_without_a_trace_is_not_installed() {
        let home = home("none");
        assert_eq!(Client::Gemini.status(&home), Status::NotInstalled);
        fs::create_dir_all(home.join(".gemini")).unwrap();
        assert_eq!(Client::Gemini.status(&home), Status::Missing);
        fs::remove_dir_all(&home).ok();
    }
}
