//! Local, single-action shortcuts. Leave uncertain requests to the normal agent.

use std::fmt::Write;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Quick {
    Url(String),
    App(String),
}

// Keep these destinations in sync with the on-device router. Never construct a
// search endpoint by guessing from an arbitrary domain.
struct Site {
    host: &'static str,
    search: &'static str,
}

fn site(name: &str) -> Option<Site> {
    let name = name.strip_prefix("https://").unwrap_or(name);
    let name = name.strip_prefix("www.").unwrap_or(name);
    let (host, search) = match name.trim_end_matches('/') {
        "github" | "git hub" | "github.com" => ("github.com", "/search?q="),
        "youtube" | "you tube" | "youtube.com" => ("www.youtube.com", "/results?search_query="),
        "google" | "google.com" => ("www.google.com", "/search?q="),
        "wikipedia" | "wikipedia.org" | "en.wikipedia.org" => {
            ("en.wikipedia.org", "/w/index.php?search=")
        }
        "amazon" | "amazon.com" => ("www.amazon.com", "/s?k="),
        "reddit" | "reddit.com" => ("www.reddit.com", "/search/?q="),
        "x" | "twitter" | "x.com" | "twitter.com" => ("x.com", "/search?q="),
        "linkedin" | "linked in" | "linkedin.com" => {
            ("www.linkedin.com", "/search/results/all/?keywords=")
        }
        "stack overflow" | "stackoverflow" | "stackoverflow.com" => {
            ("stackoverflow.com", "/search?q=")
        }
        "npm" | "npmjs.com" => ("www.npmjs.com", "/search?q="),
        "crates.io" => ("crates.io", "/search?q="),
        _ => return None,
    };
    Some(Site { host, search })
}

fn app(name: &str) -> Option<Quick> {
    let name = match name {
        "chrome" => "Google Chrome",
        "vs code" | "vscode" => "Visual Studio Code",
        _ => [
            "Safari",
            "Google Chrome",
            "Firefox",
            "Microsoft Edge",
            "Finder",
            "Mail",
            "Messages",
            "Calendar",
            "Notes",
            "Reminders",
            "Music",
            "Photos",
            "Maps",
            "FaceTime",
            "Contacts",
            "Calculator",
            "Preview",
            "TextEdit",
            "Terminal",
            "System Settings",
            "App Store",
            "Activity Monitor",
            "Visual Studio Code",
            "Xcode",
            "Slack",
            "Discord",
            "Spotify",
            "Zoom",
            "Notion",
        ]
        .into_iter()
        .find(|app| app.eq_ignore_ascii_case(name))?,
    };
    Some(Quick::App(name.into()))
}

/// Accept only ordinary DNS names with an optional HTTPS scheme and URL suffix.
/// In particular, exclude userinfo, ports, IP literals and escaped hostnames.
fn address(target: &str) -> Option<Quick> {
    let rest = strip(target, "https://").unwrap_or(target);
    let host = rest.split(['/', '?', '#']).next()?;
    let (_, tld) = host.rsplit_once('.')?;
    if host.len() > 253
        || tld.len() < 2
        || !tld.bytes().all(|c| c.is_ascii_alphabetic())
        || tld.eq_ignore_ascii_case("local")
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        || !rest.bytes().all(|c| c.is_ascii_graphic())
        || rest.contains(['\\', '"', '<', '>', '`'])
    {
        return None;
    }
    Some(Quick::Url(format!("https://{rest}")))
}

// ASCII command words can be matched case-insensitively without changing byte
// offsets in the original, possibly non-ASCII, query.
fn strip<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())?
        .eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn strip_any<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes.iter().find_map(|prefix| strip(text, prefix))
}

fn sensitive(text: &str) -> bool {
    let mut digits = 0;
    for byte in text.bytes() {
        match byte {
            b'0'..=b'9' => digits += 1,
            b' ' | b'-' => continue,
            _ => digits = 0,
        }
        if digits >= 13 {
            return true;
        }
    }
    [
        "password",
        "passcode",
        "api key",
        "api_key",
        "apikey",
        "api-key",
        "access token",
        "auth token",
        "token=",
        "secret=",
        "bearer ",
        "ghp_",
        "github_pat_",
        "xox",
        "akia",
        "sk-",
    ]
    .iter()
    .any(|marker| text.contains(marker))
        || text
            .split_whitespace()
            .any(|word| word.contains('@') && word.contains(':'))
}

fn search(destination: Site, query: &str) -> Option<Quick> {
    let query = query.trim();
    let lower = query.to_ascii_lowercase();
    if query.is_empty()
        || matches!(lower.as_str(), "for" | "on")
        || query.contains([';', ','])
        || lower.split(" & ").skip(1).any(|part| part.contains(' '))
        || [". ", "? ", "! "].iter().any(|s| lower.contains(s))
        || lower.split_whitespace().any(|word| {
            matches!(
                word,
                "and" | "then" | "also" | "afterwards" | "next" | "&&" | "||"
            )
        })
        || lower
            .rsplit_once(" on ")
            .and_then(|(_, name)| site(name))
            .is_some()
    {
        return None;
    }
    let mut url = format!("https://{}{}", destination.host, destination.search);
    for byte in query.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                url.push(byte as char)
            }
            _ => write!(url, "%{byte:02X}").unwrap(),
        }
    }
    Some(Quick::Url(url))
}

// Site names can contain two words (e.g. "Stack Overflow"). Keep the
// original query bytes, even for mixed case and non-ASCII input.
fn site_prefix(text: &str) -> Option<(Site, &str)> {
    for (i, _) in text.match_indices(' ').take(2) {
        let name = text[..i].trim_end_matches(',').to_ascii_lowercase();
        if let Some(dest) = site(&name) {
            return Some((dest, text[i + 1..].trim_start()));
        }
    }
    None
}

fn site_search(text: &str) -> Option<Quick> {
    let (dest, rest) = site_prefix(text)?;
    let rest = strip_any(rest, &["and then ", "and ", "then "]).unwrap_or(rest);
    let terms = strip(rest, "search ")?;
    search(dest, strip(terms, "for ").unwrap_or(terms))
}

// Never infer a GitHub destination from a local-looking path on its own.
fn github_repo(target: &str) -> Option<Quick> {
    let target = strip(target, "the ").unwrap_or(target);
    let path = if let Some((dest, path)) = site_prefix(target) {
        (dest.host == "github.com").then_some(path)?
    } else {
        let lower = target.to_ascii_lowercase();
        let (path, name) = lower.rsplit_once(" on ")?;
        (site(name)?.host == "github.com").then_some(&target[..path.len()])?
    };
    let path = strip_any(path, &["repo ", "repository "]).unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    if owner.is_empty()
        || owner.len() > 39
        || owner.starts_with('-')
        || owner.ends_with('-')
        || !owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || matches!(repo, "" | "." | "..")
        || repo.len() > 100
        || !repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }
    Some(Quick::Url(format!("https://github.com/{path}")))
}

const NAVIGATE: &[&str] = &["open ", "go to ", "visit ", "navigate to ", "take me to "];

pub fn resolve(text: &str) -> Option<Quick> {
    let text = text.trim();
    if text.chars().any(char::is_control) || sensitive(&text.to_ascii_lowercase()) {
        return None;
    }
    let text = strip_any(text, &["can you ", "could you ", "would you "]).unwrap_or(text);
    let text = strip_any(text, &["please ", "please, "]).unwrap_or(text);

    // A final punctuation mark can be part of a URL. Check complete links
    // before removing sentence punctuation supplied by dictation.
    let target = strip_any(text, NAVIGATE).unwrap_or(text);
    if !target.contains(' ')
        && (strip(target, "https://").is_some()
            || target.contains('/')
            || target
                .split_once(['?', '#'])
                .is_some_and(|(host, suffix)| host.contains('.') && !suffix.is_empty()))
    {
        return address(target);
    }
    let text = text.trim_end_matches(['.', '?', '!']);
    let text = if text.to_ascii_lowercase().ends_with(" please") {
        text[..text.len() - " please".len()].trim_end_matches(',')
    } else {
        text
    };

    if let Some(target) = strip_any(text, &["launch ", "start "]) {
        return app(&target.to_ascii_lowercase());
    }
    if let Some(target) = strip_any(text, NAVIGATE) {
        let name = target.to_ascii_lowercase();
        if strip(text, "open ").is_some() {
            if let Some(action) = app(&name) {
                return Some(action);
            }
        }
        if target.contains(' ') {
            if let Some(action) = site_search(target).or_else(|| github_repo(target)) {
                return Some(action);
            }
        }
        if name.contains('.') || name.contains('/') {
            return address(target);
        }
        let host = match name.as_str() {
            "gmail" => "mail.google.com",
            "google drive" => "drive.google.com",
            "google maps" => "maps.google.com",
            _ => site(&name)?.host,
        };
        return Some(Quick::Url(format!("https://{host}")));
    }

    // Bare domains must match a known site, so notes.md isn't a website.
    let lower = text.to_ascii_lowercase();
    if lower.contains('.') && site(&lower).is_some() {
        return address(text);
    }
    if let Some(action) = site_search(text).or_else(|| github_repo(text)) {
        return Some(action);
    }

    let web = site("google")?;
    let query = if let Some(rest) = strip(text, "search ") {
        if let Some(query) = strip(rest, "for ") {
            query
        } else if let Some(query) = strip_any(rest, &["the web for ", "web for "]) {
            return search(web, query);
        } else if let Some((dest, terms)) = site_prefix(strip(rest, "on ").unwrap_or(rest)) {
            // In "search X on GitHub", X is the query, even though it is
            // also a site name.
            if strip(terms, "on ").is_some() {
                return search_on(rest);
            }
            return search(dest, strip(terms, "for ").unwrap_or(terms));
        } else if !rest.to_ascii_lowercase().contains(" for ") {
            return search_on(rest);
        } else {
            // "Search my notes" might mean local data.
            return None;
        }
    } else if let Some(rest) = strip_any(text, &["find ", "look for "]) {
        return search_on(rest);
    } else {
        strip(text, "look up ")?
    };
    if query.to_ascii_lowercase().contains(" on ") {
        return search_on(query);
    }
    search(web, query)
}

fn search_on(query: &str) -> Option<Quick> {
    let lower = query.to_ascii_lowercase();
    let (terms, name) = lower.rsplit_once(" on ")?;
    search(site(name)?, &query[..terms.len()])
}
