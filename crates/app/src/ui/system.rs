//! What the app's words say differently by system: the machine, its keys,
//! where it keeps passwords, its file manager.

/// macOS: traffic lights in the window, the menu bar the system's, ⌘.
pub const MAC: bool = cfg!(target_os = "macos");
pub const WINDOWS: bool = cfg!(target_os = "windows");

/// `mac`'s text on macOS, `other`'s on Linux and Windows: keys mostly
/// (`⌘S`, `Ctrl+S`).
pub const fn pick(mac: &'static str, other: &'static str) -> &'static str {
    if MAC { mac } else { other }
}

/// The machine the app runs on, mid-sentence: "on this Mac".
pub const fn this_machine() -> &'static str {
    pick("this Mac", "this computer")
}

/// The same, starting a sentence or as a label.
pub const fn this_machine_label() -> &'static str {
    pick("This Mac", "This computer")
}

/// Where passwords are kept (the `keyring` crate's store on each).
pub const fn password_store() -> &'static str {
    if MAC {
        "the macOS Keychain"
    } else if WINDOWS {
        "Windows Credential Manager"
    } else {
        "the system keyring"
    }
}

/// The system, as a light or dark setting belongs to it.
pub const fn system_name() -> &'static str {
    if MAC {
        "macOS"
    } else if WINDOWS {
        "Windows"
    } else {
        "the desktop"
    }
}

/// The menu item that shows a file where it lies.
pub const fn show_in_files() -> &'static str {
    if MAC {
        "Show in Finder"
    } else if WINDOWS {
        "Show in File Explorer"
    } else {
        "Show in Folder"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_follow_the_system() {
        if MAC {
            assert_eq!(this_machine(), "this Mac");
            assert_eq!(pick("⌘S", "Ctrl+S"), "⌘S");
        } else {
            assert_eq!(this_machine(), "this computer");
            assert_eq!(pick("⌘S", "Ctrl+S"), "Ctrl+S");
            assert!(!password_store().contains("Keychain"));
        }
    }
}
