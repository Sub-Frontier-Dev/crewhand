//! The report of a turn, also when the length limit of the model cut it (`notes.continue_after_limit`).
//! This module owns two rules. The report is the last answer, behind the whole lines of each cut
//! answer that the model was asked to go on with. A report whose rest did not arrive is marked as
//! cut. The join never guesses: a line that the model writes twice stands in the report twice.

use crate::config::ContinueAfterLimit;
use crate::prompts::{Prompts, Text};

/// The end of the kept text that the model reads again, in characters. A compaction can take the
/// cut answer out of the history before the model goes on.
const SHOWN_END: usize = 400;

/// The report that a turn ends with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Report {
    pub text: String,
    /// The length limit cut the report, and its rest did not arrive.
    pub cut: bool,
    /// The report holds lines of an answer before the last one.
    joined: bool,
}

pub(super) struct CutAnswers {
    /// None: the agent never goes on after a cut answer.
    limits: Option<ContinueAfterLimit>,
    in_row: u32,
    all: u32,
    /// The lines that stand before the next answer.
    kept: String,
    /// The next answer has to bring the rest of a cut one.
    asked: bool,
    /// The kept lines lack a rest that did not arrive.
    gap: bool,
}

impl CutAnswers {
    pub(super) fn new(limits: Option<ContinueAfterLimit>) -> CutAnswers {
        CutAnswers { limits, in_row: 0, all: 0, kept: String::new(), asked: false, gap: false }
    }

    /// Drops the kept lines: a new turn starts, a hook sent its message, or the model called a tool
    /// and so was still at work.
    pub(super) fn start_anew(&mut self) {
        self.kept.clear();
        (self.asked, self.gap) = (false, false);
    }

    /// An answer that the limit did not cut ends a row of cut answers.
    pub(super) fn count(&mut self, cut: bool) {
        if !cut {
            self.in_row = 0;
        }
    }

    /// The report that ends with an answer without calls.
    pub(super) fn report(&mut self, answer: &str, cut: bool) -> Report {
        let rest_is_missing = std::mem::take(&mut self.asked) && answer.trim().is_empty();
        let joined = !self.kept.is_empty();
        let text = std::mem::take(&mut self.kept) + answer;
        Report { text, cut: cut || rest_is_missing || self.gap, joined }
    }

    /// The message that asks the model for the rest of a report that ends with a cut answer: at
    /// most `row` times without a whole answer in between, and `times` times in one task.
    pub(super) fn go_on(&mut self, report: &Report, prompts: &Prompts) -> Option<String> {
        let limits = self.limits?;
        if self.in_row >= limits.row || self.all >= limits.times {
            return None;
        }
        self.in_row += 1;
        self.all += 1;
        self.asked = true;
        let lines = whole_lines(&report.text);
        if lines.trim().is_empty() {
            return Some(prompts.get(Text::NoteContinue).to_string());
        }
        self.kept = lines.to_string();
        Some(prompts.fill(Text::NoteContinueReport, &[("end", end_of(lines.trim_end()))]))
    }

    /// A message of a helper or a job comes after `report`, and the next answer can be a short word
    /// on it. A report of several answers, or one without its rest, then stays in front.
    pub(super) fn keep(&mut self, report: Report) {
        if (report.joined || report.cut) && !report.text.trim().is_empty() {
            self.kept = report.text + "\n";
            self.gap = report.cut;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The name of a case, its answers, each with whether the limit cut it, the report, and whether
    /// it is cut. A message of a helper comes after each answer but the last.
    type Case<'a> = (&'a str, &'a [(&'a str, bool)], &'a str, bool);

    fn row(row: u32, times: u32) -> CutAnswers {
        CutAnswers::new(Some(ContinueAfterLimit { row, times }))
    }

    fn cut_report(text: &str) -> Report {
        Report { text: text.into(), cut: true, joined: false }
    }

    #[test]
    fn the_agent_goes_on_so_often_in_a_row_and_in_all() {
        let (mut cut, prompts) = (row(2, 3), Prompts::default());
        let goes_on = |cut: &mut CutAnswers| {
            cut.count(true);
            cut.go_on(&cut_report("a"), &prompts).is_some()
        };
        assert!(goes_on(&mut cut) && goes_on(&mut cut));
        assert!(!goes_on(&mut cut), "two in a row");
        cut.count(false);
        assert!(goes_on(&mut cut), "a whole answer starts the row again");
        cut.count(false);
        assert!(!goes_on(&mut cut), "three in all");
        assert!(!goes_on(&mut CutAnswers::new(None)), "without the setting");
    }

    #[test]
    fn the_message_shows_the_end_of_the_kept_lines_in_a_border() {
        let (mut cut, prompts) = (row(9, 9), Prompts::default());
        let long = format!("START\n{}\nlast é\nhal", "ü".repeat(SHOWN_END));
        let message = cut.go_on(&cut_report(&long), &prompts).unwrap();
        assert!(message.contains("ü\nlast é\n</kept-end>") && !message.contains("START") && !message.contains("hal\n"), "{message}");
        for no_line in ["", "one line", "\n\nx"] {
            assert_eq!(cut.go_on(&cut_report(no_line), &prompts).as_deref(), Some(prompts.get(Text::NoteContinue)), "{no_line:?}");
        }
    }

    #[test]
    fn a_message_of_a_helper_keeps_a_joined_report_and_a_gap_stays_a_gap() {
        let cases: [Case; 4] = [
            ("a whole report", &[("One.", false), ("Two.", false)], "Two.", false),
            ("a cut report whose rest nothing asked for", &[("One.\nTw", true), ("Yes.", false)], "One.\nTw\nYes.", true),
            ("a gap before two messages", &[("One.\nTw", true), ("Yes.", false), ("No.", false)], "One.\nTw\nYes.\nNo.", true),
            ("a cut answer without a text", &[("", true), ("One.", false)], "One.", false),
        ];
        for (name, answers, expected, gap) in cases {
            let mut cut = CutAnswers::new(None);
            let mut last = None;
            for (answer, is_cut) in answers {
                if let Some(report) = last.take() {
                    cut.keep(report);
                }
                last = Some(cut.report(answer, *is_cut));
            }
            let report = last.unwrap();
            assert_eq!((report.text.as_str(), report.cut), (expected, gap), "{name}");
            cut.keep(report);
            cut.start_anew();
            assert_eq!(cut.report("New.", false), Report { text: "New.".into(), cut: false, joined: false }, "{name}: a new turn");
        }
    }
}
