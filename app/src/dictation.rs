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
        let text = updraft_voice::normalize_dictation(raw);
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
