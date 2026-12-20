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

pub(crate) fn browser_request(task: &str) -> Option<(&'static str, &str)> {
    let lower = task.to_ascii_lowercase();
    let lower = lower.trim_end_matches(['.', '!', '?']);
    let start = crate::quick::request(lower);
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
    let requested = browser_request(&task);
    let body = requested.map_or(task.as_str(), |(_, body)| body);
    if requested.is_some() && browser_request(body).is_some() {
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
