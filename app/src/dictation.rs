//! Voice-only corrections. Local repository aliases never affect typed text or arbitrary URLs.
use crate::quick::{resolve, Quick};
use std::{collections::HashMap, path::Path};

#[derive(Default)]
pub struct Vocabulary {
    repositories: HashMap<String, String>,
    profiles: HashMap<String, String>,
}

impl Vocabulary {
    pub fn load(directory: &Path) -> Self {
        let aliases = |file: &str| {
            let bytes = std::fs::read(directory.join(file)).ok()?;
            serde_json::from_slice::<HashMap<String, String>>(&bytes).ok()
        };
        let mut repositories = aliases("github-speech.json")
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, v)| {
                !v.is_empty()
                    && v.len() <= 100
                    && v.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
            })
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect::<HashMap<_, _>>();
        for key in ["c dive", "sea dive", "see dive"] {
            repositories
                .entry(key.into())
                .or_insert_with(|| "Seadive".into());
        }
        let profiles = aliases("github-profiles.json")
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, v)| {
                !k.trim().is_empty()
                    && !v.is_empty()
                    && v.len() <= 39
                    && v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect();
        Self {
            repositories,
            profiles,
        }
    }

    fn profile_request(&self, text: &str) -> Option<String> {
        let text = text.trim_end_matches(['.', '!', '?']);
        let lower = text.to_ascii_lowercase();
        let body = crate::quick::request(&lower);
        let tail = ["go to ", "open ", "visit "]
            .iter()
            .find_map(|p| body.strip_prefix(p))
            .unwrap_or(body);
        let rest = tail
            .strip_prefix("my github profile")
            .or_else(|| tail.strip_prefix("my profile"))?;
        if !rest.starts_with([' ', ',']) {
            return None;
        }
        let (spoken, query) = rest
            .split_once(" and search for ")
            .map_or((rest, None), |(name, q)| {
                (name, Some(&text[text.len() - q.len()..]))
            });
        let key = spoken
            .replace(',', " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let owner = self.profiles.get(&key)?;
        let mut task = format!("go to my GitHub profile {owner}");
        if let Some(query) = query {
            let term = self
                .repositories
                .get(&query.to_ascii_lowercase())
                .map_or(query, String::as_str);
            task.push_str(&format!(" and search for {term}"));
        }
        Some(task)
    }

    pub fn correct(&self, raw: &str) -> String {
        self.recognize(raw).0
    }

    /// The flag is true only for a complete, user-configured repository query.
    pub fn recognize(&self, raw: &str) -> (String, bool) {
        let text = spoken_request(raw);
        if text.contains("://") || text.contains('?') && text.contains('/') {
            return (text, false);
        }
        if let Some(task) = self.profile_request(&text) {
            return (task, false);
        }
        let clean = text.trim_end_matches(['.', '!', '?']);
        let lower = clean.to_ascii_lowercase();
        for scope in [
            " under my name",
            " under my profile",
            " under my account",
            " in my repositories",
        ] {
            if let Some(stem) = lower.strip_suffix(scope) {
                if let Some(Quick::Url(url)) = resolve(&clean[..stem.len()]) {
                    if let Some(query) = url.strip_prefix("https://github.com/search?q=") {
                        if let Some(repo) = self
                            .repositories
                            .get(&query.replace("%20", " ").to_ascii_lowercase())
                        {
                            return (format!("search GitHub for {repo}{scope}"), false);
                        }
                    }
                }
                return (text, false);
            }
        }
        // Change only an exact search phrase for an already recognized GitHub search.
        if let Some(Quick::Url(url)) = resolve(&text) {
            if let Some(query) = url.strip_prefix("https://github.com/search?q=") {
                let key = query.replace("%20", " ").to_ascii_lowercase();
                if let Some(repo) = self.repositories.get(&key) {
                    let corrected = format!("search GitHub for {repo}");
                    if crate::agent_runner::quick_command(&corrected).is_some() {
                        // Leave time for a trailing owner qualifier.
                        return (corrected, !repo.eq_ignore_ascii_case("seadive"));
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
    let cleaned = ["again, ", "again "]
        .iter()
        .find_map(|prefix| {
            cleaned
                .to_ascii_lowercase()
                .starts_with(prefix)
                .then(|| &cleaned[prefix.len()..])
        })
        .unwrap_or(cleaned);
    let cleaned = updraft_voice::normalize_dictation(cleaned);
    if matches!(
        cleaned
            .trim_end_matches(['.', '!', '?'])
            .to_ascii_lowercase()
            .as_str(),
        "facebook" | "face book" | "page book" | "pagebook"
    ) {
        return "open Facebook".into();
    }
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
    if crate::intent::plan(&cleaned).is_some() || crate::memory::TaskMemory::needs_context(&cleaned)
    {
        return cleaned;
    }

    // Recognizer spacing varies for compound names. Restrict repairs to a
    // destination slot and require a complete, safe plan after substitution.
    for (heard, canonical) in [
        ("page book", "Facebook"),
        ("pagebook", "Facebook"),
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
            let before = crate::quick::request(&folded[..i]);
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
