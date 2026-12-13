//! Tailscale, through its command-line tool: this machine's place on the
//! user's tailnet, and who is on the machine at another tailnet address.
//! The server opens to agents on the user's other machines with it
//! ([`crate::Tailnet`]).

use std::{
    io::Read as _,
    net::IpAddr,
    path::PathBuf,
    process::Stdio,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::Value;

/// How long the tool may take to answer.
const TIMEOUT: Duration = Duration::from_secs(5);

/// The `tailscale` tool.
pub struct Tailscale {
    path: PathBuf,
}

/// This machine on the tailnet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Me {
    /// Its IPv4 tailnet address.
    pub address: IpAddr,
    /// Its MagicDNS name (`mymac.tail1234.ts.net`) and host name (`mymac`).
    pub names: Vec<String>,
    /// The Tailscale login it is signed in with.
    pub login: String,
}

/// Who is on the machine at a tailnet address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    /// The machine's name: `homebox`.
    pub machine: String,
    /// The Tailscale login of its owner: `me@example.com`, or
    /// `tagged-devices` for a machine with tags instead.
    pub login: String,
}

impl Tailscale {
    /// The tool, wherever the app, Homebrew or the system's packages put it.
    pub fn find() -> Option<Tailscale> {
        let file = tm_core::process::program_file("tailscale");
        let mut places: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).map(|dir| dir.join(&file)).collect())
            .unwrap_or_default();
        if cfg!(target_os = "macos") {
            places.extend(
                ["/usr/local/bin/tailscale", "/opt/homebrew/bin/tailscale", "/Applications/Tailscale.app/Contents/MacOS/Tailscale"]
                    .map(PathBuf::from),
            );
        } else if cfg!(windows) {
            places.push(tm_core::process::program_files().join(r"Tailscale\tailscale.exe"));
        } else {
            places.extend(["/usr/bin/tailscale", "/usr/local/bin/tailscale"].map(PathBuf::from));
        }
        places.into_iter().find(|path| path.is_file()).map(|path| Tailscale { path })
    }

    /// This machine, when Tailscale is connected.
    pub fn me(&self) -> Result<Me> {
        me(&self.json(&["status", "--json", "--peers=false"])?)
    }

    /// Who is on the machine at `address`.
    pub fn whois(&self, address: IpAddr) -> Result<Peer> {
        peer(&self.json(&["whois", "--json", &address.to_string()])?)
    }

    fn json(&self, args: &[&str]) -> Result<Value> {
        let mut child = tm_core::process::command(&self.path)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("running {}", self.path.display()))?;
        let mut out = child.stdout.take().expect("piped");
        let reading = thread::spawn(move || {
            let mut text = String::new();
            out.read_to_string(&mut text).ok();
            text
        });
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() > deadline {
                child.kill().ok();
                child.wait().ok();
                bail!("tailscale {} didn't answer", args[0]);
            }
            thread::sleep(Duration::from_millis(10));
        };
        let text = reading.join().unwrap_or_default();
        if !status.success() {
            let mut err = String::new();
            child.stderr.take().map(|mut pipe| pipe.read_to_string(&mut err));
            bail!("tailscale {}: {}", args[0], err.lines().next().unwrap_or("failed").trim());
        }
        serde_json::from_str(&text).with_context(|| format!("reading tailscale {}", args[0]))
    }
}

/// This machine, from `tailscale status --json`.
fn me(status: &Value) -> Result<Me> {
    let state = status.get("BackendState").and_then(Value::as_str).unwrap_or_default();
    if state != "Running" {
        bail!("Tailscale isn't connected ({})", if state.is_empty() { "not running" } else { state });
    }
    let own = status.get("Self").ok_or_else(|| anyhow!("Tailscale didn't say who this machine is"))?;
    let addresses = own.get("TailscaleIPs").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let address = addresses
        .iter()
        .filter_map(|a| a.as_str()?.parse::<IpAddr>().ok())
        .find(IpAddr::is_ipv4)
        .ok_or_else(|| anyhow!("this machine has no tailnet address"))?;
    let dns = own.get("DNSName").and_then(Value::as_str).unwrap_or_default().trim_end_matches('.');
    let mut names = Vec::new();
    if !dns.is_empty() {
        names.push(dns.to_ascii_lowercase());
        names.push(dns.split('.').next().unwrap_or(dns).to_ascii_lowercase());
    }
    let user = own.get("UserID").map(|id| id.to_string()).unwrap_or_default();
    let login = status
        .pointer(&format!("/User/{user}/LoginName"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Tailscale didn't say who is signed in"))?
        .to_string();
    Ok(Me { address, names, login })
}

/// The machine and its owner, from `tailscale whois --json`.
fn peer(whois: &Value) -> Result<Peer> {
    let text = |path: &str| whois.pointer(path).and_then(Value::as_str).filter(|s| !s.is_empty());
    let machine = text("/Node/ComputedName")
        .or_else(|| text("/Node/Hostinfo/Hostname"))
        .or_else(|| text("/Node/Name").map(|name| name.split('.').next().unwrap_or(name)))
        .ok_or_else(|| anyhow!("Tailscale didn't name the machine"))?;
    let login = text("/UserProfile/LoginName").ok_or_else(|| anyhow!("Tailscale didn't say whose machine it is"))?;
    Ok(Peer { machine: machine.to_string(), login: login.to_string() })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn this_machine_is_known_only_when_connected() {
        let status = json!({
            "BackendState": "Running",
            "Self": {
                "DNSName": "MyMac.tail1234.ts.net.",
                "TailscaleIPs": ["fd7a:115c:a1e0::1", "100.101.102.103"],
                "UserID": 3313283499146660u64,
            },
            "User": { "3313283499146660": { "LoginName": "me@example.com" } },
        });
        assert_eq!(me(&status).unwrap(), Me {
            address: "100.101.102.103".parse().unwrap(),
            names: vec!["mymac.tail1234.ts.net".into(), "mymac".into()],
            login: "me@example.com".into(),
        });
        let stopped = json!({ "BackendState": "Stopped", "Self": status["Self"].clone(), "User": status["User"].clone() });
        assert_eq!(me(&stopped).unwrap_err().to_string(), "Tailscale isn't connected (Stopped)");
    }

    #[test]
    fn a_peer_is_its_machine_and_its_owner() {
        let whois = json!({
            "Node": { "Name": "homebox.tail1234.ts.net.", "ComputedName": "homebox" },
            "UserProfile": { "LoginName": "me@example.com", "DisplayName": "Me" },
        });
        assert_eq!(peer(&whois).unwrap(), Peer { machine: "homebox".into(), login: "me@example.com".into() });
        let unnamed = json!({ "Node": { "Name": "ci-1.tail1234.ts.net." }, "UserProfile": { "LoginName": "tagged-devices" } });
        assert_eq!(peer(&unnamed).unwrap(), Peer { machine: "ci-1".into(), login: "tagged-devices".into() });
        assert!(peer(&json!({ "Node": {} })).is_err());
    }
}
