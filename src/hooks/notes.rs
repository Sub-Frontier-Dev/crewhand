//! The built-in notes, as hooks: the time note and the context note. The config turns each one on
//! (`notes`). Each keeps its own state for its agent. The request to go on after an answer that
//! stopped at the length limit is in `agent/cut.rs`, because it also changes the report.

use super::{Call, Compaction, Done, Facts, Hook, Pending};
use crate::config::Notes;
use crate::prompts::{Prompts, Text};

pub fn time_note(prompts: &Prompts, seconds: f64) -> String {
    let minutes = crate::whole((seconds / 60.0).round()).max(1);
    prompts.fill(Text::NoteTime, &[("minutes", &minutes.to_string())])
}

const MARKS: [f64; 3] = [0.5, 0.7, 0.85];

pub fn marks_passed(share: f64) -> usize {
    MARKS.iter().filter(|m| share >= **m).count()
}

pub fn context_note(prompts: &Prompts, used: u64, window: u64) -> String {
    let percent = crate::whole(((used as f64 / window as f64) * 100.0).round());
    prompts.fill(Text::NoteContext, &[("percent", &percent.to_string()), ("used", &used.to_string()), ("window", &window.to_string())])
}

pub fn from_config(notes: &Notes, prompts: &Prompts) -> Vec<Box<dyn Hook>> {
    let mut hooks: Vec<Box<dyn Hook>> = Vec::new();
    if let Some(seconds) = notes.time_after_secs {
        hooks.push(Box::new(TimeNote { seconds, sent: false, prompts: prompts.clone() }));
    }
    if notes.context {
        hooks.push(Box::new(ContextNote { marks: 0, prompts: prompts.clone() }));
    }
    hooks
}

struct TimeNote {
    seconds: u64,
    sent: bool,
    prompts: Prompts,
}

impl Hook for TimeNote {
    fn after_tool<'a>(&'a mut self, _: &'a Call<'a>, _: &'a Done<'a>, facts: &'a Facts) -> Pending<'a, Option<String>> {
        let spent = facts.elapsed.as_secs_f64();
        let due = !self.sent && spent >= self.seconds as f64;
        self.sent |= due;
        Box::pin(async move { due.then(|| time_note(&self.prompts, spent)) })
    }
}

/// The context note: once at each mark, and again after a compaction.
struct ContextNote {
    marks: usize,
    prompts: Prompts,
}

impl Hook for ContextNote {
    fn after_tool<'a>(&'a mut self, _: &'a Call<'a>, _: &'a Done<'a>, facts: &'a Facts) -> Pending<'a, Option<String>> {
        let mut note = None;
        if facts.last_prompt > 0 {
            let due = marks_passed(facts.last_prompt as f64 / facts.window as f64);
            if due > self.marks {
                note = Some(context_note(&self.prompts, facts.last_prompt, facts.window));
            }
            self.marks = due;
        }
        Box::pin(async move { note })
    }

    fn after_compact<'a>(&'a mut self, _: &'a Compaction<'a>) -> Pending<'a, Option<String>> {
        self.marks = 0;
        Box::pin(async { None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    fn facts(last_prompt: u64) -> Facts {
        Facts { last_prompt, window: 1000, elapsed: Duration::from_secs(120) }
    }

    struct Only(Vec<Box<dyn Hook>>);
    impl Only {
        async fn after(&mut self, last_prompt: u64) -> String {
            let args = serde_json::Value::Null;
            let call = Call { name: "read", tool: None, args: &args, cwd: Path::new("/"), session_id: "s" };
            let mut text = "r".to_string();
            for hook in &mut self.0 {
                if let Some(note) = hook.after_tool(&call, &Done { text: &text, is_error: false, ran: true }, &facts(last_prompt)).await {
                    text = format!("{text}\n\n{note}");
                }
            }
            text
        }
    }

    #[tokio::test]
    async fn notes_come_once_and_at_their_marks() {
        let mut p = Only(from_config(&Notes { time_after_secs: Some(60), context: true, continue_after_limit: None }, &Prompts::default()));
        let first = p.after(600).await;
        assert!(first.contains("Time note") && first.contains("Context note: 60%"));
        assert_eq!(p.after(650).await, "r", "no second time note, no mark passed");
        assert!(p.after(900).await.contains("Context note: 90%"));
        let compaction = Compaction { cwd: Path::new("/"), session_id: "s", summary: Some("") };
        for hook in &mut p.0 {
            assert_eq!(hook.after_compact(&compaction).await, None);
        }
        assert!(p.after(500).await.contains("Context note: 50%"));
    }

    #[test]
    fn no_note_is_on_without_its_setting() {
        assert!(from_config(&Notes::default(), &Prompts::default()).is_empty());
    }
}
