//! Only opaque identities cross the Chrome boundary. Never export tab titles,
//! addresses or terminal contents. A check must not change focus.
use anyhow::{bail, Context, Result};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkbenchTab {
    window: u64,
    tab: u64,
}

const LOCATE: &str = r#"
on run argv
    if application id "com.google.Chrome" is not running then return "missing"
    tell application id "com.google.Chrome"
        if (count windows) is 0 then return "missing"
        set checking to item 1 of argv is "check"
        set w to front window
        if mode of w is "normal" and not minimized of w then
            set t to active tab of w
            if title of t contains "Workbench" or title of t contains "Work Bench" then
                if checking and not frontmost then return "changed"
                if not checking then activate
                return (id of w as text) & " " & (id of t as text)
            end if
        end if
        if checking then return "changed"
        set found to false
        repeat with candidate in windows
            if mode of candidate is "normal" and not minimized of candidate then
                set names to title of every tab of candidate
                repeat with i from 1 to count names
                    if item i of names contains "Workbench" or item i of names contains "Work Bench" then
                        if found then return "multiple"
                        set found to true
                        set winRef to contents of candidate
                        set idx to i as integer
                        set oldID to id of tab idx of winRef
                    end if
                end repeat
            end if
        end repeat
        if not found then return "missing"
        if id of tab idx of winRef is not oldID then return "changed"
        set active tab index of winRef to idx
        set index of winRef to 1
        activate
        if id of active tab of front window is not oldID then return "changed"
        return (id of front window as text) & " " & (oldID as text)
    end tell
end run
"#;

fn parse_target(reply: &str) -> Result<WorkbenchTab> {
    match reply.trim() {
        "multiple" => bail!("Multiple Workbench tabs are open. Select the intended one."),
        "missing" => bail!("No visible Workbench tab found in a regular Chrome window."),
        "changed" => bail!("Workbench lost focus. No input was sent."),
        ids => {
            let (window, tab) = ids.split_once(' ').context("Invalid Chrome response")?;
            Ok(WorkbenchTab { window: window.parse()?, tab: tab.parse()? })
        }
    }
}

async fn locate(mode: &str) -> Result<WorkbenchTab> {
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new("/usr/bin/osascript")
            .args(["-e", LOCATE, mode])
            .kill_on_drop(true)
            .output(),
    ).await.context("Chrome did not respond to the Workbench check")??;
    if !output.status.success() {
        bail!("Could not check the Workbench tab. Verify Chrome Automation permission.");
    }
    parse_target(std::str::from_utf8(&output.stdout)?)
}

pub async fn focus_workbench() -> Result<WorkbenchTab> {
    locate("select").await
}

impl WorkbenchTab {
    pub async fn verify(self) -> Result<()> {
        if locate("check").await? != self {
            bail!("The active Workbench tab changed. No input was sent.");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/workbench.rs"));
}
