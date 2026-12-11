//! The app's interface glyphs, database engine marks and agent client logos.

use std::{borrow::Cow, collections::BTreeSet};

use anyhow::Result;
use gpui_kit::{AssetSource, SharedString, assets::AllAssets};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../../assets/icons"]
#[prefix = "icons/"]
#[include = "**/*.svg"]
struct InterfaceIcons;

/// Lucide draws its 24-unit icons with 2-unit strokes, which at 14–16 points
/// reads heavier than the text beside it. 1.6 matches the UI font's weight,
/// close to Zed's own icons (1.2 units on a 16-unit grid).
const STROKE: &str = "stroke-width=\"1.6\"";

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(icon) = InterfaceIcons::get(path) {
            return Ok(Some(icon.data));
        }
        let data = AllAssets.load(path)?;
        if !(path.starts_with("icons/") && path.ends_with(".svg")) {
            return Ok(data);
        }
        Ok(data.map(|bytes| lighten(&bytes).map(Cow::Owned).unwrap_or(bytes)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths: BTreeSet<_> = AllAssets.list(path)?.into_iter().collect();
        paths.extend(
            InterfaceIcons::iter()
                .filter(|name| name.starts_with(path))
                .map(|name| SharedString::from(name.into_owned())),
        );
        Ok(paths.into_iter().collect())
    }
}

/// The icon with lighter strokes; `None` when it has no 2-unit stroke.
fn lighten(svg: &[u8]) -> Option<Vec<u8>> {
    let svg = std::str::from_utf8(svg).ok()?;
    svg.contains("stroke-width=\"2\"")
        .then(|| svg.replace("stroke-width=\"2\"", STROKE).into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_icons_take_precedence_and_custom_paths_are_listed() {
        for path in ["icons/table.svg", "icons/engines/sqlite.svg"] {
            let icon = InterfaceIcons::get(path).unwrap();
            assert_eq!(Assets.load(path).unwrap().unwrap(), icon.data);
            assert_eq!(Assets.list(path).unwrap(), vec![SharedString::from(path)]);
        }
    }

    #[test]
    fn other_toolkit_icons_keep_their_lighter_stroke() {
        let svg = Assets.load("icons/accessibility.svg").unwrap().unwrap();
        assert!(std::str::from_utf8(&svg).unwrap().contains(STROKE));
        assert!(Assets.load("").unwrap().is_none());
    }
}
