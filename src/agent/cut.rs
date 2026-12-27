//! The answers that the length limit of the model cut (`notes.continue_after_limit`): whether the
//! agent goes on, and what the model then reads.

use crate::config::ContinueAfterLimit;
use crate::prompts::{Prompts, Text};

pub(super) struct CutAnswers {
    /// None: the agent never goes on after a cut answer.
    limits: Option<ContinueAfterLimit>,
    in_row: u32,
    all: u32,
}

impl CutAnswers {
    pub(super) fn new(limits: Option<ContinueAfterLimit>) -> CutAnswers {
        CutAnswers { limits, in_row: 0, all: 0 }
    }

    /// The message that asks the model to go on after a cut answer: at most `row` times without a
    /// whole answer in between, and `times` times in one task. None if the answer stands.
    pub(super) fn go_on(&mut self, cut: bool, has_calls: bool, prompts: &Prompts) -> Option<String> {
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
        Some(prompts.get(Text::NoteContinue).to_string())
    }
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
        let mut goes_on = |is_cut, has_calls| cut.go_on(is_cut, has_calls, &prompts).is_some();
        assert!(goes_on(true, false));
        assert!(!goes_on(true, true), "a cut answer with calls");
        assert!(goes_on(true, false));
        assert!(!goes_on(true, false), "two in a row");
        assert!(!goes_on(false, false));
        assert!(goes_on(true, false), "a whole answer starts the row again");
        assert!(!goes_on(false, false));
        assert!(!goes_on(true, false), "three in all");
        assert_eq!(CutAnswers::new(None).go_on(true, false, &prompts), None, "without the setting");
    }
}
