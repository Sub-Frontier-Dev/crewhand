//! crewhand: a small headless worker harness for LLM agents. A worker is one agent that does one task:
//! it asks a model, runs the tools that the model calls, and gives its report.
//!
//! The public modules are the library API. It is not stable before version 1.

// The limit of AGENTS.md for a function. clippy.toml holds the number. A test may be longer.
#![cfg_attr(not(test), deny(clippy::too_many_lines))]

mod agent;
pub mod cli;
mod compact;
pub mod config;
#[cfg(test)]
mod golden;
pub mod hooks;
mod llm;
mod process;
pub mod prompts;
mod repeat;
mod replay;
mod session;
#[cfg(test)]
mod testing;
pub mod tools;
mod wire;
pub mod worker;

/// The lock of a mutex, also after another holder panicked. A panic is no reason to stop a worker,
/// and the data behind the locks of crewhand is valid after each of its steps.
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The whole part of a number that is a ratio or comes from JSON: 0 for a negative number and for
/// one that is no number, and the largest value for one that is too large.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a cast of a float to a whole number cuts the fraction and stays inside the range of the type")]
pub(crate) fn whole(number: f64) -> u64 {
    number as u64
}

/// The nearest whole number of a number that can be below 0: 0 for one that is no number, and the
/// end of the range of the type for one outside it.
#[expect(clippy::cast_possible_truncation, reason = "a cast of a float to a whole number stays inside the range of the type")]
pub(crate) fn whole_signed(number: f64) -> i64 {
    number.round() as i64
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_lock_whose_holder_panicked_still_gives_its_data() {
        let shared = std::sync::Arc::new(std::sync::Mutex::new(vec![1]));
        let held = shared.clone();
        #[expect(clippy::let_underscore_must_use, reason = "the thread panics on purpose, and the test checks the lock that it leaves")]
        let _ = std::thread::spawn(move || {
            let mut guard = held.lock().unwrap();
            guard.push(2);
            panic!("a holder that panics while it holds the lock");
        })
        .join();
        assert!(shared.is_poisoned());
        assert_eq!(*super::lock(&shared), [1, 2]);
    }
}
