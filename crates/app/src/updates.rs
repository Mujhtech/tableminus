//! Updates from TableMinus's GitHub releases: a check at launch and once a
//! day (unless Preferences say not to), or when asked from About.
//!
//! On macOS, a newer release's zip for this Mac is downloaded and checked
//! against the release's SHA256SUMS, then unpacked. The app is taken only
//! if the team that signs TableMinus's releases signed it, and Gatekeeper
//! accepts it (it was notarized). Install and Relaunch then puts it where
//! the running app is, and TableMinus opens it as it quits. Elsewhere, where
//! no builds are published yet, the release page opens instead.

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use gpui_kit::*;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::state::AppState;

/// Who signs TableMinus's releases: an update signed by anyone else is
/// refused.
const TEAM: &str = "6JR3ZGLPD6";
/// The bundle identifier releases carry, when the running app's can't be read.
const BUNDLE_ID: &str = "app.tableminus";
/// How long between automatic checks.
const EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// How long the first automatic check waits after launch.
const AFTER_LAUNCH: Duration = Duration::from_secs(10);

/// A published release, and what this Mac would download of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// Without the tag's `v`: `0.2.0`.
    pub version: String,
    /// Its page on GitHub, with the notes.
    pub page: String,
    pub download: Option<Download>,
}

/// The zip for this Mac, and the checksums to check it against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Download {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sums: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not checked since launch.
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading { release: Release, done: u64, total: Option<u64> },
    /// Downloaded and checked, unpacked at the path.
    Ready(Release, PathBuf),
    /// In the running app's place: it opens as TableMinus quits.
    Installed(Release),
    Failed { release: Option<Release>, message: String },
}

pub struct Updates {
    pub status: Status,
    /// When GitHub last answered.
    pub checked: Option<jiff::Timestamp>,
    /// The app to open once TableMinus has quit.
    relaunch: Option<PathBuf>,
    /// The version an automatic check last said was out, so it says so once.
    told: Option<String>,
}

struct Global_(Entity<Updates>);

impl Global for Global_ {}

pub fn state(cx: &App) -> Entity<Updates> {
    cx.global::<Global_>().0.clone()
}

/// The version running (in debug builds, `TM_UPDATE_VERSION` if set, to
/// try an update against a published release).
pub fn current() -> String {
    debug_var("TM_UPDATE_VERSION").unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

fn debug_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|_| cfg!(debug_assertions)).filter(|v| !v.is_empty())
}

/// Check after launch and once a day from then, while the setting is on.
/// Scripted debug runs (`TM_DEV`) never check on their own.
pub fn init(cx: &mut App) {
    let updates = cx.new(|_| Updates { status: Status::Idle, checked: None, relaunch: None, told: None });
    cx.set_global(Global_(updates));
    if std::env::var_os("TM_DEV").is_some() && cfg!(debug_assertions) {
        return;
    }
    cx.spawn(async move |cx| {
        cx.background_executor().timer(AFTER_LAUNCH).await;
        loop {
            cx.update(|cx| {
                if AppState::settings(cx).check_updates {
                    check(false, cx);
                }
            });
            cx.background_executor().timer(EVERY).await;
        }
    })
    .detach();
}

/// Ask GitHub for the newest release. An automatic check says nothing when
/// GitHub can't be reached, and points out a new version once.
pub fn check(manual: bool, cx: &mut App) {
    let updates = state(cx);
    match updates.read(cx).status {
        Status::Checking | Status::Downloading { .. } => return,
        // What's downloaded or installed isn't dropped for a check.
        Status::Ready(..) | Status::Installed(_) => return,
        _ => {}
    }
    let before = updates.read(cx).status.clone();
    updates.update(cx, |u, cx| {
        u.status = Status::Checking;
        cx.notify();
    });
    let task = cx.background_spawn(async move { latest() });
    cx.spawn(async move |cx| {
        let found = task.await;
        cx.update(|cx| {
            let mut tell = None;
            updates.update(cx, |u, cx| {
                u.status = match found {
                    Ok(release) => {
                        u.checked = Some(jiff::Timestamp::now());
                        if newer(&release.version, &current()) {
                            if !manual && u.told.as_deref() != Some(release.version.as_str()) {
                                u.told = Some(release.version.clone());
                                tell = Some(release.version.clone());
                            }
                            Status::Available(release)
                        } else {
                            Status::UpToDate
                        }
                    }
                    Err(message) if manual => Status::Failed { release: None, message },
                    Err(_) => before,
                };
                cx.notify();
            });
            if let Some(version) = tell {
                crate::ui::tell_update(&version, cx);
            }
        });
    })
    .detach();
}

/// Download the release found, for Install and Relaunch. Where TableMinus
/// can't install it (off macOS, outside an app bundle), its page opens.
pub fn download(cx: &mut App) {
    let updates = state(cx);
    let release = match &updates.read(cx).status {
        Status::Available(release) | Status::Failed { release: Some(release), .. } => release.clone(),
        _ => return,
    };
    let Some(download) = release.download.clone().filter(|_| installable().is_ok()) else {
        cx.open_url(&release.page);
        return;
    };
    updates.update(cx, |u, cx| {
        u.status = Status::Downloading { release: release.clone(), done: 0, total: Some(download.size) };
        cx.notify();
    });
    let (sender, progress) = async_channel::unbounded::<(u64, Option<u64>)>();
    let version = release.version.clone();
    let task = cx.background_spawn(async move {
        fetch(&download, &version, &mut |done, total| {
            sender.try_send((done, total)).ok();
        })
    });
    cx.spawn(async move |cx| {
        while let Ok(mut latest) = progress.recv().await {
            // Only the newest of those waiting is shown.
            while let Ok(newer) = progress.try_recv() {
                latest = newer;
            }
            let (done, total) = latest;
            let release = release.clone();
            cx.update(|cx| {
                updates.update(cx, |u, cx| {
                    u.status = Status::Downloading { release, done, total };
                    cx.notify();
                })
            });
        }
        let fetched = task.await;
        cx.update(|cx| {
            updates.update(cx, |u, cx| {
                u.status = match fetched {
                    Ok(app) => Status::Ready(release, app),
                    Err(err) => Status::Failed { release: Some(release), message: sentence(&err) },
                };
                cx.notify();
            })
        });
    })
    .detach();
}

/// Put the downloaded app in the running one's place and quit, to open it.
/// Quitting asks first when changes are pending; once it's in place, the
/// new version opens whenever TableMinus next quits.
pub fn install_and_relaunch(cx: &mut App) {
    let updates = state(cx);
    let installed = match updates.read(cx).status.clone() {
        Status::Ready(release, app) => {
            let result = installable().and_then(|current| swap(&app, &current).map(|()| current));
            match result {
                Ok(current) => {
                    std::fs::remove_dir_all(staging(&release.version)).ok();
                    updates.update(cx, |u, cx| {
                        u.relaunch = Some(current);
                        u.status = Status::Installed(release);
                        cx.notify();
                    });
                    true
                }
                Err(err) => {
                    updates.update(cx, |u, cx| {
                        u.status = Status::Failed { release: Some(release), message: sentence(&err) };
                        cx.notify();
                    });
                    false
                }
            }
        }
        Status::Installed(_) => true,
        _ => false,
    };
    if installed {
        crate::ui::quit(cx);
    }
}

/// As TableMinus quits: open the new version once this process is gone.
pub fn on_quit(cx: &App) {
    if let Some(app) = state(cx).read(cx).relaunch.clone() {
        // A scripted debug run opens nothing on the screen.
        if cfg!(debug_assertions) && std::env::var_os("TM_DEV").is_some() {
            println!("would reopen {}", app.display());
            return;
        }
        let pid = std::process::id().to_string();
        let waiting = r#"while kill -0 "$0" 2>/dev/null; do sleep 0.2; done; open "$1""#;
        if let Err(err) = Command::new("/bin/sh").args(["-c", waiting, &pid]).arg(&app).spawn() {
            eprintln!("could not reopen {}: {err}", app.display());
        }
    }
}

/// Whether Download installs `release` here, rather than open its page.
pub fn installs(release: &Release) -> bool {
    static HERE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    release.download.is_some() && *HERE.get_or_init(|| installable().is_ok())
}

/// The newest published release (drafts and pre-releases left out), or why
/// it couldn't be had. Debug builds read `TM_UPDATE_FEED` instead, if set.
fn latest() -> Result<Release, String> {
    let feed = debug_var("TM_UPDATE_FEED").unwrap_or_else(|| {
        let repository = env!("CARGO_PKG_REPOSITORY");
        format!("{}/releases/latest", repository.replacen("https://github.com/", "https://api.github.com/repos/", 1))
    });
    let http = tm_http::Http::new();
    let response = (http.get(&feed, &[("Accept", "application/vnd.github+json")]))
        .map_err(|err| format!("GitHub couldn't be reached: {err:#}"))?;
    match response.status {
        200 => {}
        404 => return Err("No release is published yet".into()),
        403 | 429 => return Err("GitHub is turning away requests from this network for now; try again later".into()),
        status => return Err(format!("GitHub answered {status}")),
    }
    let json = response.json().map_err(|err| format!("GitHub's answer didn't read: {err:#}"))?;
    read_release(&json, suffix()).ok_or_else(|| "GitHub's answer names no release".into())
}

/// The end of the zip's name for this Mac; none off macOS.
fn suffix() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("-apple-silicon.zip"),
        ("macos", "x86_64") => Some("-intel.zip"),
        _ => None,
    }
}

/// A release, from GitHub's JSON, with the zip whose name ends `suffix`
/// when the release has it and its SHA256SUMS.
fn read_release(json: &Value, suffix: Option<&str>) -> Option<Release> {
    let version = json["tag_name"].as_str()?.trim().trim_start_matches('v').to_string();
    let page = json["html_url"].as_str().unwrap_or_default().to_string();
    let assets = json["assets"].as_array();
    let asset = |wanted: &dyn Fn(&str) -> bool| -> Option<&Value> {
        assets?.iter().find(|a| a["name"].as_str().is_some_and(wanted))
    };
    let download = suffix.and_then(|suffix| {
        let zip = asset(&|name| name.ends_with(suffix))?;
        let sums = asset(&|name| name == "SHA256SUMS.txt")?;
        Some(Download {
            name: zip["name"].as_str()?.to_string(),
            url: zip["browser_download_url"].as_str()?.to_string(),
            size: zip["size"].as_u64().unwrap_or(0),
            sums: sums["browser_download_url"].as_str()?.to_string(),
        })
    });
    Some(Release { version, page, download })
}

/// Whether `candidate` comes after `current`: their numbers compared in
/// turn, and a pre-release (`0.2.0-beta`) before its release.
fn newer(candidate: &str, current: &str) -> bool {
    fn parts(version: &str) -> (Vec<u64>, Option<&str>) {
        let version = version.trim().trim_start_matches('v');
        let (numbers, pre) = match version.split_once('-') {
            Some((numbers, pre)) => (numbers, Some(pre)),
            None => (version, None),
        };
        (numbers.split('.').map(|n| n.parse().unwrap_or(0)).collect(), pre)
    }
    let ((a, a_pre), (b, b_pre)) = (parts(candidate), parts(current));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    match (a_pre, b_pre) {
        (None, Some(_)) => true,
        (Some(x), Some(y)) => x > y,
        _ => false,
    }
}

/// The checksum SHA256SUMS lists for the file `name`.
fn sum_of<'a>(sums: &'a str, name: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.trim().split_once(char::is_whitespace)?;
        (file.trim().trim_start_matches('*') == name).then_some(hash)
    })
}

/// The app bundle TableMinus can replace, or why there's none: in debug
/// builds `TM_UPDATE_APP`, to try an update on a copy.
fn installable() -> Result<PathBuf> {
    if let Some(app) = debug_var("TM_UPDATE_APP") {
        return Ok(app.into());
    }
    ensure!(cfg!(target_os = "macos"), "TableMinus updates itself only on macOS");
    let exe = std::env::current_exe()?.canonicalize()?;
    let app = (exe.ancestors().nth(3))
        .filter(|app| app.extension().is_some_and(|e| e == "app"))
        .context("TableMinus isn't running from an app bundle")?;
    // Opened from where it was downloaded, macOS runs a read-only copy.
    ensure!(
        !app.to_string_lossy().contains("/AppTranslocation/"),
        "Move TableMinus to the Applications folder first: macOS runs it from a read-only copy where it is"
    );
    Ok(app.to_path_buf())
}

/// Download `download`, check it against the release's checksums, unpack
/// it and check its signature: the app, ready to put in place.
fn fetch(download: &Download, version: &str, progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<PathBuf> {
    let dir = staging(version);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).with_context(|| format!("clearing {}", dir.display()))?;
    }
    std::fs::create_dir_all(&dir)?;
    let fetched = fetch_into(&dir, download, progress);
    if fetched.is_err() {
        std::fs::remove_dir_all(&dir).ok();
    }
    fetched
}

/// Where a version is downloaded and unpacked.
fn staging(version: &str) -> PathBuf {
    std::env::temp_dir().join(format!("TableMinus-update-{version}"))
}

fn fetch_into(dir: &Path, download: &Download, progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<PathBuf> {
    let http = tm_http::Http::new();
    let sums = http.get(&download.sums, &[]).context("reading the release's checksums")?;
    ensure!(sums.ok(), "the release's checksums answered {}", sums.status);
    let wanted = sum_of(&sums.text, &download.name).with_context(|| format!("SHA256SUMS lists no {}", download.name))?;
    let zip = dir.join(&download.name);
    http.download(&download.url, &zip, progress)?;
    let got = sha256(&zip)?;
    ensure!(got.eq_ignore_ascii_case(wanted), "{} doesn't match its checksum: it was changed or cut short", download.name);
    let unpacked = dir.join("unpacked");
    std::fs::create_dir_all(&unpacked)?;
    run(Command::new("ditto").arg("-x").arg("-k").arg(&zip).arg(&unpacked)).context("unpacking the download")?;
    let app = (std::fs::read_dir(&unpacked)?.flatten())
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|e| e == "app"))
        .context("the download holds no app")?;
    verify(&app)?;
    std::fs::remove_file(&zip).ok();
    Ok(app)
}

fn sha256(file: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::fs::File::open(file)?, &mut hasher)?;
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Refuse `app` unless its signature holds, TableMinus's team made it, it
/// is TableMinus, and Gatekeeper takes it.
fn verify(app: &Path) -> Result<()> {
    run(Command::new("codesign").args(["--verify", "--deep", "--strict"]).arg(app))
        .context("the downloaded app's signature doesn't hold")?;
    let (identifier, team) = signer(app)?;
    ensure!(team.as_deref() == Some(TEAM), "the downloaded app isn't signed by TableMinus's developer");
    let expected = installable().ok().and_then(|current| signer(&current).ok()).and_then(|(id, _)| id);
    let expected = expected.unwrap_or_else(|| BUNDLE_ID.to_string());
    ensure!(identifier.as_deref() == Some(expected.as_str()), "the download is another app: {}", identifier.unwrap_or_default());
    run(Command::new("spctl").args(["--assess", "--type", "execute"]).arg(app))
        .context("Gatekeeper refuses the downloaded app")?;
    Ok(())
}

/// The identifier and team `codesign` reads from `app`'s signature.
fn signer(app: &Path) -> Result<(Option<String>, Option<String>)> {
    let out = Command::new("codesign").args(["-dv", "--verbose=2"]).arg(app).output()?;
    ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(read_signer(&String::from_utf8_lossy(&out.stderr)))
}

fn read_signer(text: &str) -> (Option<String>, Option<String>) {
    let field = |key: &str| {
        (text.lines())
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
            .filter(|value| !value.is_empty() && *value != "not set")
            .map(String::from)
    };
    (field("Identifier="), field("TeamIdentifier="))
}

/// `new` in `current`'s place, the old app removed. Moved within the
/// folder first, so the swap is two renames; on failure the old app stays.
fn swap(new: &Path, current: &Path) -> Result<()> {
    let folder = current.parent().context("the app has no folder")?;
    let name = current.file_name().context("the app has no name")?.to_string_lossy().to_string();
    let pid = std::process::id();
    let incoming = folder.join(format!(".{name}.new-{pid}"));
    let old = folder.join(format!(".{name}.old-{pid}"));
    for leftover in [&incoming, &old] {
        if leftover.exists() {
            std::fs::remove_dir_all(leftover)?;
        }
    }
    if std::fs::rename(new, &incoming).is_err() {
        run(Command::new("ditto").arg(new).arg(&incoming))
            .with_context(|| format!("TableMinus can't write in {}", folder.display()))?;
    }
    if let Err(err) = std::fs::rename(current, &old) {
        std::fs::remove_dir_all(&incoming).ok();
        bail!("TableMinus can't replace itself in {}: {err}", folder.display());
    }
    if let Err(err) = std::fs::rename(&incoming, current) {
        std::fs::rename(&old, current).ok();
        std::fs::remove_dir_all(&incoming).ok();
        bail!("the new version couldn't be put in place: {err}");
    }
    // The running app reads nothing more from its files.
    std::fs::remove_dir_all(&old).ok();
    Ok(())
}

/// An error as the user reads it: every cause, starting with a capital.
fn sentence(err: &anyhow::Error) -> String {
    let text = format!("{err:#}");
    let mut chars = text.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or(text)
}

fn run(command: &mut Command) -> Result<()> {
    let out = command.output().with_context(|| format!("running {:?}", command.get_program()))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        bail!("{}", said.trim().lines().last().unwrap_or("it failed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{newer, read_release, read_signer, sum_of, swap};

    #[test]
    fn versions_compare_by_their_numbers() {
        assert!(newer("0.2.0", "0.1.0"));
        assert!(newer("v0.10.0", "0.9.3"));
        assert!(newer("1.0", "0.99.99"));
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.2.0"));
        // A pre-release comes before its release.
        assert!(newer("0.2.0", "0.2.0-beta.1"));
        assert!(!newer("0.2.0-beta.1", "0.2.0"));
        assert!(newer("0.2.0-beta.2", "0.2.0-beta.1"));
    }

    #[test]
    fn a_release_brings_this_macs_zip_and_its_checksums() {
        let json = serde_json::json!({
            "tag_name": "v0.2.0",
            "html_url": "https://github.com/o/r/releases/tag/v0.2.0",
            "assets": [
                {"name": "TableMinus-0.2.0-apple-silicon.dmg", "browser_download_url": "https://d/a.dmg", "size": 9},
                {"name": "TableMinus-0.2.0-apple-silicon.zip", "browser_download_url": "https://d/a.zip", "size": 46},
                {"name": "TableMinus-0.2.0-intel.zip", "browser_download_url": "https://d/i.zip", "size": 51},
                {"name": "SHA256SUMS.txt", "browser_download_url": "https://d/sums", "size": 1}
            ]
        });
        let release = read_release(&json, Some("-intel.zip")).unwrap();
        assert_eq!(release.version, "0.2.0");
        let download = release.download.unwrap();
        assert_eq!((download.name.as_str(), download.url.as_str(), download.size), ("TableMinus-0.2.0-intel.zip", "https://d/i.zip", 51));
        assert_eq!(download.sums, "https://d/sums");
        // Off macOS, or without checksums: nothing to download.
        assert_eq!(read_release(&json, None).unwrap().download, None);
        let mut bare = json.clone();
        bare["assets"].as_array_mut().unwrap().pop();
        assert_eq!(read_release(&bare, Some("-intel.zip")).unwrap().download, None);
        assert!(read_release(&serde_json::json!({"message": "Not Found"}), None).is_none());
    }

    #[test]
    fn checksums_and_signatures_read_as_the_tools_write_them() {
        let sums = "723b  TableMinus-0.1.0-apple-silicon.dmg\na593  TableMinus-0.1.0-apple-silicon.zip\nfef3 *TableMinus-0.1.0-intel.zip\n";
        assert_eq!(sum_of(sums, "TableMinus-0.1.0-apple-silicon.zip"), Some("a593"));
        assert_eq!(sum_of(sums, "TableMinus-0.1.0-intel.zip"), Some("fef3"));
        assert_eq!(sum_of(sums, "TableMinus-0.1.0.zip"), None);
        let signed = "Executable=/A/TableMinus.app/Contents/MacOS/TableMinus\nIdentifier=app.tableminus\nFormat=app bundle\nTeamIdentifier=6JR3ZGLPD6\n";
        assert_eq!(read_signer(signed), (Some("app.tableminus".into()), Some("6JR3ZGLPD6".into())));
        let ad_hoc = "Identifier=app.tableminus\nSignature=adhoc\nTeamIdentifier=not set\n";
        assert_eq!(read_signer(ad_hoc), (Some("app.tableminus".into()), None));
    }

    #[test]
    fn the_new_app_takes_the_old_ones_place() {
        let dir = std::env::temp_dir().join(format!("tm-swap-{}", std::process::id()));
        let (current, new) = (dir.join("Apps/TableMinus.app"), dir.join("staged/TableMinus.app"));
        for (app, version) in [(&current, "old"), (&new, "new")] {
            std::fs::create_dir_all(app.join("Contents")).unwrap();
            std::fs::write(app.join("Contents/version"), version).unwrap();
        }
        swap(&new, &current).unwrap();
        assert_eq!(std::fs::read_to_string(current.join("Contents/version")).unwrap(), "new");
        // Nothing else is left in the folder.
        let left: Vec<_> = std::fs::read_dir(dir.join("Apps")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, ["TableMinus.app"]);
        // Where it can't be put, the old app stays.
        let missing = dir.join("staged/Nothing.app");
        assert!(swap(&missing, &current).is_err());
        assert_eq!(std::fs::read_to_string(current.join("Contents/version")).unwrap(), "new");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
