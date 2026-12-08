//! Safe mode, in TablePlus's levels: how much a connection asks before it
//! runs statements, kept in its `options["safe_mode"]`.

use crate::{ConnectionConfig, Tag};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SafeMode {
    /// As the connection's tag says: Production asks before writing.
    #[default]
    ByTag,
    /// Never asks.
    Silent,
    /// Asks before statements that write.
    AlertWrites,
    /// Asks before every statement.
    Alert,
    /// Wants the connection's password before statements that write.
    PasswordWrites,
    /// Wants the connection's password before every statement.
    Password,
    /// Writes nothing: edits are off and writing statements are refused.
    ReadOnly,
}

/// What to do before running statements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    Nothing,
    Confirm,
    Password,
    Refuse,
}

impl SafeMode {
    /// The words the connection form takes for each level.
    pub const NAMES: [(SafeMode, &'static str); 6] = [
        (SafeMode::Silent, "silent"),
        (SafeMode::AlertWrites, "alert writes"),
        (SafeMode::Alert, "alert"),
        (SafeMode::PasswordWrites, "password writes"),
        (SafeMode::Password, "password"),
        (SafeMode::ReadOnly, "read only"),
    ];

    /// The connection form's menu: each level's word and name, the tag's
    /// first (as "").
    pub const CHOICES: [(&'static str, &'static str); 7] = [
        ("", "By tag"),
        ("silent", "Silent"),
        ("alert writes", "Alert before writes"),
        ("alert", "Alert before every query"),
        ("password writes", "Password before writes"),
        ("password", "Password before every query"),
        ("read only", "Read only"),
    ];

    /// `config`'s level; anything unknown reads as the tag's.
    pub fn of(config: &ConnectionConfig) -> Self {
        Self::named(config.option("safe_mode"))
    }

    /// The level a word names (as `options["safe_mode"]` holds it).
    pub fn named(word: &str) -> Self {
        let words: String = word
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c == '-' || c == '_' { ' ' } else { c })
            .collect();
        let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
        Self::NAMES.iter().find(|(_, name)| *name == words).map_or(SafeMode::ByTag, |(mode, _)| *mode)
    }

    pub fn label(self) -> &'static str {
        match self {
            SafeMode::ByTag => "By tag",
            SafeMode::Silent => "Silent",
            SafeMode::AlertWrites => "Alert before writes",
            SafeMode::Alert => "Alert before every query",
            SafeMode::PasswordWrites => "Password before writes",
            SafeMode::Password => "Password before every query",
            SafeMode::ReadOnly => "Read only",
        }
    }

    /// What the level does, in TablePlus's words.
    pub fn about(self) -> &'static str {
        match self {
            SafeMode::ByTag => "Connections tagged Production warn before changes; others don't",
            SafeMode::Silent => "Send queries without any warning",
            SafeMode::AlertWrites => "Warn before queries, except SELECT, SHOW and EXPLAIN",
            SafeMode::Alert => "Warn before every query",
            SafeMode::PasswordWrites => "Ask for the password before queries, except SELECT, SHOW and EXPLAIN",
            SafeMode::Password => "Ask for the password before every query",
            SafeMode::ReadOnly => "Refuse queries that change data",
        }
    }

    /// What to do before running statements that `writes` (or only read),
    /// on a connection tagged `tag`. `always_confirm` is the preference
    /// that confirms every write, which only the tag's level heeds.
    pub fn ask(self, tag: Tag, always_confirm: bool, writes: bool) -> Ask {
        match self {
            SafeMode::ByTag if writes && (tag.is_guarded() || always_confirm) => Ask::Confirm,
            SafeMode::ByTag | SafeMode::Silent => Ask::Nothing,
            SafeMode::AlertWrites if !writes => Ask::Nothing,
            SafeMode::AlertWrites | SafeMode::Alert => Ask::Confirm,
            SafeMode::PasswordWrites if !writes => Ask::Nothing,
            SafeMode::PasswordWrites | SafeMode::Password => Ask::Password,
            SafeMode::ReadOnly if writes => Ask::Refuse,
            SafeMode::ReadOnly => Ask::Nothing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_names_each_level_as_it_reads() {
        for (word, name) in SafeMode::CHOICES {
            let mut config = ConnectionConfig::default();
            config.options.insert("safe_mode".into(), word.into());
            assert_eq!(SafeMode::of(&config).label(), name);
        }
    }

    #[test]
    fn levels_read_and_ask() {
        let mut config = ConnectionConfig::default();
        assert_eq!(SafeMode::of(&config), SafeMode::ByTag);
        config.options.insert("safe_mode".into(), " Password-Writes ".into());
        assert_eq!(SafeMode::of(&config), SafeMode::PasswordWrites);
        config.options.insert("safe_mode".into(), "read_only".into());
        assert_eq!(SafeMode::of(&config), SafeMode::ReadOnly);
        assert_eq!(SafeMode::ByTag.ask(Tag::Production, false, true), Ask::Confirm);
        assert_eq!(SafeMode::ByTag.ask(Tag::Local, false, true), Ask::Nothing);
        assert_eq!(SafeMode::Silent.ask(Tag::Production, true, true), Ask::Nothing);
        assert_eq!(SafeMode::Alert.ask(Tag::Local, false, false), Ask::Confirm);
        assert_eq!(SafeMode::PasswordWrites.ask(Tag::Local, false, false), Ask::Nothing);
        assert_eq!(SafeMode::ReadOnly.ask(Tag::Local, false, true), Ask::Refuse);
    }
}
