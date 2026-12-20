//! Voice-only corrections. Local repository aliases never affect typed text or arbitrary URLs.
use crate::quick::{resolve, Quick};
use std::{collections::HashMap, path::Path};

#[derive(Default)]
pub struct Vocabulary(HashMap<String, String>);

impl Vocabulary {
    pub fn load(directory: &Path) -> Self {
        let path = directory.join("github-speech.json");
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        let Ok(mapping) = serde_json::from_slice::<HashMap<String, String>>(&bytes) else {
            tracing::warn!("Invalid github-speech.json");
            return Self::default();
        };
        Self(
            mapping
                .into_iter()
                .filter(|(_, v)| {
                    !v.is_empty()
                        && v.len() <= 100
                        && v.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
                })
                .map(|(k, v)| (k.to_ascii_lowercase(), v))
                .collect(),
        )
    }

    pub fn correct(&self, raw: &str) -> String {
        self.recognize(raw).0
    }

    /// The flag is true only for a complete, user-configured repository query.
    pub fn recognize(&self, raw: &str) -> (String, bool) {
        let text = spoken_request(raw);
        if self.0.is_empty() || text.contains("://") || text.contains('?') && text.contains('/') {
            return (text, false);
        }
        // Change only an exact search phrase for an already recognized GitHub search.
        if let Some(Quick::Url(url)) = resolve(&text) {
            if let Some(query) = url.strip_prefix("https://github.com/search?q=") {
                let key = query.replace("%20", " ").to_ascii_lowercase();
                if let Some(repo) = self.0.get(&key) {
                    let corrected = format!("search GitHub for {repo}");
                    if crate::agent_runner::quick_command(&corrected).is_some() {
                        return (corrected, true);
                    }
                }
            }
        }
        (text, false)
    }
}

// Accept a correction only when both halves are independently understood.
// "Type 'actually ...'" and other arbitrary content never become instructions.
fn spoken_request(raw: &str) -> String {
    let raw = raw.trim();
    let lower = raw.to_ascii_lowercase();
    let cleaned = [
        "hey seadive, ",
        "hey seadive ",
        "seadive, ",
        "um, ",
        "uh, ",
        "okay, ",
    ]
    .iter()
    .find(|prefix| lower.starts_with(**prefix))
    .map_or(raw, |prefix| &raw[prefix.len()..]);
    let cleaned = updraft_voice::normalize_dictation(cleaned);
    let folded = cleaned.to_ascii_lowercase();
    for marker in [", no, i mean ", ", actually ", ", sorry, ", " no i mean "] {
        if let Some(i) = folded.find(marker) {
            let prior = &cleaned[..i];
            let updated = updraft_voice::normalize_dictation(&cleaned[i + marker.len()..]);
            if crate::intent::plan(prior).is_some() && crate::intent::plan(&updated).is_some() {
                return updated;
            }
        }
    }
    if crate::intent::plan(&cleaned).is_some() {
        return cleaned;
    }

    // Recognizer spacing varies for compound names. Restrict repairs to a
    // destination slot and require a complete, safe plan after substitution.
    for (heard, canonical) in [
        ("duck duck go", "DuckDuckGo"),
        ("g mail", "Gmail"),
        ("you tube", "YouTube"),
        ("stack over flow", "Stack Overflow"),
        ("git hub", "GitHub"),
        ("get hub", "GitHub"),
        ("get tub", "GitHub"),
        ("vs. code", "VS Code"),
        ("visual studio coat", "Visual Studio Code"),
    ] {
        for (i, _) in folded.match_indices(heard) {
            let before = &folded[..i];
            let after = &folded[i + heard.len()..];
            let destination = matches!(
                before,
                "" | "open "
                    | "launch "
                    | "go to "
                    | "navigate to "
                    | "visit "
                    | "search "
                    | "search on "
                    | "look up on "
            ) || (before.ends_with(" on ")
                && after.trim_matches(['.', '!', '?']).is_empty()
                && ["search for ", "find ", "look up "]
                    .iter()
                    .any(|p| before.starts_with(p)));
            if destination && (after.is_empty() || after.starts_with([' ', ',', '.', '!', '?'])) {
                // Do not edit a domain or a URL supplied by the speaker.
                if after.starts_with('.') && after.len() > 1 {
                    continue;
                }
                let mut candidate = cleaned.clone();
                candidate.replace_range(i..i + heard.len(), canonical);
                if crate::intent::plan(&candidate).is_some() {
                    return candidate;
                }
            }
        }
    }
    updraft_voice::normalize_dictation(raw)
}

// Shorten silence only for a complete local plan. Keep the full window for
// "go to ...", incomplete queries, and instructions that need screen context.
pub fn endpoint_hint(text: &str, exact_alias: bool) -> Option<std::time::Duration> {
    let plan = crate::intent::plan(text)?;
    let terms = plan.search_terms(text)?;
    if exact_alias {
        return Some(std::time::Duration::from_millis(320));
    }
    let (head, tail) = terms.rsplit_once("%20")?;
    if head.is_empty()
        || tail.len() < 2
        || matches!(
            tail.to_ascii_lowercase().as_str(),
            "and"
                | "or"
                | "in"
                | "at"
                | "to"
                | "the"
                | "for"
                | "of"
                | "on"
                | "with"
                | "near"
                | "from"
                | "by"
                | "about"
                | "around"
                | "that"
        )
    {
        return None;
    }
    Some(std::time::Duration::from_millis(500))
}
