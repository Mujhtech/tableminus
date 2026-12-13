//! What agents report to TableMinus's developers (`send_feedback`): a
//! GitHub issue, filled in, for the user to read and submit.

use tm_core::Driver;

/// Where TableMinus's issues are filed.
pub const NEW_ISSUE: &str = "https://github.com/Mujhtech/tableminus/issues/new";

/// The longest link made: GitHub turns away much longer ones.
const URL_LIMIT: usize = 7000;
/// Characters of a title kept.
pub(crate) const TITLE_LIMIT: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedbackKind {
    Bug,
    Feature,
}

impl FeedbackKind {
    /// As an agent writes it: `bug` or `feature`.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "bug" => Some(Self::Bug),
            "feature" | "enhancement" => Some(Self::Feature),
            _ => None,
        }
    }

    /// The repository's label for it.
    fn label(self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::Feature => "enhancement",
        }
    }
}

/// An issue an agent drafts for TableMinus's developers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Feedback {
    pub kind: FeedbackKind,
    pub title: String,
    /// Markdown.
    pub body: String,
    /// The engine of the connection it is about, when it names one: never
    /// more of the connection than that.
    pub engine: Option<Driver>,
}

impl Feedback {
    /// GitHub's new-issue page with it filled in, and `about` (the app's
    /// version, the system's, who sent it) under the body. A body too long
    /// for a link is cut short, and says so.
    pub fn issue_url(&self, about: &str) -> String {
        let title = encode(self.title.trim());
        let mut body: Vec<char> = self.body.trim().chars().collect();
        let mut cut = false;
        loop {
            let text: String = body.iter().collect();
            let note = if cut { "\n\n(Cut short to fit in a link.)" } else { "" };
            let full = format!("{text}{note}\n\n---\n{about}");
            let url = format!("{NEW_ISSUE}?labels={}&title={title}&body={}", self.kind.label(), encode(&full));
            if url.len() <= URL_LIMIT || body.is_empty() {
                return url;
            }
            // A character takes at most nine bytes encoded.
            let over = (url.len() - URL_LIMIT).div_ceil(9).max(1);
            body.truncate(body.len().saturating_sub(over));
            cut = true;
        }
    }
}

/// `text` for a URL's query: all but letters, digits and `-_.~` as UTF-8
/// bytes in `%XX`.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feedback(body: &str) -> Feedback {
        Feedback { kind: FeedbackKind::Bug, title: "Sort & filter".into(), body: body.into(), engine: None }
    }

    #[test]
    fn kinds() {
        assert_eq!(FeedbackKind::parse(" Bug "), Some(FeedbackKind::Bug));
        assert_eq!(FeedbackKind::parse("enhancement"), Some(FeedbackKind::Feature));
        assert_eq!(FeedbackKind::parse("question"), None);
    }

    #[test]
    fn fills_in_the_issue() {
        let url = feedback("It fails.\nSee: é").issue_url("TableMinus 0.1.0");
        assert_eq!(
            url,
            "https://github.com/Mujhtech/tableminus/issues/new?labels=bug&title=Sort%20%26%20filter\
             &body=It%20fails.%0ASee%3A%20%C3%A9%0A%0A---%0ATableMinus%200.1.0"
        );
        let feature = Feedback { kind: FeedbackKind::Feature, ..feedback("x") };
        assert!(feature.issue_url("").contains("labels=enhancement&"));
    }

    #[test]
    fn a_long_body_is_cut_to_fit() {
        let url = feedback(&"é".repeat(5000)).issue_url("TableMinus 0.1.0");
        assert!(url.len() <= URL_LIMIT, "{}", url.len());
        assert!(url.ends_with(&encode("\n\n(Cut short to fit in a link.)\n\n---\nTableMinus 0.1.0")));
        let short = feedback("short").issue_url("about");
        assert!(!short.contains("Cut%20short"));
    }
}
