//! The helpers of a lead agent: start, restore, and the loop of their turns. A helper is an agent
//! in the same process, with its own session, persona, folder and history.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::anyhow;
use serde_json::Value;
use tokio::sync::mpsc;

use super::{Agent, HelperHandle, Profile, Stop};
use crate::prompts::Text;
use crate::session::{Held, Session};
use crate::tools::fs;

fn valid_name(name: &str) -> bool {
    name.len() <= 32 && name.starts_with(|c: char| c.is_ascii_lowercase()) && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

impl Agent {
    pub(super) fn helper_agent(&self, tool: &str, session: Session, history: Vec<Held>) -> anyhow::Result<Agent> {
        let s = &self.shared.config;
        let role = s.role(tool).ok_or_else(|| anyhow!("unknown tool {tool}"))?;
        let persona = role.persona.clone().unwrap_or_else(|| s.agent.persona.clone());
        let mut hidden = role.hide_tools.clone();
        hidden.push("start_".into());
        let choice = role.choice(&self.choice);
        let profile = Profile { helper: true, choice, persona, hidden, skill_dirs: role.skill_dirs.clone() };
        let mut helper = Agent::new(self.shared.clone(), profile, session, history);
        helper.started_by = Some(self.started_by.clone().unwrap_or_else(|| self.session.id.clone()));
        Ok(helper)
    }

    pub(super) fn start_helper(&mut self, tool: &str, args: &Value) -> anyhow::Result<String> {
        let running = self.helpers.iter().filter(|h| h.running.load(Ordering::SeqCst)).count();
        let most = self.shared.config.helpers.max_active;
        if running >= most {
            return Err(anyhow!("{running} helpers run already, the most at once. Wait for one with wait_agent."));
        }
        // Every argument is checked before the session of the helper is made.
        let prompt = args["prompt"].as_str().filter(|p| !p.trim().is_empty()).ok_or_else(|| anyhow!("needs a prompt"))?.to_string();
        let name = match args["name"].as_str().filter(|n| !n.is_empty()) {
            Some(n) if !valid_name(n) => return Err(anyhow!("the name {n} is not valid: use small letters, digits and hyphens, a letter first, at most 32 characters")),
            Some(n) if self.helpers.iter().any(|h| h.name == n) || n == "lead" => return Err(anyhow!("the name {n} is taken")),
            Some(n) => n.to_string(),
            None => format!("agent-{}", self.helpers.len() + 1),
        };
        let folder = match args["cwd"].as_str() {
            Some(folder) => {
                let path = fs::resolve(&self.cwd, folder).canonicalize().map_err(|e| anyhow!("cannot use the folder \"{folder}\": {e}"))?;
                if !path.is_dir() || !path.starts_with(&self.shared.cwd) {
                    return Err(anyhow!("the folder of a helper must be a folder in the work folder {}", self.shared.cwd.display()));
                }
                path
            }
            None => self.cwd.clone(),
        };
        let session = Session::create(&self.shared.sessions, &self.shared.cwd, true)?;
        let child = session.id.clone();
        let mut agent = self.helper_agent(tool, session, Vec::new())?;
        agent.cwd = folder;
        agent.open(prompt);
        let label = args["description"].as_str().unwrap_or("").to_string();
        self.session.subagent_catalog(&child, &name, &label, tool, &agent.cwd);
        self.spawn_helper(agent, name.clone(), label, true);
        Ok(format!("started helper {name}"))
    }

    pub(super) fn spawn_helper(&mut self, mut agent: Agent, name: String, label: String, start_now: bool) {
        let running = Arc::new(AtomicBool::new(start_now));
        agent.rank = agent.gate.add(running.clone());
        let tx = agent.notices_tx.clone();
        self.helpers.push(HelperHandle { name: name.clone(), label, tx, running: running.clone() });
        tokio::spawn(helper_loop(agent, name, self.notices_tx.clone(), running, start_now));
    }

    /// The helpers of a continued session, from its records. Each one waits for a message. A
    /// helper whose session cannot be read is left out, with a warning.
    pub(crate) fn restore_helpers(&mut self, records: &[crate::session::record::Helper]) {
        // A record without one of these names no helper that could go on.
        for record in records.iter().filter(|r| ![&r.child_id, &r.name, &r.tool].iter().any(|field| field.is_empty())) {
            let name = &record.name;
            let restored = Session::open(&self.shared.sessions, &record.child_id).and_then(|(session, replay)| {
                let mut agent = self.helper_agent(&record.tool, session, replay.history)?;
                agent.set_last_prompt(replay.last_prompt, replay.sent_len);
                agent.resume_replay(replay.reasoning_replay.as_ref(), replay.turns_to_not_counted);
                agent.resume_rest(replay.rest);
                let folder = record.cwd.as_ref().map(|folder| folder.to_string_lossy().into_owned()).or(replay.cwd);
                if let Some(folder) = folder {
                    agent.set_cwd(&folder);
                }
                Ok(agent)
            });
            match restored {
                Ok(agent) => self.spawn_helper(agent, name.clone(), record.label.clone(), false),
                Err(e) => eprintln!("crewhand: the helper {name} of this session cannot be continued: {e:#}"),
            }
        }
    }
}

/// The next message for a waiting helper, or None once its parent is gone. The helper holds a
/// sender of its own channel, for its jobs, so the channel alone never closes.
async fn next_message(notices: &mut mpsc::UnboundedReceiver<String>, parent: &mpsc::UnboundedSender<String>) -> Option<String> {
    tokio::select! {
        message = notices.recv() => message,
        () = parent.closed() => None,
    }
}

/// A helper runs its turns until its parent ends. Each turn ends with a notice to the parent. A
/// restored helper waits for a message before its first turn.
pub(super) fn helper_loop(
    mut agent: Agent,
    name: String,
    parent: mpsc::UnboundedSender<String>,
    running: Arc<AtomicBool>,
    start_now: bool,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        let mut input: Option<String> = None;
        if !start_now {
            match next_message(&mut agent.notices, &parent).await {
                Some(message) => input = Some(message),
                None => return,
            }
        }
        loop {
            let result = {
                let _running = super::gate::Running::start(running.clone(), agent.gate.clone());
                agent.run_turn(input.take()).await
            };
            let prompts = &agent.shared.prompts;
            let notice = match result {
                Ok(report) => {
                    let text = if report.cut { Text::HelperCut } else { Text::HelperFinished };
                    prompts.fill(text, &[("name", &name), ("report", &report.text)])
                }
                Err(Stop::Malformed(e)) => prompts.fill(Text::HelperFailed, &[("name", &name), ("error", &e)]),
                Err(Stop::Failed(e)) => prompts.fill(Text::HelperFailed, &[("name", &name), ("error", &format!("{e:#}"))]),
            };
            if parent.send(notice).is_err() {
                return;
            }
            match next_message(&mut agent.notices, &parent).await {
                Some(message) => input = Some(message),
                None => return,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_waiting_helper_stops_when_its_parent_is_gone() {
        let (own, mut notices) = mpsc::unbounded_channel::<String>();
        let (parent, lead) = mpsc::unbounded_channel::<String>();
        own.send("go on".into()).unwrap();
        assert_eq!(next_message(&mut notices, &parent).await.as_deref(), Some("go on"));
        drop(lead);
        // The helper still holds `own`, as its jobs do, so only the end of the parent ends the wait.
        let waited = tokio::time::timeout(std::time::Duration::from_secs(5), next_message(&mut notices, &parent)).await;
        assert_eq!(waited, Ok(None));
        drop(own);
    }
}
