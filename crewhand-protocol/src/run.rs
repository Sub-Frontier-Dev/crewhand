//! What `crewhand run` gives the program that started it: its exit status, and with
//! `--output json` the outcome of the turn on standard output. This module owns the numbers of the
//! exit statuses and the form of the outcome. `docs/cli.md` of crewhand describes both.

use serde::{Deserialize, Serialize};

/// The exit status of `crewhand run`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The turn completed.
    Completed,
    /// The model server refused the request itself or the harness failed, or the worker could not start.
    Failed,
    /// The command line or the config is wrong.
    Usage,
    /// The model wrote tool calls that are not JSON too often in a row. A resume can go on.
    Malformed,
    /// The model server gave no answer in all tries. A resume can go on when it serves again.
    NoService,
    /// The model server refused the request for reasons of the account: 401, 402 or 403. A resume
    /// can go on after a change of the key, the credit or the plan.
    Refused,
    /// The turn reached its time limit, as `timeout` gives it. A resume can go on.
    TimedOut,
    /// SIGINT stopped the worker, as a shell gives it.
    Interrupted,
    /// SIGTERM stopped the worker, as a shell gives it.
    Terminated,
}

impl Exit {
    const ALL: [Exit; 9] = [Exit::Completed, Exit::Failed, Exit::Usage, Exit::Malformed, Exit::NoService, Exit::Refused, Exit::TimedOut, Exit::Interrupted, Exit::Terminated];

    /// The number that the process ends with.
    pub const fn code(self) -> i32 {
        match self {
            Exit::Completed => 0,
            Exit::Failed => 1,
            Exit::Usage => 2,
            Exit::Malformed => 3,
            Exit::NoService => 4,
            Exit::Refused => 5,
            Exit::TimedOut => 124,
            Exit::Interrupted => 130,
            Exit::Terminated => 143,
        }
    }

    /// The exit status of a number. None for a number that `crewhand run` does not end with.
    pub fn of(code: i32) -> Option<Exit> {
        Exit::ALL.into_iter().find(|exit| exit.code() == code)
    }
}

/// How the turn ended, as the word `status` of the outcome. A program can meet a crewhand that is
/// newer than its copy of this crate, so a word that this version does not know reads as `Unknown`.
/// No writer writes `Unknown`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Completed,
    /// The model wrote tool calls that are not JSON too often in a row. The session can go on.
    Malformed,
    Failed,
    /// The model server gave no answer in all tries. The session can go on when the server serves again.
    NoService,
    /// The model server refused the request for reasons of the account: the key, the credit or the
    /// plan. The session can go on after a person changed the account.
    Refused,
    /// The turn reached `limits.turn_timeout_secs`. The session can go on.
    TimedOut,
    /// A signal stopped the worker. The session can go on.
    Stopped,
    #[serde(other)]
    Unknown,
}

impl Status {
    /// The exit status that `crewhand run` ends with after a turn of this status.
    pub const fn exit(self) -> Exit {
        match self {
            Status::Completed => Exit::Completed,
            Status::Malformed => Exit::Malformed,
            Status::Failed => Exit::Failed,
            Status::NoService => Exit::NoService,
            Status::Refused => Exit::Refused,
            Status::TimedOut => Exit::TimedOut,
            Status::Stopped => Exit::Terminated,
            Status::Unknown => Exit::Failed,
        }
    }
}

/// The requests and the tokens of a worker.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Totals {
    pub requests: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

/// What the model server said when it did not serve a turn.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Server {
    /// The name of the endpoint of the request.
    pub endpoint: String,
    /// The status of the last answer of the server. None when no answer came.
    #[serde(default)]
    pub http_status: Option<u16>,
    /// The words of the server, or what went wrong without an answer.
    pub message: String,
    /// The wait that the server asked for in its last answer.
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
}

/// The outcome of one turn. A reader takes a missing field other than `status` as its default.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub status: Status,
    /// The final answer of the model, empty unless the turn completed.
    #[serde(default)]
    pub report: String,
    #[serde(default)]
    pub error: Option<String>,
    /// The session of the turn. None if the worker could not start one.
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub usage: Totals,
    /// What the model server said, for the statuses `no_service` and `refused`.
    #[serde(default)]
    pub server: Option<Server>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_exit_status_has_one_number_and_reads_back_from_it() {
        let numbers: Vec<i32> = Exit::ALL.iter().map(|exit| exit.code()).collect();
        assert_eq!(numbers, [0, 1, 2, 3, 4, 5, 124, 130, 143]);
        for exit in Exit::ALL {
            assert_eq!(Exit::of(exit.code()), Some(exit));
        }
        assert_eq!((Exit::of(6), Exit::of(-1), Exit::of(137)), (None, None, None));
    }

    #[test]
    fn an_outcome_reads_with_and_without_the_fields_that_came_later() {
        let whole = r#"{"status":"refused","report":"","error":"e","session_id":"s","usage":{"requests":1,"input_tokens":2,"cached_tokens":0,"output_tokens":3},"server":{"endpoint":"paid","http_status":402,"message":"no credit","retry_after_secs":null}}"#;
        let outcome: Outcome = serde_json::from_str(whole).unwrap();
        assert_eq!((outcome.status, outcome.status.exit().code()), (Status::Refused, 5));
        assert_eq!(outcome.server.as_ref().map(|server| server.http_status), Some(Some(402)));
        assert_eq!(serde_json::to_string(&outcome).unwrap(), whole, "the outcome is written as it was read");
        let older: Outcome = serde_json::from_str(r#"{"status":"failed","report":"","error":"x","session_id":"s","usage":{}}"#).unwrap();
        assert_eq!((older.server, older.usage), (None, Totals::default()));
        assert!(serde_json::from_str::<Outcome>(r#"{"report":"no status"}"#).is_err());
    }

    #[test]
    fn a_status_word_that_this_version_does_not_know_reads_as_a_failed_turn_with_its_report() {
        for word in ["paused", "TIMED_OUT", ""] {
            let outcome: Outcome = serde_json::from_str(&format!(r#"{{"status":"{word}","report":"half a report","error":"e","session_id":"s"}}"#)).unwrap();
            assert_eq!((outcome.status, outcome.status.exit(), outcome.report.as_str()), (Status::Unknown, Exit::Failed, "half a report"), "{word:?}");
        }
        for (word, status) in [("completed", Status::Completed), ("no_service", Status::NoService), ("timed_out", Status::TimedOut), ("stopped", Status::Stopped)] {
            assert_eq!(serde_json::from_str::<Status>(&format!("\"{word}\"")).unwrap(), status);
            assert_eq!(serde_json::to_string(&status).unwrap(), format!("\"{word}\""));
        }
    }
}
