//! The answers that the length limit of the model cut (`notes.continue_after_limit`): whether the
//! agent goes on, what the model then reads, and what the report keeps of them. This module owns
//! the rule that the report of a turn is its last answer behind the whole lines of the cut answers
//! right before it.

use crate::config::ContinueAfterLimit;
use crate::prompts::{Prompts, Text};

/// The end of the kept text that the model reads again, in characters. A compaction can take the
/// cut answer out of the history before the model goes on.
const SHOWN_END: usize = 400;

pub(super) struct CutAnswers {
    /// None: the agent never goes on after a cut answer.
    limits: Option<ContinueAfterLimit>,
    in_row: u32,
    all: u32,
    /// The whole lines of the cut answers that the next answer continues.
    kept: String,
}

impl CutAnswers {
    pub(super) fn new(limits: Option<ContinueAfterLimit>) -> CutAnswers {
        CutAnswers { limits, in_row: 0, all: 0, kept: String::new() }
    }

    /// A new turn starts a new report, also after a turn that failed.
    pub(super) fn start_turn(&mut self) {
        self.kept.clear();
    }

    /// The report that ends with this answer. The kept lines go into this one report, so an answer
    /// that comes after another message starts anew.
    pub(super) fn report(&mut self, answer: &str) -> String {
        let kept = std::mem::take(&mut self.kept);
        if starts_again(&kept, answer) { answer.to_string() } else { kept + answer }
    }

    /// The message that asks the model to go on after a cut answer: at most `row` times without a
    /// whole answer in between, and `times` times in one task. None if the answer stands.
    pub(super) fn go_on(&mut self, report: &str, cut: bool, has_calls: bool, prompts: &Prompts) -> Option<String> {
        self.kept.clear();
        if !cut {
            self.in_row = 0;
            return None;
        }
        let limits = self.limits?;
        if has_calls || self.in_row >= limits.row || self.all >= limits.times {
            return None;
        }
        self.in_row += 1;
        self.all += 1;
        let kept = whole_lines(report);
        if kept.trim().is_empty() {
            return Some(prompts.get(Text::NoteContinue).to_string());
        }
        self.kept = kept.to_string();
        Some(prompts.fill(Text::NoteContinueReport, &[("end", end_of(kept.trim_end()))]))
    }
}

/// A model seldom goes on in the middle of a line without a fault, so it writes the cut line again.
fn whole_lines(text: &str) -> &str {
    text.rfind('\n').and_then(|last| text.get(..=last)).unwrap_or_default()
}

fn end_of(text: &str) -> &str {
    let start = text.char_indices().rev().nth(SHOWN_END - 1).map_or(0, |(at, _)| at);
    text.get(start..).unwrap_or(text)
}

/// The model wrote the report again from its first line, in place of the rest.
fn starts_again(kept: &str, answer: &str) -> bool {
    let first = |text: &str| text.lines().map(str::trim).find(|line| !line.is_empty()).map(str::to_string);
    first(kept).is_some_and(|line| first(answer) == Some(line))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(row: u32, times: u32) -> CutAnswers {
        CutAnswers::new(Some(ContinueAfterLimit { row, times }))
    }

    #[test]
    fn the_agent_goes_on_so_often_in_a_row_and_in_all() {
        let (mut cut, prompts) = (row(2, 3), Prompts::default());
        let mut goes_on = |is_cut, has_calls| cut.go_on("a", is_cut, has_calls, &prompts).is_some();
        assert!(goes_on(true, false));
        assert!(!goes_on(true, true), "a cut answer with calls");
        assert!(goes_on(true, false));
        assert!(!goes_on(true, false), "two in a row");
        assert!(!goes_on(false, false));
        assert!(goes_on(true, false), "a whole answer starts the row again");
        assert!(!goes_on(false, false));
        assert!(!goes_on(true, false), "three in all");
        assert_eq!(CutAnswers::new(None).go_on("a\nb", true, false, &prompts), None, "without the setting");
    }

    #[test]
    fn the_message_shows_the_end_of_the_kept_lines_and_only_the_next_answer_continues_them() {
        let (mut cut, prompts) = (row(9, 9), Prompts::default());
        let long = format!("first\n{}\nlast é\nhal", "ü".repeat(SHOWN_END));
        let message = cut.go_on(&long, true, false, &prompts).unwrap();
        assert!(message.contains("ü\nlast é\n") && !message.contains("first") && !message.contains("hal"), "{message}");
        assert!(cut.report("half").ends_with("last é\nhalf"));
        assert_eq!(cut.report("later"), "later", "an answer after a message of a helper");
        for no_line in ["", "one line", "\n\nx"] {
            assert_eq!(cut.go_on(no_line, true, false, &prompts).as_deref(), Some(prompts.get(Text::NoteContinue)), "{no_line:?}");
            assert_eq!(cut.report("b"), "b", "{no_line:?}");
        }
        cut.go_on("a\nb", true, false, &prompts);
        cut.go_on("", false, true, &prompts);
        assert_eq!(cut.report("c"), "c", "an answer with calls ends the cut report");
        cut.go_on("a\nb", true, false, &prompts);
        cut.start_turn();
        assert_eq!(cut.report("c"), "c", "a turn that failed leaves nothing for the next one");
    }
}
