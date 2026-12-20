//! Narrow corrections for spoken commands. Never replace words throughout a transcript.

const GITHUB_VARIANTS: &[&str] = &[
    "get tub", "get hub", "git hub", "git tub", "gethub", "gettub", "gittub",
];

fn strip_any<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes.iter().find_map(|prefix| text.strip_prefix(prefix))
}

fn site_in_command(command: &str) -> Option<(&str, usize)> {
    let navigation = strip_any(
        command,
        &["open ", "go to ", "visit ", "navigate to ", "take me to "],
    );
    let search = strip_any(command, &["search on ", "search "]);
    let target = navigation.or(search).unwrap_or(command);

    for &variant in GITHUB_VARIANTS {
        let Some(rest) = target.strip_prefix(variant) else {
            continue;
        };
        let rest = rest.strip_prefix(',').unwrap_or(rest);
        let leads_to_search = strip_any(rest, &[" and then ", " and ", " then ", " "])
            .is_some_and(|s| s == "search" || s.starts_with("search "));
        if (navigation.is_some() && rest.is_empty())
            || (search.is_some() && rest.starts_with(" for "))
            || (search.is_none() && leads_to_search)
        {
            return Some((target, variant.len()));
        }
    }

    // Only accept a trailing destination with an explicit query introducer.
    // In particular, leave "search Google for ..." entirely alone.
    let query = strip_any(command, &["search for ", "find ", "look for ", "look up "])?;
    let (terms, site) = query.rsplit_once(" on ")?;
    if !terms.trim().is_empty() && GITHUB_VARIANTS.contains(&site) {
        return Some((site, site.len()));
    }
    None
}

/// Repair a misheard GitHub destination while preserving the original query,
/// punctuation and capitalization. Call only for speech, never typed text.
pub fn normalize_dictation(text: &str) -> String {
    // ASCII folding keeps byte offsets valid even for multilingual queries.
    let lower = text.to_ascii_lowercase();
    let command = lower.trim_end().trim_end_matches(['.', '?', '!']);
    let command = command
        .strip_suffix(" please")
        .unwrap_or(command)
        .trim_end_matches(',');
    let body = command.trim_start();
    let body = strip_any(body, &["could you ", "can you ", "would you "]).unwrap_or(body);
    let body = strip_any(body, &["please, ", "please "]).unwrap_or(body);
    // Dictation can insert a pause after the command verb. Only remove
    // that comma in a site-first search, leaving query punctuation alone.
    for site in GITHUB_VARIANTS.iter().copied().chain(["github"]) {
        if let Some(rest) = body.strip_prefix(site) {
            if let Some(query) = rest.strip_prefix(" search, ") {
                let start = command.len() - body.len();
                let end = command.len() - query.len();
                return format!("{}GitHub search {}", &text[..start], &text[end..]);
            }
        }
    }
    let mut result = text.to_owned();
    if let Some((target, len)) = site_in_command(body) {
        let start = command.len() - target.len();
        result.replace_range(start..start + len, "GitHub");
    }
    result
}
