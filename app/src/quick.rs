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
        "facebook" | "face book" | "facebook.com" => ("www.facebook.com", "/search/top/?q="),
        "github" | "git hub" | "github.com" => ("github.com", "/search?q="),
        "youtube" | "you tube" | "youtube.com" => ("www.youtube.com", "/results?search_query="),
        "google" | "google.com" => ("www.google.com", "/search?q="),
        "google maps" | "maps.google.com" => ("www.google.com", "/maps/search/?api=1&query="),
        "duckduckgo" | "duckduckgo.com" => ("duckduckgo.com", "/?q="),
        "bing" | "bing.com" => ("www.bing.com", "/search?q="),
        "pypi" | "pypi.org" => ("pypi.org", "/search/?q="),
        "mdn" | "developer.mozilla.org" => ("developer.mozilla.org", "/en-US/search?q="),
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

// Fixed read-only pages. An account's default landing page is fine for
// navigation, but never guess which account to search for private content.
fn page(name: &str) -> Option<&'static str> {
    Some(match name {
        "gmail" => "mail.google.com",
        "gmail inbox" => "mail.google.com/mail/#inbox",
        "gmail drafts" => "mail.google.com/mail/#drafts",
        "gmail sent" | "gmail sent mail" => "mail.google.com/mail/#sent",
        "google drive" => "drive.google.com",
        "google maps" => "maps.google.com",
        "google calendar" => "calendar.google.com",
        "google docs" => "docs.google.com",
        "google sheets" => "sheets.google.com",
        "google slides" => "slides.google.com",
        "google meet" => "meet.google.com",
        "google photos" => "photos.google.com",
        "google translate" => "translate.google.com",
        "github notifications" => "github.com/notifications",
        "github issues" => "github.com/issues",
        "github pull requests" => "github.com/pulls",
        "youtube charts" => "charts.youtube.com",
        "youtube trending" | "youtube trending videos" => "charts.youtube.com/charts/TrendingVideos",
        "youtube subscriptions" => "www.youtube.com/feed/subscriptions",
        "youtube history" => "www.youtube.com/feed/history",
        "youtube watch later" => "www.youtube.com/playlist?list=WL",
        _ => return None,
    })
}

fn app_name(name: &str) -> Option<&'static str> {
    let name = name.strip_prefix("the ").unwrap_or(name);
    let name = name.strip_suffix(" app").unwrap_or(name);
    let name = match name {
        "chrome" => "Google Chrome",
        "edge" => "Microsoft Edge",
        "brave" => "Brave Browser",
        "apple music" => "Music",
        "apple mail" => "Mail",
        "apple maps" => "Maps",
        "apple notes" => "Notes",
        "system preferences" => "System Settings",
        "word" => "Microsoft Word",
        "excel" => "Microsoft Excel",
        "powerpoint" => "Microsoft PowerPoint",
        "outlook" => "Microsoft Outlook",
        "teams" => "Microsoft Teams",
        "vs code" | "vscode" => "Visual Studio Code",
        _ => [
            "Safari",
            "Google Chrome",
            "Firefox",
            "Microsoft Edge",
            "Brave Browser",
            "Arc",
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
            "Voice Memos",
            "Disk Utility",
            "QuickTime Player",
            "Pages",
            "Keynote",
            "Numbers",
            "Clock",
            "Weather",
            "Freeform",
            "Books",
            "Podcasts",
            "Shortcuts",
            "Microsoft Word",
            "Microsoft Excel",
            "Microsoft PowerPoint",
            "Microsoft Outlook",
            "Microsoft Teams",
            "Visual Studio Code",
            "Xcode",
            "Slack",
            "Discord",
            "Spotify",
            "Zoom",
            "Notion",
            "Figma",
            "Obsidian",
            "WhatsApp",
            "Telegram",
        ]
        .iter()
        .copied()
        .find(|app| app.eq_ignore_ascii_case(name))?,
    };
    Some(name)
}

fn app(name: &str) -> Option<Quick> {
    app_name(name).map(|name| Quick::App(name.into()))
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

// Don't forward local references, instructions, or a second destination
// as a search parameter. Ambiguous requests need the normal agent.
fn needs_context(lower: &str) -> bool {
    const REFERENCES: &[&str] = &[
        "my",
        "our",
        "your",
        "clipboard",
        "selected",
        "highlighted",
        "inbox",
        "private",
        "this",
        "that",
        "here",
        "emails",
        "messages",
        "attachments",
    ];
    const CONNECTORS: &[&str] = &[
        "and",
        "then",
        "also",
        "afterwards",
        "next",
        "&&",
        "||",
        "before",
        "after",
        "while",
        "but",
        "without",
        "instead",
        "using",
        "via",
        "on",
    ];
    if matches!(lower, "it" | "these" | "those" | "them")
        || lower
            .split_whitespace()
            .any(|word| REFERENCES.contains(&word) || CONNECTORS.contains(&word))
        || [
            "current page",
            "current tab",
            "current window",
            "current document",
            "current file",
            "the screen",
            "the desktop",
            "the selection",
            "in notes",
            "in mail",
            "in files",
            "in finder",
            "from notes",
            "from mail",
            "in the browser",
        ]
        .iter()
        .any(|s| lower.contains(s))
    {
        return true;
    }
    [" in ", " with ", " from "].iter().any(|sep| {
        lower.rsplit_once(sep).is_some_and(|(_, target)| {
            let target = target.trim_start();
            app_name(target).is_some() || page(target).is_some() || site(target).is_some()
        })
    })
}

fn search(destination: Site, query: &str) -> Option<Quick> {
    let query = query.trim();
    let lower = query.to_ascii_lowercase();
    if destination.host == "www.youtube.com" && lower == "charts" {
        return Some(Quick::Url("https://charts.youtube.com".into()));
    }
    // YouTube retired /feed/trending. Keep specific topics as exact searches.
    if destination.host == "www.youtube.com"
        && matches!(lower.strip_prefix("the ").unwrap_or(&lower),
            "trending" | "trending videos" | "videos trending" | "trending videos today"
            | "trending videos right now" | "what's trending" | "what’s trending"
            | "what is trending" | "top trending videos") {
        return Some(Quick::Url("https://charts.youtube.com/charts/TrendingVideos".into()));
    }
    if query.is_empty()
        || matches!(
            lower.as_str(),
            "for" | "search" | "search for" | "look up" | "find"
        )
        || query.contains([';', ','])
        || lower.split(" & ").skip(1).any(|part| {
            part.contains(' ')
                || matches!(
                    part,
                    "copy" | "paste" | "send" | "open" | "play" | "delete" | "share"
                )
        })
        || [". ", "? ", "! "].iter().any(|s| lower.contains(s))
        || needs_context(&lower)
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
    // Prefer "Google Maps" over "Google". A longer name without its own
    // search endpoint (e.g. Google Drive) must never become a web search.
    let first = text.find(' ')?;
    let second = text[first + 1..].find(' ').map(|i| first + 1 + i);
    for i in second.into_iter().chain(std::iter::once(first)) {
        let name = text[..i].trim_end_matches(',').to_ascii_lowercase();
        if let Some(dest) = site(&name) {
            return Some((dest, text[i + 1..].trim_start()));
        }
        if page(&name).is_some() || app_name(&name).is_some() {
            return None;
        }
    }
    None
}

fn site_search(text: &str) -> Option<Quick> {
    let (dest, rest) = site_prefix(strip(text, "on ").unwrap_or(text))?;
    let rest = strip_any(rest, &["and then ", "and ", "then ", "to "]).unwrap_or(rest);
    let topic = strip(rest, "show me ").unwrap_or(rest);
    if dest.host == "www.youtube.com" && matches!(topic.to_ascii_lowercase().as_str(),
        "trending" | "trending videos" | "the trending videos" | "charts" | "what is trending" | "what’s trending" | "what's trending") {
        return search(dest,topic);
    }
    let terms = strip_any(
        rest,
        &[
            "search for ",
            "search ",
            "look up ",
            "look for ",
            "find me ",
            "find ",
            "searching for ",
            "looking up ",
            "looking for ",
            "finding ",
        ],
    )?;
    search(dest, terms)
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

const OPEN: &[&str] = &["open up ", "open ", "pull up ", "bring up ", "opening "];
const LAUNCH: &[&str] = &["launch ", "start up ", "start ", "switch to ", "launching "];
const NAVIGATE: &[&str] = &[
    "go to ",
    "visit ",
    "navigate to ",
    "take me to ",
    "head to ",
    "going to ",
];

pub(crate) fn request(text: &str) -> &str {
    let polite = &["please ", "please, "];
    let text = strip_any(text, polite).unwrap_or(text);
    let text = strip_any(
        text,
        &[
            "can you ",
            "could you ",
            "would you mind ",
            "would you ",
            "will you ",
            "i want you to ",
            "i'd like you to ",
        ],
    )
    .unwrap_or(text);
    let text = strip_any(text, polite).unwrap_or(text);
    strip(text, "just ").unwrap_or(text)
}

// Only a generic browser may use the system default. A named browser
// requires a separate launch target which Quick::Url cannot represent.
fn default_browser_request(text: &str) -> Option<&str> {
    let target = strip_any(text, OPEN).or_else(|| strip_any(text, LAUNCH))?;
    let target = strip_any(target, &["the ", "my "]).unwrap_or(target);
    let rest = strip_any(target, &["default browser", "web browser", "browser"])?;
    strip_any(
        rest,
        &[
            ", and then ",
            ", and ",
            ", then ",
            ", ",
            " and then ",
            " and ",
            " then ",
            " to ",
        ],
    )
}

pub fn resolve(text: &str) -> Option<Quick> {
    let text = text.trim();
    if text.chars().any(char::is_control) || sensitive(&text.to_ascii_lowercase()) {
        return None;
    }
    let text = request(text);
    if let Some(command) = default_browser_request(text) {
        return resolve_command(command).filter(|action| matches!(action, Quick::Url(_)));
    }
    resolve_command(text)
}

fn resolve_command(text: &str) -> Option<Quick> {
    // A final punctuation mark can be part of a URL. Check complete links
    // before removing sentence punctuation supplied by dictation.
    let target = strip_any(text, OPEN)
        .or_else(|| strip_any(text, NAVIGATE))
        .unwrap_or(text);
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
    let lower = text.to_ascii_lowercase();
    let text = [" for me", " please"]
        .iter()
        .find_map(|suffix| lower.strip_suffix(suffix))
        .map_or(text, |body| text[..body.len()].trim_end_matches(','));

    if let Some(target) = strip_any(text, LAUNCH) {
        return app(&target.to_ascii_lowercase());
    }
    let open = strip_any(text, OPEN);
    if let Some(target) = open.or_else(|| strip_any(text, NAVIGATE)) {
        let name = target.to_ascii_lowercase();
        if open.is_some() {
            if let Some(action) = app(&name) {
                return Some(action);
            }
        }
        if let Some(path) = page(name.strip_prefix("my ").unwrap_or(&name)) {
            return Some(Quick::Url(format!("https://{path}")));
        }
        if target.contains(' ') {
            if let Some(action) = site_search(target).or_else(|| github_repo(target)) {
                return Some(action);
            }
        }
        if name.contains('.') || name.contains('/') {
            return address(target);
        }
        let host = site(&name)?.host;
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
        let target = strip(rest, "on ").unwrap_or(rest).to_ascii_lowercase();
        if page(&target).is_some() || site(&target).is_some() || app_name(&target).is_some() {
            return None;
        }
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
    } else if let Some(rest) = strip_any(text, &["find me ", "find ", "look for "]) {
        return search_on(rest);
    } else {
        strip(text, "look up ")?
    };
    let lower = query.to_ascii_lowercase();
    if lower.contains(" on ")
        || lower
            .rsplit_once(" in ")
            .is_some_and(|(_, name)| site(name).is_some())
    {
        return search_on(query);
    }
    search(web, query)
}

fn search_on(query: &str) -> Option<Quick> {
    let lower = query.to_ascii_lowercase();
    let (terms, name) = lower
        .rsplit_once(" on ")
        .or_else(|| lower.rsplit_once(" in "))?;
    search(site(name)?, &query[..terms.len()])
}
