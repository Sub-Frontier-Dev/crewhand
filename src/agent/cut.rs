//! The report of a turn, also when the length limit of the model cut it (`notes.continue_after_limit`).
//! `Rest` owns the rule of the report, for the loop and for the replay of a session. The report is
//! the last answer. Only after a request for the rest of a cut answer does the kept text of that
//! answer stand in front. The join never guesses: what the model writes twice stands there twice.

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
}

/// What the next answer goes on with. None: it starts a new report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rest(Option<String>);

impl Rest {
    /// The report that ends with an answer without calls. The answer after it starts a new one.
    pub(crate) fn report(&mut self, answer: &str, cut: bool) -> Report {
        let kept = self.0.take();
        let missing = kept.is_some() && answer.trim().is_empty();
        Report { text: kept.unwrap_or_default() + answer, cut: cut || missing }
    }

    /// The next answer brings the rest of `report`.
    pub(crate) fn expect(&mut self, report: &Report) {
        self.0 = Some(Kept::of(&report.text).text().to_string());
    }

    /// The model was still at work, or the turn is over. True if a text is dropped with it.
    pub(crate) fn drop(&mut self) -> bool {
        self.0.take().is_some_and(|kept| !kept.is_empty())
    }
}

/// The part of a cut report that stays.
#[derive(Debug, PartialEq, Eq)]
enum Kept<'a> {
    Nothing,
    /// The whole lines. A model seldom goes on inside a line without a fault, so it writes the cut one again.
    Lines(&'a str),
    /// The report has no whole line, such as JSON in one line, so the model goes on inside it.
    PartOfLine(&'a str),
}

impl<'a> Kept<'a> {
    fn of(report: &'a str) -> Kept<'a> {
        let lines = report.rfind('\n').and_then(|last| report.get(..=last)).unwrap_or_default();
        match (lines.trim().is_empty(), report.trim().is_empty()) {
            (_, true) => Kept::Nothing,
            (true, false) => Kept::PartOfLine(report),
            (false, false) => Kept::Lines(lines),
        }
    }

    fn text(&self) -> &'a str {
        match self {
            Kept::Nothing => "",
            Kept::Lines(text) | Kept::PartOfLine(text) => text,
        }
    }

    /// The request for the rest.
    fn request(&self, prompts: &Prompts) -> String {
        match self {
            Kept::Nothing => prompts.get(Text::NoteContinue).to_string(),
            Kept::Lines(text) => prompts.fill(Text::NoteContinueReport, &[("end", end_of(text.trim_end()))]),
            Kept::PartOfLine(text) => prompts.fill(Text::NoteContinueLine, &[("end", end_of(text))]),
        }
    }
}

pub(super) struct CutAnswers {
    /// None: the agent never goes on after a cut answer.
    limits: Option<ContinueAfterLimit>,
    in_row: u32,
    all: u32,
    rest: Rest,
}

impl CutAnswers {
    pub(super) fn new(limits: Option<ContinueAfterLimit>) -> CutAnswers {
        CutAnswers { limits, in_row: 0, all: 0, rest: Rest::default() }
    }

    /// A row of cut answers ends with its turn. `times` still bounds all turns together.
    pub(super) fn start_turn(&mut self) {
        self.in_row = 0;
    }

    /// The rest that the last turn of a continued session asked for and did not get.
    pub(super) fn resume(&mut self, rest: Rest) {
        if self.limits.is_some() {
            self.rest = rest;
        }
    }

    /// The next answer has to bring the rest of a report.
    pub(super) fn awaits_rest(&self) -> bool {
        self.rest.0.is_some()
    }

    pub(super) fn report(&mut self, answer: &str, cut: bool) -> Report {
        if !cut {
            self.in_row = 0;
        }
        self.rest.report(answer, cut)
    }

    /// The model called a tool. If that drops the start of a report, the model hears it.
    pub(super) fn tool_step(&mut self, cut: bool, prompts: &Prompts) -> Option<String> {
        if !cut {
            self.in_row = 0;
        }
        self.rest.drop().then(|| prompts.get(Text::NoteReportAnew).to_string())
    }

    /// The request for the rest of a report that ends with a cut answer: at most `row` times
    /// without a whole answer in between, and `times` times in one task.
    pub(super) fn go_on(&mut self, report: &Report, prompts: &Prompts) -> Option<String> {
        let limits = self.limits?;
        if self.in_row >= limits.row || self.all >= limits.times {
            return None;
        }
        self.in_row += 1;
        self.all += 1;
        self.rest.expect(report);
        Some(Kept::of(&report.text).request(prompts))
    }
}

fn end_of(text: &str) -> &str {
    let start = text.char_indices().rev().nth(SHOWN_END - 1).map_or(0, |(at, _)| at);
    text.get(start..).unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(row: u32, times: u32) -> CutAnswers {
        CutAnswers::new(Some(ContinueAfterLimit { row, times }))
    }

    fn cut_report(text: &str) -> Report {
        Report { text: text.into(), cut: true }
    }

    #[test]
    fn the_agent_goes_on_so_often_in_a_row_and_in_all() {
        let (mut cut, prompts) = (row(2, 3), Prompts::default());
        let goes_on = |cut: &mut CutAnswers| {
            let report = cut.report("a", true);
            cut.go_on(&report, &prompts).is_some()
        };
        assert!(goes_on(&mut cut) && goes_on(&mut cut));
        assert!(!goes_on(&mut cut), "two in a row");
        cut.report("whole", false);
        assert!(goes_on(&mut cut), "a whole answer starts the row again");
        cut.tool_step(false, &prompts);
        assert!(!goes_on(&mut cut), "three in all");
        let mut cut = row(1, 2);
        assert!(goes_on(&mut cut) && !goes_on(&mut cut), "one in a row");
        cut.start_turn();
        assert!(goes_on(&mut cut), "a new turn starts the row again");
        cut.start_turn();
        assert!(!goes_on(&mut cut), "two in all, over the turns");
        assert!(!goes_on(&mut CutAnswers::new(None)), "without the setting");
    }

    #[test]
    fn the_whole_lines_of_a_cut_report_stay_or_its_one_line_as_it_is() {
        for (report, kept) in [
            ("", Kept::Nothing),
            (" \n\n", Kept::Nothing),
            ("One.\nTw", Kept::Lines("One.\n")),
            ("One.\r\n", Kept::Lines("One.\r\n")),
            ("{\"a\": [1, ", Kept::PartOfLine("{\"a\": [1, ")),
            ("\n\n{\"a\": \"é", Kept::PartOfLine("\n\n{\"a\": \"é")),
        ] {
            assert_eq!(Kept::of(report), kept, "{report:?}");
        }
    }

    #[test]
    fn the_request_shows_the_end_of_the_kept_text_in_a_border() {
        let (mut cut, prompts) = (row(9, 9), Prompts::default());
        let long = "ü".repeat(SHOWN_END);
        let lines = cut.go_on(&cut_report(&format!("START\n{long}\nlast é\nhal")), &prompts).unwrap();
        assert!(lines.contains("ü\nlast é\n</kept-end>") && !lines.contains("START") && !lines.contains("hal\n"), "{lines}");
        let line = cut.go_on(&cut_report(&format!("START {long} é, ")), &prompts).unwrap();
        assert!(line.contains("ü é, </kept-end>") && !line.contains("START"), "{line}");
        assert_eq!(cut.go_on(&cut_report(""), &prompts).as_deref(), Some(prompts.get(Text::NoteContinue)));
        assert!(cut.awaits_rest() && cut.report("", false).cut, "nothing came, also for an answer without a text");
    }

    #[test]
    fn a_continued_session_takes_the_rest_only_with_the_setting() {
        let rest = || {
            let mut rest = Rest::default();
            rest.expect(&cut_report("One.\nTw"));
            rest
        };
        for (mut cut, expected) in [(row(2, 8), "One.\nTwo."), (CutAnswers::new(None), "Two.")] {
            cut.resume(rest());
            assert_eq!(cut.report("Two.", false).text, expected);
        }
    }
}
