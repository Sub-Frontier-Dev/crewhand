//! A guard against a model that calls one tool with the same arguments again and again.
//!
//! It counts each identical call since the last user message, also when other calls come between
//! them. At the 3rd call it adds a short note, and at the 5th and 8th a note that names the tool.
//! After the last threshold the call does not run again.

use std::collections::HashMap;

use serde_json::Value;

use crate::prompts::{Prompts, Text};

/// The counts of the same call that get a note: a gentle one first, and the last one before the refusal.
const GENTLE: u32 = 3;
const LAST: u32 = 8;
const THRESHOLDS: [u32; 3] = [GENTLE, 5, LAST];
const PREVIEW: usize = 500;

#[derive(Debug, PartialEq)]
pub(crate) enum Verdict {
    Run,
    /// Run the call, then give the model this note.
    RunWithNote(String),
    /// Do not run the call. The text is its result.
    Refuse(String),
}

#[derive(Default)]
pub(crate) struct Guard {
    counts: HashMap<String, u32>,
}

fn preview(canonical: &str) -> String {
    if canonical.chars().count() <= PREVIEW {
        return canonical.to_string();
    }
    let head: String = canonical.chars().take(PREVIEW).collect();
    format!("{head}... (+{} more chars)", canonical.chars().count() - PREVIEW)
}

impl Guard {
    pub(crate) fn reset(&mut self) {
        self.counts.clear();
    }

    pub(crate) fn observe(&mut self, tool: &str, args: &Value, prompts: &Prompts) -> Verdict {
        // serde_json keeps the keys of an object sorted, so the order of the model does not count.
        let canonical = args.to_string();
        let count = self.counts.entry(format!("{tool}\n{canonical}")).or_insert(0);
        *count += 1;
        let count = *count;
        let count_text = count.to_string();
        if count > LAST {
            return Verdict::Refuse(prompts.fill(Text::RepeatRefused, &[("tool", tool), ("count", &count_text)]));
        }
        if !THRESHOLDS.contains(&count) {
            return Verdict::Run;
        }
        if count == GENTLE {
            return Verdict::RunWithNote(prompts.get(Text::RepeatGentle).to_string());
        }
        let next = (LAST + 1).to_string();
        Verdict::RunWithNote(prompts.fill(Text::RepeatWarning, &[("tool", tool), ("count", &count_text), ("arguments", &preview(&canonical)), ("next", &next)]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn notes_at_3_5_and_8_then_refusal() {
        let mut g = Guard::default();
        let p = Prompts::default();
        let args = json!({"project": "p", "text": "public string Id"});
        let verdicts: Vec<Verdict> = (0..10).map(|_| g.observe("mcp__web__code_search", &args, &p)).collect();
        assert_eq!(verdicts[0], Verdict::Run);
        assert_eq!(verdicts[2], Verdict::RunWithNote(Text::RepeatGentle.default_text().into()));
        assert!(matches!(&verdicts[4], Verdict::RunWithNote(t) if t.contains("identical_calls: 5")));
        assert!(matches!(&verdicts[7], Verdict::RunWithNote(t) if t.contains("identical_calls: 8")));
        assert!(matches!(&verdicts[8], Verdict::Refuse(t) if t.starts_with("Not run")));
        assert!(matches!(&verdicts[9], Verdict::Refuse(_)));
    }

    #[test]
    fn alternating_calls_and_key_order_count_too_and_a_user_message_resets() {
        let mut g = Guard::default();
        let p = Prompts::default();
        let a = json!({"project": "p", "text": "public string? Id"});
        let a_other_order: Value = serde_json::from_str(r#"{"text": "public string? Id", "project": "p"}"#).unwrap();
        let b = json!({"project": "p", "text": "public string Id"});
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(g.observe("t", &a, &p));
            seen.push(g.observe("t", &b, &p));
        }
        assert_eq!(seen[4], Verdict::RunWithNote(Text::RepeatGentle.default_text().into()), "the 3rd call of a, between calls of b");
        assert_eq!(g.observe("t", &a_other_order, &p), Verdict::Run, "the 4th call of a, keys in another order");
        assert_eq!(g.observe("other", &a, &p), Verdict::Run, "another tool");
        g.reset();
        assert_eq!(g.observe("t", &a, &p), Verdict::Run);
    }
}
