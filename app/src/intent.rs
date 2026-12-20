//! A direct plan must account for the whole instruction, including the browser.
use crate::quick::{resolve, Quick};
use updraft_protocol::{assess, Command, Risk};

#[derive(Debug, PartialEq, Eq)]
pub struct DirectPlan {
    pub command: Command,
    pub browser: Option<&'static str>,
}

const BROWSERS: &[(&str, &str)] = &[
    ("google chrome", "Google Chrome"),
    ("chrome", "Google Chrome"),
    ("safari", "Safari"),
    ("firefox", "Firefox"),
    ("microsoft edge", "Microsoft Edge"),
    ("edge", "Microsoft Edge"),
    ("brave", "Brave Browser"),
    ("arc", "Arc"),
];

const CHROME_TABS: &[&str] = &[
    "the current chrome tab",
    "my current chrome tab",
    "this chrome tab",
    "the active chrome tab",
    "the existing chrome tab",
    "the same chrome tab",
    "the current google chrome tab",
    "the current tab in chrome",
    "a new chrome tab",
    "a new google chrome tab",
    "a new tab in chrome",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabMode {
    Auto,
    Current,
    New,
}

pub fn tab_mode(task: &str) -> TabMode {
    let lower = task.to_ascii_lowercase();
    let Some((_, body)) = browser_request(task) else {
        return TabMode::Auto;
    };
    let wrapper = if task.starts_with(body) {
        &lower[body.len()..]
    } else {
        &lower[..task.trim_end_matches(['.', '!', '?']).len() - body.len()]
    };
    if wrapper.contains("a new ") {
        TabMode::New
    } else if CHROME_TABS.iter().any(|s| wrapper.contains(s)) {
        TabMode::Current
    } else {
        TabMode::Auto
    }
}

pub(crate) fn browser_request(task: &str) -> Option<(&'static str, &str)> {
    let lower = task.to_ascii_lowercase();
    let lower = lower.trim_end_matches(['.', '!', '?']);
    let start = crate::quick::request(lower);
    for marker in CHROME_TABS {
        for prep in ["in ", "on ", "use ", "using "] {
            let Some(rest) = start
                .strip_prefix(prep)
                .and_then(|s| s.strip_prefix(marker))
            else {
                continue;
            };
            for connector in [", ", " to ", " and ", " "] {
                if let Some(body) = rest.strip_prefix(connector) {
                    return Some(("Google Chrome", &task[lower.len() - body.len()..]));
                }
            }
        }
        for prep in [" in ", " on "] {
            if let Some(body) = lower
                .strip_suffix(marker)
                .and_then(|s| s.strip_suffix(prep))
            {
                return Some(("Google Chrome", &task[..body.len()]));
            }
        }
    }
    for &(name, app) in BROWSERS {
        for prefix in ["open ", "launch ", "start ", "use ", "using ", "in "] {
            let Some(rest) = start
                .strip_prefix(prefix)
                .and_then(|s| s.strip_prefix(name))
            else {
                continue;
            };
            for connector in [
                ", and then ",
                " and then ",
                " and ",
                ", then ",
                " then ",
                " to ",
                ", ",
            ] {
                if let Some(body) = rest.strip_prefix(connector) {
                    return Some((app, &task[lower.len() - body.len()..]));
                }
            }
        }
        for prep in [" in ", " using ", " with "] {
            if let Some(body) = lower.strip_suffix(name).and_then(|s| s.strip_suffix(prep)) {
                return Some((app, &task[..body.len()]));
            }
        }
    }
    None
}

pub fn plan(text: &str) -> Option<DirectPlan> {
    let task = crate::agent_runner::validate_task_text(text).ok()?;
    if updraft_protocol::youtube_research(&task) || updraft_brain::workbench_request(&task) {
        return None;
    }
    let lower = task.to_ascii_lowercase();
    if [" and give me ", " and tell me ", " and compare ", " and summarize ",
        " and recommend ", " and review ", " and verify ", " and rank "]
        .iter().any(|request| lower.contains(request))
    {
        return None;
    }
    let requested = browser_request(&task);
    let body = requested.map_or(task.as_str(), |(_, body)| body);
    if requested.is_some() && browser_request(body).is_some() {
        return None;
    }
    if page_interaction(&task)
        && (body.to_ascii_lowercase().starts_with("search for ")
            || body.to_ascii_lowercase().starts_with("look up "))
        && !body.to_ascii_lowercase().contains(" on ")
    {
        return None;
    }
    let command = match resolve(body)? {
        Quick::Url(url) => Command::Url { url },
        Quick::App(app) if requested.is_none() => Command::Open { app },
        _ => return None,
    };
    matches!(assess(&command, &task), Risk::Safe).then_some(DirectPlan {
        command,
        browser: requested.map(|(app, _)| app),
    })
}

impl DirectPlan {
    /// Only generated searches qualify. A pasted address may contain any query string.
    pub fn search_terms<'a>(&'a self, task: &str) -> Option<&'a str> {
        let Command::Url { url } = &self.command else {
            return None;
        };
        if task.contains(url.trim_start_matches("https://")) {
            return None;
        }
        let (_, query) = url.split_once('?')?;
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(key, _)| matches!(*key, "q" | "search" | "search_query" | "query" | "keywords"))
            .map(|(_, value)| value)
    }
}

/// Never send an unresolved personal reference to a global search.
pub fn with_memory(
    task: &str,
    memory: &crate::memory::TaskMemory,
    now: std::time::Instant,
) -> Result<Option<DirectPlan>, String> {
    if updraft_protocol::youtube_research(task) {
        return Ok(None);
    }
    let requested = browser_request(task);
    let body = requested.map_or(task, |(_, body)| body);
    if let Some(rewritten) = memory.resolve(body, now) {
        let mut action = plan(&rewritten)
            .filter(|action| matches!(assess(&action.command, task), Risk::Safe))
            .ok_or("Please specify the destination again.")?;
        action.browser = requested.map(|(browser, _)| browser);
        return Ok(Some(action));
    }
    if crate::memory::TaskMemory::needs_context(body) {
        return Err("Please name the destination or say “Go to my GitHub profile” followed by your username.".into());
    }
    Ok(plan(task))
}

/// A page-local search has no known search endpoint. Keep it on screen
/// instead of converting it into an unrelated Google search.
pub fn page_interaction(task: &str) -> bool {
    let lower = task.to_ascii_lowercase();
    let body = browser_request(&lower).map_or(lower.as_str(), |(_, body)| body);
    let local = [
        "this page",
        "this tab",
        "current page",
        "current tab",
        "existing page",
        "existing tab",
        "same tab",
        "active tab",
        "already open",
    ]
    .iter()
    .any(|s| lower.contains(s));
    let implicit_search = browser_request(&lower)
        .is_some_and(|(browser, _)| browser == "Google Chrome")
        && (body.starts_with("search for ") || body.starts_with("look up "))
        && !body.contains(" on ")
        && !body.contains(" in ");
    let chrome_edit = browser_request(&lower)
        .is_some_and(|(browser, _)| browser == "Google Chrome")
        && [
            "edit ",
            "change ",
            "duplicate ",
            "fill ",
            "click ",
            "select ",
            "replace ",
            "create another ",
            "make another ",
            "add another ",
            "scroll ",
            "type ",
        ]
        .iter()
        .any(|verb| crate::quick::request(body).starts_with(verb));
    if updraft_protocol::youtube_research(task) && !lower.contains("this page") {
        return false;
    }
    implicit_search
        || local
        || chrome_edit
        || tab_mode(task) == TabMode::Current
            && !body.starts_with("go to ")
            && !body.starts_with("open ")
}

/// Match the modifier aliases accepted by the macOS keyboard driver.
pub fn creates_browser_surface(combo: &str) -> bool {
    let normalized = combo.to_ascii_lowercase();
    let mut parts = normalized.split('+').map(str::trim);
    parts.clone().any(|part| matches!(part, "command" | "cmd" | "meta" | "super"))
        && parts.any(|part| matches!(part, "t" | "n"))
}
