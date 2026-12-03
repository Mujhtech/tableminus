//! The bundled assets, with the Lucide icons drawn lighter.

use std::borrow::Cow;

use anyhow::Result;
use gpui_kit::{AssetSource, SharedString, assets::AllAssets};

/// Lucide draws its 24-unit icons with 2-unit strokes, which at 14–16 points
/// reads heavier than the text beside it. 1.6 matches the UI font's weight,
/// close to Zed's own icons (1.2 units on a 16-unit grid).
const STROKE: &str = "stroke-width=\"1.6\"";

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let data = AllAssets.load(path)?;
        if !(path.starts_with("icons/") && path.ends_with(".svg")) {
            return Ok(data);
        }
        Ok(data.map(|bytes| lighten(&bytes).map(Cow::Owned).unwrap_or(bytes)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        AllAssets.list(path)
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
    fn icons_are_drawn_lighter() {
        let svg = Assets.load("icons/table.svg").unwrap().unwrap();
        let svg = std::str::from_utf8(&svg).unwrap();
        assert!(svg.contains(STROKE) && !svg.contains("stroke-width=\"2\""));
        // Anything else comes through as bundled.
        assert_eq!(lighten(b"<svg stroke-width=\"1\"/>"), None);
    }
}
