//! Short-lived navigation context. Only a successful launch can teach a
//! destination or an explicitly supplied identity. Never retain task text.
use crate::{intent, quick};
use std::time::{Duration, Instant};
use updraft_protocol::{assess, Command, Risk};

const TTL: Duration = Duration::from_secs(15 * 60);
const MAX_SITES: usize = 12;
const GITHUB_SEARCH: &str = "https://github.com/search?q=";

#[derive(Default)]
pub struct TaskMemory {
    // Most recent successful destination per host, newest last.
    sites: Vec<(Instant, String)>,
    github_owner: Option<(Instant, String)>,
}

fn fresh(then: Instant, now: Instant) -> bool {
    now.checked_duration_since(then)
        .is_some_and(|age| age < TTL)
}

fn host(url: &str) -> Option<&str> {
    Some(
        url.strip_prefix("https://")?
            .split(['/', '?', '#'])
            .next()?
            .trim_start_matches("www."),
    )
}

fn quick_url(task: &str) -> Option<String> {
    match quick::resolve(task)? {
        quick::Quick::Url(url) => Some(url),
        _ => None,
    }
}

enum Reference {
    Latest,
    Site(String),
    GitHub {
        owner: Option<String>,
        search: Option<String>,
    },
}

impl TaskMemory {
    /// A recognized follow-up without history should prompt for clarification.
    pub fn needs_context(task: &str) -> bool {
        matches!(
            reference(task),
            Some(Reference::Latest | Reference::Site(_) | Reference::GitHub { owner: None, .. })
        )
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn resolve(&self, task: &str, now: Instant) -> Option<String> {
        let (url, _) = self.destination(task, now)?;
        Some(format!("open {url}"))
    }

    pub fn remember(&mut self, task: &str, url: &str, now: Instant) {
        self.sites.retain(|(when, _)| fresh(*when, now));
        if self
            .github_owner
            .as_ref()
            .is_some_and(|(when, _)| !fresh(*when, now))
        {
            self.github_owner = None;
        }
        if url.len() > 1024 || host(url).is_none() {
            return;
        }
        if let Some((expected, owner)) = self.destination(task, now) {
            if expected != url {
                return;
            }
            if let Some(owner) = owner {
                self.github_owner = Some((now, owner));
            }
        } else if !public_destination(task, url) {
            return;
        }
        self.sites
            .retain(|(_, previous)| host(previous) != host(url));
        if self.sites.len() == MAX_SITES {
            self.sites.remove(0);
        }
        self.sites.push((now, url.to_owned()));
    }

    fn destination(&self, task: &str, now: Instant) -> Option<(String, Option<String>)> {
        let mut recent = self
            .sites
            .iter()
            .rev()
            .filter(|(when, _)| fresh(*when, now));
        match reference(task)? {
            Reference::Latest => Some((recent.next()?.1.clone(), None)),
            Reference::Site(home) => {
                let (_, url) = recent.find(|(_, url)| host(url) == host(&home))?;
                Some((url.clone(), None))
            }
            Reference::GitHub { owner, search } => {
                let name = owner.as_deref().or_else(|| {
                    self.github_owner
                        .as_ref()
                        .filter(|(when, _)| fresh(*when, now))
                        .map(|(_, name)| name.as_str())
                })?;
                let url = match search {
                    Some(base) => format!("{base}%20user%3A{name}&type=repositories"),
                    None => format!("https://github.com/{name}"),
                };
                matches!(assess(&Command::Url { url: url.clone() }, task), Risk::Safe)
                    .then_some((url, owner))
            }
        }
    }
}

fn reference(task: &str) -> Option<Reference> {
    if task.chars().any(char::is_control) {
        return None;
    }
    let body = quick::request(task.trim()).trim_end_matches(['.', '?', '!']);
    let lower = body.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "do that again"
            | "do it again"
            | "repeat that"
            | "repeat the last task"
            | "open it again"
            | "go back there"
    ) {
        return Some(Reference::Latest);
    }
    if let Some(name) = strip_any(
        &lower,
        &["go back to ", "return to ", "back to ", "reopen "],
    ) {
        let home = quick_url(&format!("go to {name}"))?;
        return (!home.strip_prefix("https://")?.contains(['/', '?', '#']))
            .then_some(Reference::Site(home));
    }
    if let Some(stem) = [
        " under my name",
        " under my profile",
        " under my account",
        " in my repositories",
    ]
    .iter()
    .find_map(|suffix| lower.strip_suffix(suffix))
    {
        return Some(Reference::GitHub {
            owner: None,
            search: Some(repository_search(&body[..stem.len()])?),
        });
    }

    let target = strip_any(&lower, &["open ", "go to ", "visit "]).unwrap_or(&lower);
    let tail = target
        .strip_prefix("my github profile")
        .or_else(|| target.strip_prefix("my github username"))
        .or_else(|| {
            target
                .strip_prefix("my profile")
                .filter(|s| s.contains(" and search "))
        })?;
    if !tail.is_empty() && !tail.starts_with([' ', ',', ':']) {
        return None;
    }
    let (identity, query) = tail
        .split_once(" and search ")
        .map_or((tail, None), |(name, terms)| (name, Some(terms)));
    let identity = identity.trim_start_matches([',', ':', ' ']);
    let identity = identity.strip_prefix("is ").unwrap_or(identity);
    let owner = if identity.is_empty() {
        None
    } else {
        let name = identity.trim_end_matches(',');
        let name = name.strip_prefix('@').unwrap_or(name);
        if !valid_owner(name) {
            return None;
        }
        Some(name.to_owned())
    };
    let search = if let Some(terms) = query {
        let terms = terms.strip_prefix("for ").unwrap_or(terms);
        Some(repository_search(&format!(
            "search GitHub for {}",
            &body[body.len() - terms.len()..]
        ))?)
    } else {
        None
    };
    Some(Reference::GitHub { owner, search })
}

// Keep GitHub qualifiers and URL parameters out of the user-supplied name.
fn repository_search(task: &str) -> Option<String> {
    let base = quick_url(task)?;
    let query = base.strip_prefix(GITHUB_SEARCH)?;
    if sensitive(task)
        || !query.split("%20").all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        })
    {
        return None;
    }
    Some(base)
}

fn strip_any<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes.iter().find_map(|prefix| text.strip_prefix(prefix))
}

fn valid_owner(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 39
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !matches!(
            name,
            "logout" | "login" | "settings" | "notifications" | "search" | "delete" | "is" | "and"
        )
        && !sensitive(name)
        && quick_url(&format!("open https://github.com/{name}")).is_some()
}

fn sensitive(task: &str) -> bool {
    let lower = task.to_ascii_lowercase();
    ["token", "secret", "private", "credential"]
        .iter()
        .any(|s| lower.contains(s))
}

// Never replay a pasted link with a path, query or fragment. Only the
// shortcut parser can supply a search endpoint and encode its parameters.
fn public_destination(task: &str, url: &str) -> bool {
    let Some(plan) = intent::plan(task) else {
        return false;
    };
    if !matches!(&plan.command, Command::Url { url: actual } if actual == url) {
        return false;
    }
    let Some(address) = url.strip_prefix("https://") else {
        return false;
    };
    let body = task.trim_end_matches(['.', '?', '!']);
    if body.contains(['?', '#', '@', '=', '%']) || sensitive(body) {
        return false;
    }
    if !address
        .strip_suffix('/')
        .unwrap_or(address)
        .contains(['/', '?', '#'])
    {
        return true;
    }
    if let Some((owner, repo)) = address
        .strip_prefix("github.com/")
        .and_then(|path| path.split_once('/'))
    {
        // Only explicit "GitHub owner/repo" shortcuts, never pasted paths.
        return valid_owner(owner)
            && !repo.contains('/')
            && !body.to_ascii_lowercase().contains("github.com/");
    }
    plan.search_terms(task).is_some() || url.starts_with("https://www.amazon.com/s?k=")
}
