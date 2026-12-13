//! SSH tunnels for database connections.
//!
//! A tunnel is a local port forward run by the system `ssh` client, so the
//! user's keys, agent, `~/.ssh/config` and known hosts all apply. The tunnel
//! closes when the [`Tunnel`] is dropped.
//!
//! Keys and the agent work as they do in a terminal. For a password (or a
//! key's passphrase), `ssh` asks a tiny askpass script, which answers from
//! an environment variable only that `ssh` process sees; the password is
//! never written to disk or put on a command line.

use std::{
    io::Read as _,
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use tm_core::SshConfig;

const READY_TIMEOUT: Duration = Duration::from_secs(15);

pub struct Tunnel {
    child: Child,
    local_port: u16,
}

impl Tunnel {
    /// Forward a free local port to `remote_host:remote_port` as seen from
    /// the SSH server, and wait until it accepts connections.
    pub fn open(ssh: &SshConfig, remote_host: &str, remote_port: u16) -> Result<Self> {
        Self::open_with(ssh, remote_host, remote_port, &[])
    }

    fn open_with(ssh: &SshConfig, remote_host: &str, remote_port: u16, extra: &[&str]) -> Result<Self> {
        let local_port = free_port()?;
        let mut command = command(ssh, local_port, remote_host, remote_port);
        // Options must come before the destination, which is last.
        if !extra.is_empty() {
            let mut args: Vec<std::ffi::OsString> = command.get_args().map(Into::into).collect();
            let destination = args.pop().unwrap();
            command = tm_core::process::command(command.get_program());
            command.args(args).args(extra).arg(destination);
        }
        if !ssh.password.is_empty() {
            command
                .env("SSH_ASKPASS", askpass_script()?)
                .env("SSH_ASKPASS_REQUIRE", "force")
                // Older OpenSSH only uses askpass when DISPLAY is set.
                .env("DISPLAY", std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into()))
                .env(PASSWORD_VAR, &ssh.password);
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting ssh (is OpenSSH installed?)")?;

        let started = Instant::now();
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, local_port));
        loop {
            if let Some(status) = child.try_wait()? {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    pipe.read_to_string(&mut stderr).ok();
                }
                bail!(
                    "SSH tunnel to {} failed ({status}): {}",
                    ssh.host,
                    stderr.trim()
                );
            }
            if TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok() {
                return Ok(Self { child, local_port });
            }
            if started.elapsed() > READY_TIMEOUT {
                child.kill().ok();
                bail!("SSH tunnel to {} timed out", ssh.host);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

/// The `ssh` invocation for a tunnel, separate so it can be tested.
fn command(ssh: &SshConfig, local_port: u16, remote_host: &str, remote_port: u16) -> Command {
    let mut command = tm_core::process::command("ssh");
    command
        .arg("-N")
        .arg("-L")
        .arg(format!("127.0.0.1:{local_port}:{remote_host}:{remote_port}"))
        .args(["-o", "ExitOnForwardFailure=yes"])
        .args(["-o", "ConnectTimeout=10"])
        .args(["-o", "ServerAliveInterval=30"])
        .args(["-o", "StrictHostKeyChecking=accept-new"]);
    if ssh.password.is_empty() {
        // Never wait on a prompt nobody can answer.
        command.args(["-o", "BatchMode=yes"]);
    } else {
        // One try: a wrong password fails fast instead of asking again.
        command.args(["-o", "NumberOfPasswordPrompts=1"]);
    }
    if ssh.port != 0 {
        command.arg("-p").arg(ssh.port.to_string());
    }
    if !ssh.key_path.trim().is_empty() {
        command
            .arg("-i")
            .arg(expand_home(ssh.key_path.trim()))
            .args(["-o", "IdentitiesOnly=yes"]);
    }
    let destination = if ssh.user.is_empty() {
        ssh.host.clone()
    } else {
        format!("{}@{}", ssh.user, ssh.host)
    };
    command.arg(destination);
    command
}

const PASSWORD_VAR: &str = "TABLEMINUS_SSH_PASSWORD";

/// The askpass helper: prints the password from the environment. It holds
/// no secret itself, and lives in the per-user temporary directory.
fn askpass_script() -> Result<std::path::PathBuf> {
    static SCRIPT: std::sync::OnceLock<Result<std::path::PathBuf, String>> = std::sync::OnceLock::new();
    SCRIPT
        .get_or_init(|| write_askpass().map_err(|e| format!("{e:#}")))
        .clone()
        .map_err(|e| anyhow::anyhow!(e))
}

/// Windows' OpenSSH has no shell to run the helper with: a key or the
/// ssh-agent signs in there.
#[cfg(not(unix))]
fn write_askpass() -> Result<std::path::PathBuf> {
    bail!("SSH passwords aren't supported on Windows yet: use a private key or the ssh-agent")
}

#[cfg(unix)]
fn write_askpass() -> Result<std::path::PathBuf> {
    use std::{fs, io::Write as _, os::unix::fs::OpenOptionsExt as _};
    let path = std::env::temp_dir().join(format!("tableminus-askpass-{}.sh", std::process::id()));
    let temp = path.with_extension("tmp");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .open(&temp)
        .context("writing the SSH askpass helper")?;
    writeln!(file, "#!/bin/sh\nprintf '%s\\n' \"${PASSWORD_VAR}\"")?;
    drop(file);
    fs::rename(&temp, &path)?;
    Ok(path)
}

fn expand_home(path: &str) -> String {
    match (path.strip_prefix("~/"), std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => path.to_string(),
    }
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn builds_the_forward() {
        let ssh = SshConfig {
            host: "bastion.example.com".into(),
            port: 2222,
            user: "deploy".into(),
            key_path: "/keys/id_ed25519".into(),
            ..Default::default()
        };
        let args = args(&command(&ssh, 40000, "db.internal", 5432));
        assert_eq!(args[0..3], ["-N", "-L", "127.0.0.1:40000:db.internal:5432"]);
        assert!(args.windows(2).any(|w| w == ["-p", "2222"]));
        assert!(args.windows(2).any(|w| w == ["-i", "/keys/id_ed25519"]));
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert_eq!(args.last().unwrap(), "deploy@bastion.example.com");
    }

    #[test]
    fn defaults_leave_ssh_config_in_charge() {
        let ssh = SshConfig {
            host: "myalias".into(),
            ..Default::default()
        };
        let args = args(&command(&ssh, 1, "localhost", 3306));
        assert!(!args.contains(&"-p".to_string()));
        assert!(!args.contains(&"-i".to_string()));
        assert_eq!(args.last().unwrap(), "myalias");
    }

    #[test]
    fn passwords_turn_off_batch_mode() {
        let ssh = SshConfig {
            host: "h".into(),
            password: "pw".into(),
            ..Default::default()
        };
        let args = args(&command(&ssh, 1, "localhost", 3306));
        assert!(!args.contains(&"BatchMode=yes".to_string()));
        assert!(args.contains(&"NumberOfPasswordPrompts=1".to_string()));
        // The password never appears on the command line.
        assert!(!args.iter().any(|a| a.contains("pw") && a != "NumberOfPasswordPrompts=1"));
        let script = std::fs::read_to_string(askpass_script().unwrap()).unwrap();
        assert!(script.contains("$TABLEMINUS_SSH_PASSWORD") && !script.contains("pw\n"));
    }

    /// Tunnels through a real SSH server when `TM_TEST_SSH` is
    /// `user:password@host:port` and the server can reach `TM_TEST_SSH_TARGET`
    /// (`host:port`, as the SSH server sees it).
    #[test]
    fn tunnels_with_a_password() {
        let (Ok(ssh), Ok(target)) = (std::env::var("TM_TEST_SSH"), std::env::var("TM_TEST_SSH_TARGET")) else {
            return;
        };
        let (credentials, address) = ssh.rsplit_once('@').unwrap();
        let (user, password) = credentials.split_once(':').unwrap();
        let (host, port) = address.rsplit_once(':').unwrap();
        let (target_host, target_port) = target.rsplit_once(':').unwrap();
        let mut config = SshConfig {
            host: host.into(),
            port: port.parse().unwrap(),
            user: user.into(),
            password: password.into(),
            ..Default::default()
        };
        // Keep the test server out of the user's known_hosts.
        let known = std::env::temp_dir().join("tableminus-test-known-hosts");
        let known = format!("UserKnownHostsFile={}", known.display());
        let extra = ["-o", known.as_str()];
        let target_port: u16 = target_port.parse().unwrap();
        let tunnel = Tunnel::open_with(&config, target_host, target_port, &extra).unwrap();
        assert!(TcpStream::connect(("127.0.0.1", tunnel.local_port())).is_ok());
        drop(tunnel);
        config.password = "wrong".into();
        let err = Tunnel::open_with(&config, target_host, target_port, &extra).err().unwrap();
        assert!(err.to_string().contains("Permission denied"), "{err}");
    }

    #[test]
    fn expands_home() {
        let home = std::env::home_dir().unwrap();
        assert_eq!(expand_home("~/.ssh/id"), home.join(".ssh/id").to_string_lossy());
        assert_eq!(expand_home("/abs"), "/abs");
    }

    #[test]
    fn reports_ssh_failures() {
        // A host that can't resolve: ssh exits quickly with its own message.
        let ssh = SshConfig {
            host: "tableminus-no-such-host.invalid".into(),
            ..Default::default()
        };
        let err = Tunnel::open(&ssh, "localhost", 5432).err().unwrap();
        assert!(err.to_string().contains("SSH tunnel"), "{err}");
    }
}
