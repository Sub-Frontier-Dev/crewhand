//! The measure of whether the model server counted the reasoning that went back with the earlier
//! answers of an agent. It owns the rule of a verdict on one step ([`judge`]) and on a session
//! ([`Watch`]), and the warning when a session turns. The agent loop gives it the prompt tokens of
//! each answer and the bytes that it sent, writes each verdict into the session record of the
//! answer, and puts the summary into the outcome of the turn.
//!
//! A server that counts the reasoning of an answer shows it in the prompt of the next request: the
//! prompt grows by the reasoning, besides the tokens of the new messages. crewhand knows the bytes
//! of what it sent, and turns them into tokens with the bytes per token of the first request, which
//! holds no reasoning.

use crewhand_protocol::ReplayVerdict;
use crewhand_protocol::config::ReasoningHistory;
use crewhand_protocol::run::ReplaySummary;
use crewhand_protocol::session::ReplayCheck;

/// A step with less reasoning gives no verdict: its tokens drown in the error of the estimate.
const MIN_REASONING_TOKENS: u64 = 500;
/// The share of the estimated tokens of the new bytes that the estimate can miss. Text, code and
/// JSON have different bytes per token.
const ESTIMATE_ERROR: f64 = 0.15;
/// What a chat template can add around the new messages.
const TEMPLATE_TOKENS: f64 = 32.0;
/// A step gives a verdict only when the error of the estimate is below this share of its reasoning.
const MOST_ERROR_SHARE: f64 = 0.25;
/// The share of the reasoning that the growth of the prompt holds. From `COUNTED_FROM` to
/// `COUNTED_UP_TO` the server counted it, from `NOT_COUNTED_FROM` to below `COUNTED_FROM` it did
/// not. Outside both, the prompt jumped, as when a gateway sends the request to another backend
/// that counts the earlier reasoning in another way.
const COUNTED_FROM: f64 = 0.5;
const COUNTED_UP_TO: f64 = 1.75;
const NOT_COUNTED_FROM: f64 = -0.5;
/// The steps in a row with one verdict that turn the verdict of the session. One step can mislead,
/// so a warning needs several.
const ROW: usize = 3;

/// One answered request.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Point {
    /// The input and the cached tokens of the request, as the server counted them.
    pub prompt: u64,
    /// The bytes of the request body without the reasoning of the earlier answers.
    pub plain_bytes: u64,
    /// The reasoning tokens of the answer.
    pub reasoning: u64,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Step {
    /// The tokens of the growth that the measure gives to the reasoning.
    Counted(i64),
    NotCounted(i64),
    CannotTell(Unclear),
}

#[derive(Debug, PartialEq)]
pub(crate) enum Unclear {
    /// A server that reports no prompt tokens, or a measure without bytes per token.
    NoUsage,
    LittleReasoning,
    /// The new messages are too large for the reasoning to show beside them.
    Noisy,
    Jump,
}

/// The verdict on the reasoning of the answer of `before`, from the request after it. Nothing may
/// lie between the two requests that changes the history in another way than by new messages.
pub(crate) fn judge(before: Point, after: Point, bytes_per_token: f64) -> Step {
    if before.prompt == 0 || after.prompt == 0 || !bytes_per_token.is_finite() || bytes_per_token <= 0.0 {
        return Step::CannotTell(Unclear::NoUsage);
    }
    if before.reasoning < MIN_REASONING_TOKENS {
        return Step::CannotTell(Unclear::LittleReasoning);
    }
    let reasoning = before.reasoning as f64;
    let new_tokens = (after.plain_bytes as f64 - before.plain_bytes as f64) / bytes_per_token;
    if new_tokens.abs() * ESTIMATE_ERROR + TEMPLATE_TOKENS > reasoning * MOST_ERROR_SHARE {
        return Step::CannotTell(Unclear::Noisy);
    }
    let counted = after.prompt as f64 - before.prompt as f64 - new_tokens;
    let tokens = crate::whole_signed(counted);
    match counted / reasoning {
        share if (COUNTED_FROM..=COUNTED_UP_TO).contains(&share) => Step::Counted(tokens),
        share if (NOT_COUNTED_FROM..COUNTED_FROM).contains(&share) => Step::NotCounted(tokens),
        _ => Step::CannotTell(Unclear::Jump),
    }
}

/// The reasoning tokens of an answer: those that the server reports, or else the share of the
/// reasoning in the bytes of the answer. Some servers report no count, or 0 beside a reasoning text.
pub(crate) fn reasoning_tokens(reported: Option<u64>, output: u64, reasoning_bytes: usize, visible_bytes: usize) -> u64 {
    match reported {
        Some(count) if count > 0 => count,
        Some(_) | None if reasoning_bytes == 0 => 0,
        Some(_) | None => crate::whole(output as f64 * reasoning_bytes as f64 / (reasoning_bytes + visible_bytes) as f64),
    }
}

/// The verdicts of one agent. It is a fresh value for a new session, and comes back from the last
/// record of a continued one.
#[derive(Debug, Default)]
pub(crate) struct Watch {
    bytes_per_token: Option<f64>,
    /// The step and the point of the last request, unless the history changed after it in another
    /// way than by new messages.
    last: Option<(u64, Point)>,
    /// The verdicts of the last steps that had one, the newest last.
    row: Vec<ReplayVerdict>,
    session: ReplayVerdict,
    counted_steps: u64,
    not_counted_steps: u64,
    turns_to_not_counted: u64,
}

impl Watch {
    /// The watch of a continued session: the last record of a verdict, and the turns to
    /// `not-counted` that the records hold.
    pub(crate) fn resumed(last: Option<&ReplayCheck>, turns_to_not_counted: u64) -> Watch {
        let Some(last) = last else { return Watch::default() };
        Watch {
            bytes_per_token: Some(last.bytes_per_token),
            last: None,
            row: Vec::new(),
            session: last.session,
            counted_steps: last.counted_steps,
            not_counted_steps: last.not_counted_steps,
            turns_to_not_counted,
        }
    }

    /// The history changed in another way than by new messages, such as by a compaction or an
    /// image, so the next request cannot be compared with the last one.
    pub(crate) fn interrupt(&mut self) {
        self.last = None;
    }

    /// Another model has another tokenizer, so the bytes per token are measured again.
    pub(crate) fn new_model(&mut self) {
        self.last = None;
        self.bytes_per_token = None;
    }

    /// Takes the next answered request of `step`. `sent_reasoning` says whether its body held
    /// reasoning of earlier answers. The check is there when the request gave a verdict on the step
    /// before.
    pub(crate) fn observe(&mut self, step: u64, point: Point, sent_reasoning: bool) -> Option<ReplayCheck> {
        if self.bytes_per_token.is_none() && !sent_reasoning && point.prompt > 0 && point.plain_bytes > 0 {
            self.bytes_per_token = Some(point.plain_bytes as f64 / point.prompt as f64);
        }
        let (before_step, before) = self.last.replace((step, point))?;
        let bytes_per_token = self.bytes_per_token?;
        let (verdict, counted_tokens) = match judge(before, point, bytes_per_token) {
            Step::Counted(tokens) => (ReplayVerdict::Counted, tokens),
            Step::NotCounted(tokens) => (ReplayVerdict::NotCounted, tokens),
            Step::CannotTell(_) => return None,
        };
        match verdict {
            ReplayVerdict::Counted => self.counted_steps += 1,
            ReplayVerdict::NotCounted => self.not_counted_steps += 1,
            ReplayVerdict::CannotTell => {}
        }
        self.row.push(verdict);
        if self.row.len() > ROW {
            self.row.remove(0);
        }
        let turned = self.row.len() == ROW && self.row.iter().all(|v| *v == verdict) && self.session != verdict;
        if turned {
            self.session = verdict;
            self.turns_to_not_counted += u64::from(verdict == ReplayVerdict::NotCounted);
        }
        Some(ReplayCheck {
            step: before_step,
            verdict,
            reasoning_tokens: before.reasoning,
            counted_tokens,
            bytes_per_token,
            session: self.session,
            counted_steps: self.counted_steps,
            not_counted_steps: self.not_counted_steps,
            turned,
        })
    }

    /// The verdicts of the session so far. None when no step had one.
    pub(crate) fn summary(&self) -> Option<ReplaySummary> {
        (self.counted_steps + self.not_counted_steps > 0).then_some(ReplaySummary {
            verdict: self.session,
            counted_steps: self.counted_steps,
            not_counted_steps: self.not_counted_steps,
            turns_to_not_counted: self.turns_to_not_counted,
        })
    }
}

/// The warning for the person who runs the worker, when the verdict of a session turned. None for a
/// check that turned nothing, and for the first turn to `counted`, which is the normal case.
pub(crate) fn warning(check: &ReplayCheck, session_id: &str, history: ReasoningHistory, turns_to_not_counted: u64) -> Option<String> {
    if !check.turned {
        return None;
    }
    let row = format!("{ROW} steps in a row up to step {}", check.step + 1);
    match (check.session, history) {
        (ReplayVerdict::NotCounted, ReasoningHistory::Keep) => Some(format!(
            "crewhand: the model server does not take back the earlier reasoning of the agent of the session {session_id}: the requests of {row} did not count it. \
             Without it, the model decides again in each step, and the work takes much longer. Use another server or another model for this role."
        )),
        (ReplayVerdict::NotCounted, ReasoningHistory::Drop) => Some(format!(
            "crewhand: the requests of the agent of the session {session_id} hold none of its earlier reasoning, because its model has reasoning_history: drop, \
             as the requests of {row} show. Without it, the model decides again in each step, and the work takes much longer."
        )),
        (ReplayVerdict::Counted, _) if turns_to_not_counted > 0 => {
            Some(format!("crewhand: the model server counts the earlier reasoning of the agent of the session {session_id} again, in the requests of {row}."))
        }
        (ReplayVerdict::Counted | ReplayVerdict::CannotTell, _) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(prompt: u64, plain_bytes: u64, reasoning: u64) -> Point {
        Point { prompt, plain_bytes, reasoning }
    }

    /// Rows of real sessions: two requests in a row, the reasoning of the first answer, and the
    /// bytes per token of the first request of the session.
    #[test]
    fn a_step_is_counted_when_the_prompt_grows_by_its_reasoning_and_not_counted_when_it_grows_by_the_new_bytes_alone() {
        let rows = [
            // A server that counted the reasoning.
            (point(15486, 56585, 2757), point(20398, 64527, 0), 3.87, Step::Counted(2860)),
            (point(25395, 73405, 1840), point(27349, 73745, 0), 3.87, Step::Counted(1866)),
            (point(50300, 161838, 5965), point(57431, 166938, 0), 4.0714, Step::Counted(5878)),
            (point(25960, 83318, 3239), point(32271, 92527, 0), 3.7233, Step::Counted(3838)),
            // A server that dropped it: the prompt grows by the tool results and the visible answer.
            (point(18305, 68236, 1991), point(19100, 70680, 0), 3.8618, Step::NotCounted(162)),
            (point(22543, 82103, 6216), point(23134, 83615, 0), 3.8618, Step::NotCounted(199)),
            (point(33350, 116879, 4559), point(35184, 124621, 0), 3.8273, Step::NotCounted(-189)),
            (point(29188, 101077, 3625), point(29947, 103730, 0), 3.7233, Step::NotCounted(46)),
        ];
        for (before, after, bytes_per_token, expected) in rows {
            assert_eq!(judge(before, after, bytes_per_token), expected, "{before:?} {after:?}");
        }
    }

    #[test]
    fn a_step_gives_no_verdict_when_its_numbers_cannot_show_the_reasoning() {
        let rows = [
            // A large tool result beside a small thought.
            (point(19100, 70680, 893), point(21947, 80173, 0), 3.8618, Unclear::Noisy),
            (point(24201, 85975, 758), point(26119, 93208, 0), 3.8273, Unclear::Noisy),
            // The prompt drops and jumps where a gateway sends the session to another backend.
            (point(36373, 99494, 1145), point(29188, 101077, 0), 3.7233, Unclear::Jump),
            (point(29947, 103730, 7521), point(52137, 111974, 0), 3.7233, Unclear::Jump),
            // Little reasoning.
            (point(10151, 40000, 499), point(13631, 40100, 0), 3.87, Unclear::LittleReasoning),
            (point(10151, 40000, 0), point(10151, 40000, 0), 3.87, Unclear::LittleReasoning),
            // A server without usage, and no bytes per token.
            (point(0, 40000, 3000), point(0, 40100, 0), 3.87, Unclear::NoUsage),
            (point(20000, 40000, 3000), point(0, 40100, 0), 3.87, Unclear::NoUsage),
            (point(20000, 40000, 3000), point(23000, 40100, 0), 0.0, Unclear::NoUsage),
            (point(20000, 40000, 3000), point(23000, 40100, 0), f64::NAN, Unclear::NoUsage),
        ];
        for (before, after, bytes_per_token, why) in rows {
            assert_eq!(judge(before, after, bytes_per_token), Step::CannotTell(why), "{before:?} {after:?}");
        }
    }

    #[test]
    fn the_reasoning_tokens_are_the_count_of_the_server_or_the_share_of_the_reasoning_in_the_answer() {
        assert_eq!(reasoning_tokens(Some(4052), 4331, 16050, 811), 4052);
        assert_eq!(reasoning_tokens(None, 1000, 3000, 1000), 750, "a server without a count");
        assert_eq!(reasoning_tokens(Some(0), 1000, 3000, 1000), 750, "a count of 0 beside a reasoning text");
        assert_eq!(reasoning_tokens(None, 1000, 0, 1000), 0);
        assert_eq!(reasoning_tokens(Some(0), 0, 0, 0), 0);
    }

    /// A session with 400 new bytes per step at 4 bytes per token, so 100 tokens of the growth of
    /// each prompt are the new messages.
    struct Session {
        watch: Watch,
        step: u64,
        prompt: u64,
        bytes: u64,
    }

    impl Session {
        /// The first request, which holds no reasoning and calibrates the measure.
        fn start(reasoning: u64) -> Session {
            let mut session = Session { watch: Watch::default(), step: 1, prompt: 10_000, bytes: 40_000 };
            assert_eq!(session.watch.observe(1, point(10_000, 40_000, reasoning), false), None);
            session
        }

        /// The next request, whose prompt grew by `growth`, with the reasoning of its answer.
        fn next(&mut self, growth: u64, reasoning: u64) -> Option<(u64, ReplayVerdict, ReplayVerdict, bool)> {
            (self.step, self.prompt, self.bytes) = (self.step + 1, self.prompt + growth, self.bytes + 400);
            self.watch.observe(self.step, point(self.prompt, self.bytes, reasoning), true).map(|c| (c.step, c.verdict, c.session, c.turned))
        }
    }

    #[test]
    fn the_session_turns_only_after_three_steps_in_a_row_with_one_verdict() {
        use ReplayVerdict::{CannotTell, Counted, NotCounted};
        let mut s = Session::start(2000);
        assert_eq!(s.next(2100, 2000), Some((1, Counted, CannotTell, false)));
        assert_eq!(s.next(100, 2000), Some((2, NotCounted, CannotTell, false)));
        assert_eq!(s.next(100, 2000), Some((3, NotCounted, CannotTell, false)));
        assert_eq!(s.next(100, 100), Some((4, NotCounted, NotCounted, true)), "the third not counted step in a row turns the session");
        assert_eq!(s.next(100, 2000), None, "the answer of step 5 had too little reasoning");
        assert_eq!(s.next(100, 2000), Some((6, NotCounted, NotCounted, false)), "no second turn, so no second warning");
        assert_eq!(s.next(2100, 2000), Some((7, Counted, NotCounted, false)));
        assert_eq!(s.next(2100, 2000), Some((8, Counted, NotCounted, false)));
        assert_eq!(s.watch.summary(), Some(ReplaySummary { verdict: NotCounted, counted_steps: 3, not_counted_steps: 4, turns_to_not_counted: 1 }));
        assert_eq!(s.next(2100, 2000), Some((9, Counted, Counted, true)), "three counted steps in a row turn it back");
        assert_eq!(s.watch.summary(), Some(ReplaySummary { verdict: Counted, counted_steps: 4, not_counted_steps: 4, turns_to_not_counted: 1 }));
    }

    #[test]
    fn steps_that_change_between_counted_and_not_counted_never_turn_the_session() {
        let mut s = Session::start(2000);
        let seen: Vec<_> = [2100, 100, 2100, 100, 100, 2100, 100, 2100].into_iter().filter_map(|growth| s.next(growth, 2000)).collect();
        assert_eq!(seen.len(), 8);
        assert!(seen.iter().all(|(_, _, session, turned)| *session == ReplayVerdict::CannotTell && !turned), "{seen:?}");
        assert_eq!(s.watch.summary().map(|summary| (summary.counted_steps, summary.not_counted_steps)), Some((4, 4)));
    }

    #[test]
    fn a_break_in_the_history_skips_one_step_and_another_model_measures_the_bytes_again() {
        let mut watch = Watch::default();
        assert_eq!(watch.observe(1, point(10_000, 40_000, 2000), false), None);
        watch.interrupt();
        assert_eq!(watch.observe(2, point(5_000, 20_000, 2000), true), None, "after a compaction, no comparison with the request before it");
        assert_eq!(watch.observe(3, point(5_100, 20_400, 2000), true).map(|c| c.verdict), Some(ReplayVerdict::NotCounted));
        watch.new_model();
        assert_eq!(watch.observe(4, point(6_000, 21_000, 2000), true), None);
        assert_eq!(watch.observe(5, point(6_100, 21_400, 2000), true), None, "without a request that holds no reasoning, no bytes per token");
        assert_eq!(Watch::default().summary(), None);
    }

    #[test]
    fn a_continued_session_goes_on_from_its_last_record() {
        let last = ReplayCheck {
            step: 8,
            verdict: ReplayVerdict::NotCounted,
            reasoning_tokens: 3000,
            counted_tokens: 12,
            bytes_per_token: 4.0,
            session: ReplayVerdict::NotCounted,
            counted_steps: 1,
            not_counted_steps: 5,
            turned: false,
        };
        let mut watch = Watch::resumed(Some(&last), 1);
        assert_eq!(watch.observe(9, point(30_000, 100_000, 3000), true), None, "the first request after a resume has nothing to compare with");
        let check = watch.observe(10, point(30_100, 100_400, 3000), true).unwrap();
        assert_eq!((check.session, check.not_counted_steps, check.bytes_per_token), (ReplayVerdict::NotCounted, 6, 4.0));
        assert_eq!(watch.summary().map(|s| s.turns_to_not_counted), Some(1));
    }

    #[test]
    fn the_warning_says_what_it_means_and_what_to_do_once_at_each_turn() {
        let check = |session, turned| ReplayCheck {
            step: 6,
            verdict: session,
            reasoning_tokens: 3000,
            counted_tokens: 12,
            bytes_per_token: 4.0,
            session,
            counted_steps: 0,
            not_counted_steps: 3,
            turned,
        };
        let kept = warning(&check(ReplayVerdict::NotCounted, true), "session-1", ReasoningHistory::Keep, 1).unwrap();
        assert!(kept.starts_with("crewhand: the model server does not take back the earlier reasoning of the agent of the session session-1"), "{kept}");
        assert!(kept.contains("3 steps in a row up to step 7") && kept.contains("decides again in each step") && kept.contains("Use another server or another model"), "{kept}");
        let dropped = warning(&check(ReplayVerdict::NotCounted, true), "session-1", ReasoningHistory::Drop, 1).unwrap();
        assert!(dropped.contains("reasoning_history: drop"), "{dropped}");
        assert_eq!(warning(&check(ReplayVerdict::NotCounted, false), "session-1", ReasoningHistory::Keep, 1), None, "no turn, no warning");
        assert_eq!(warning(&check(ReplayVerdict::Counted, true), "session-1", ReasoningHistory::Keep, 0), None, "a first turn to counted is the normal case");
        let again = warning(&check(ReplayVerdict::Counted, true), "session-1", ReasoningHistory::Keep, 1).unwrap();
        assert!(again.contains("counts the earlier reasoning") && again.contains("again"), "{again}");
    }
}
