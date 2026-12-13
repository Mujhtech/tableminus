//! Other programs the app runs (`pg_dump`, `docker`, `ssh`, `tailscale`):
//! found, and started, the same way on macOS, Linux and Windows.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};

/// A command for `program`. On Windows it opens no console window of its
/// own: the app has none to share, so each run would flash one up.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// `name` as a program's file here: `pg_dump.exe` on Windows.
pub fn program_file(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// Program `name` in PATH, else in one of `dirs` (apps started from Finder
/// or a desktop launcher don't get the shell's PATH).
pub fn find_program(name: &str, dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    let file = program_file(name);
    let mut all: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    all.extend(dirs);
    all.into_iter().map(|dir| dir.join(&file)).find(|path| path.is_file())
}

/// The folders in `parent` named `prefix` and a version (`16`, `8.0`),
/// newest first: where installers put each version of PostgreSQL or MySQL.
pub fn versioned_dirs(parent: &Path, prefix: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut found: Vec<(Vec<u32>, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let version = name.strip_prefix(prefix)?;
            let parts = version.split('.').map(|part| part.parse().ok()).collect::<Option<Vec<u32>>>()?;
            Some((parts, entry.path()))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().map(|(_, path)| path).collect()
}

/// The `Program Files` folder on Windows (`C:\Program Files`).
pub fn program_files() -> PathBuf {
    std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_sort_newest_first() {
        let dir = std::env::temp_dir().join(format!("tm-versions-{}", std::process::id()));
        for name in ["9.6", "16", "14", "MySQL Server 8.0", "MySQL Server 8.4", "pgAdmin 4", "data"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        let names = |prefix: &str| -> Vec<String> {
            versioned_dirs(&dir, prefix)
                .iter()
                .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(names(""), ["16", "14", "9.6"]);
        assert_eq!(names("MySQL Server "), ["MySQL Server 8.4", "MySQL Server 8.0"]);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(versioned_dirs(&dir, "").is_empty(), "a missing folder has none");
    }

    #[test]
    fn programs_are_files_of_this_system() {
        let name = program_file("pg_dump");
        assert_eq!(name, if cfg!(windows) { "pg_dump.exe" } else { "pg_dump" });
        let dir = std::env::temp_dir().join(format!("tm-programs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(program_file("tm-made-up-tool")), b"").unwrap();
        assert_eq!(find_program("tm-made-up-tool", [dir.clone()]), Some(dir.join(program_file("tm-made-up-tool"))));
        assert_eq!(find_program("tm-not-there", [dir.clone()]), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
