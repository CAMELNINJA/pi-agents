//! Rex integration. Inside a Rex terminal (`REX_BLOCK`, optionally `REX_SESSION`), each agent
//! gets a background pane beside pi that runs `pi-agents tail <id>`. Outside Rex, or
//! when `rex` fails, everything here is a no-op.

use base64::Engine;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct Location {
    /// Not every Rex terminal exports `REX_SESSION` (blocks made by `rex run` do not);
    /// block ids are global, so the session is only passed along when known.
    pub session: Option<String>,
    pub block: String,
}

impl Location {
    fn session_args(&self) -> Vec<String> {
        match &self.session {
            Some(s) => vec!["-s".into(), s.clone()],
            None => Vec::new(),
        }
    }
}

pub fn location() -> Option<Location> {
    let block = std::env::var("REX_BLOCK").ok().filter(|s| !s.is_empty())?;
    let session = std::env::var("REX_SESSION").ok().filter(|s| !s.is_empty());
    Some(Location { session, block })
}

/// Rex "program status" escape: lets Rex show a pi icon and state on the pane.
pub fn status_escape(state: &str, msg: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(msg.as_bytes());
    format!("\x1b]7501;state={state}:app=pi:msg={b64}\x1b\\")
}

async fn run(args: &[String]) -> Option<String> {
    let child = Command::new(std::env::var("PI_AGENTS_REX_BIN").unwrap_or_else(|_| "rex".into()))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Split `anchor` and run `command` in the new pane without stealing focus.
/// Returns the new block id.
pub async fn split(
    loc: &Location,
    anchor: &str,
    direction: &str,
    ratio: u32,
    label: &str,
    focus: bool,
    command: &[String],
) -> Option<String> {
    let mut args: Vec<String> = vec!["split".into()];
    args.extend(loc.session_args());
    args.extend([
        "-b".into(),
        anchor.into(),
        "--split".into(),
        direction.into(),
        "--ratio".into(),
        ratio.to_string(),
        format!("--focus={focus}"),
        "--label".into(),
        label.into(),
        "--shell=none".into(),
        "--json".into(),
        "--".into(),
    ]);
    args.extend(command.iter().cloned());
    let out = run(&args).await?;
    let v: serde_json::Value = serde_json::from_str(&out).ok()?;
    v.get("block_ids")?.get(0)?.as_str().map(str::to_string)
}

pub async fn close(loc: &Location, blocks: &[String]) {
    if blocks.is_empty() {
        return;
    }
    let mut args = vec!["block".to_string(), "close".into()];
    args.extend(loc.session_args());
    args.extend(blocks.iter().cloned());
    let _ = run(&args).await;
}

/// Tracks this session's agent panes so they stack in one column next to pi.
#[derive(Default)]
pub struct Panes {
    open: Vec<String>,
}

impl Panes {
    pub async fn open(
        &mut self,
        loc: &Location,
        label: &str,
        command: &[String],
    ) -> Option<String> {
        if let Some(newest) = self.open.last().cloned() {
            if let Some(id) = split(loc, &newest, "below", 50, label, false, command).await {
                self.open.push(id.clone());
                return Some(id);
            }
            // The user closed or moved our panes: start a fresh column.
            self.open.clear();
        }
        let id = split(loc, &loc.block, "right", 40, label, false, command).await?;
        self.open.push(id.clone());
        Some(id)
    }

    pub fn forget(&mut self, block: &str) {
        self.open.retain(|b| b != block);
    }

    pub fn take_all(&mut self) -> Vec<String> {
        std::mem::take(&mut self.open)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_escape_is_base64() {
        assert_eq!(
            status_escape("working", "hi"),
            "\x1b]7501;state=working:app=pi:msg=aGk=\x1b\\"
        );
    }
}
