//! How a query names its parameters (see `tm_sql::params`).

use serde::{Deserialize, Serialize};

/// How a query names its parameters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamStyle {
    /// `:name`
    #[default]
    Colon,
    /// `$name`
    Dollar,
    /// `@name`
    At,
}

impl ParamStyle {
    pub const ALL: [ParamStyle; 3] = [ParamStyle::Colon, ParamStyle::Dollar, ParamStyle::At];

    pub fn sigil(self) -> u8 {
        match self {
            ParamStyle::Colon => b':',
            ParamStyle::Dollar => b'$',
            ParamStyle::At => b'@',
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ParamStyle::Colon => "Colon :name",
            ParamStyle::Dollar => "Dollar $name",
            ParamStyle::At => "At @name",
        }
    }
}
