//! Which agents of a worker may send a model request now. Each endpoint has a gate of its own, for
//! the agents whose model it serves. When more of them run than the server serves at once
//! (`parallel` of the endpoint), they take turns by whole turns, so that each keeps its prompt cache. The order is fixed: the helpers in the order that they started, then the lead.
//! A turn of a helper always ends on its own, so the order cannot block for good.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

use crate::config::{Config, DEFAULT_PARALLEL};

/// The place of an agent in the order: helpers by their start, the lead after all of them.
pub(crate) type Rank = u64;

pub(crate) const LEAD: Rank = Rank::MAX;

/// The gate of each endpoint of a config, by the name of the endpoint.
pub(crate) struct Gates {
    main: Arc<Gate>,
    named: BTreeMap<String, Arc<Gate>>,
}

impl Gates {
    pub(crate) fn of(config: &Config) -> Gates {
        Gates {
            main: Arc::new(Gate::new(Some(config.endpoint.parallel.unwrap_or(DEFAULT_PARALLEL)))),
            named: config.endpoints.iter().map(|e| (e.name.clone(), Arc::new(Gate::new(e.parallel)))).collect(),
        }
    }

    /// The gate of the endpoint `name`. The main endpoint has each name that `endpoints` does not hold.
    pub(crate) fn get(&self, name: &str) -> Arc<Gate> {
        self.named.get(name).unwrap_or(&self.main).clone()
    }
}

pub(crate) struct Gate {
    /// None: no limit.
    parallel: Option<usize>,
    /// Each helper with its rank and whether it runs a turn now.
    helpers: Mutex<Vec<(Rank, Arc<AtomicBool>)>>,
    changed: Notify,
}

impl Gate {
    fn new(parallel: Option<usize>) -> Gate {
        Gate { parallel, helpers: Mutex::new(Vec::new()), changed: Notify::new() }
    }

    pub(crate) fn add(&self, running: Arc<AtomicBool>) -> Rank {
        let mut helpers = crate::lock(&self.helpers);
        let rank = helpers.len() as Rank;
        helpers.push((rank, running));
        rank
    }

    /// Wakes the agents that wait, after a helper started or ended a turn.
    pub(crate) fn changed(&self) {
        self.changed.notify_waiters();
    }

    /// Waits until the agent of `rank` may start a step, or at most `most`: a helper whose turn
    /// lasts long must not hold the others back without end.
    pub(crate) async fn wait(&self, rank: Rank, most: Duration) {
        #[expect(clippy::let_underscore_must_use, reason = "the caller goes on when its turn comes and also when the time is over")]
        let _ = tokio::time::timeout(most, self.turn(rank)).await;
    }

    async fn turn(&self, rank: Rank) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if may_start(&self.running(), rank, self.parallel) {
                return;
            }
            notified.await;
        }
    }

    fn running(&self) -> Vec<Rank> {
        let helpers = crate::lock(&self.helpers);
        helpers.iter().filter(|(_, running)| running.load(Ordering::SeqCst)).map(|(rank, _)| *rank).collect()
    }
}

/// Says that a helper runs a turn, from its start until the end of the turn, also when the turn
/// ends with a panic or the task of the helper is dropped. A flag that stayed set would hold the
/// lead and the later helpers back.
pub(crate) struct Running {
    flag: Arc<AtomicBool>,
    gate: Arc<Gate>,
}

impl Running {
    pub(crate) fn start(flag: Arc<AtomicBool>, gate: Arc<Gate>) -> Running {
        flag.store(true, Ordering::SeqCst);
        gate.changed();
        Running { flag, gate }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
        self.gate.changed();
    }
}

fn may_start(running: &[Rank], rank: Rank, parallel: Option<usize>) -> bool {
    parallel.is_none_or(|most| running.iter().filter(|r| **r < rank).count() < most.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_running_agents_of_the_order_may_start() {
        // One request at once: only the first running helper, and the lead when none runs.
        assert!(may_start(&[0, 1], 0, Some(1)));
        assert!(!may_start(&[0, 1], 1, Some(1)));
        assert!(!may_start(&[0], LEAD, Some(1)));
        assert!(may_start(&[], LEAD, Some(1)));
        // A helper that ended its turn no longer holds a place.
        assert!(may_start(&[1], 2, Some(2)) && may_start(&[0, 1], 2, Some(3)));
        assert!(!may_start(&[0, 1], LEAD, Some(2)));
        // As many places as agents: nobody waits.
        assert!(may_start(&[0, 1, 2, 3], LEAD, Some(16)) && may_start(&[0, 1, 2, 3], LEAD, None));
    }

    #[test]
    fn each_endpoint_has_the_limit_that_the_config_gives_it() {
        let named = |name: &str, parallel| crate::config::Endpoint { name: name.into(), parallel, ..Default::default() };
        let mut config = Config { endpoints: vec![named("free", None), named("one", Some(1))], ..Config::default() };
        let limits = |config: &Config| ["default", "free", "one"].map(|name| Gates::of(config).get(name).parallel);
        assert_eq!(limits(&config), [Some(DEFAULT_PARALLEL), None, Some(1)]);
        config.endpoint.parallel = Some(2);
        assert_eq!(limits(&config), [Some(2), None, Some(1)]);
    }

    #[tokio::test]
    async fn the_lead_waits_until_its_helper_ends_its_turn() {
        let gate = Arc::new(Gate::new(Some(1)));
        let running = Arc::new(AtomicBool::new(true));
        let helper = gate.add(running.clone());
        tokio::time::timeout(Duration::from_millis(50), gate.wait(helper, LONG)).await.expect("the first helper starts at once");
        let lead = tokio::spawn({
            let gate = gate.clone();
            async move { gate.wait(LEAD, LONG).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!lead.is_finished(), "the lead waits while its helper runs");
        running.store(false, Ordering::SeqCst);
        gate.changed();
        tokio::time::timeout(Duration::from_secs(5), lead).await.expect("the lead goes on when its helper ends").unwrap();
    }

    const LONG: Duration = Duration::from_secs(3600);

    #[tokio::test]
    async fn the_lead_goes_on_after_the_most_wait_while_a_helper_still_runs() {
        let gate = Gate::new(Some(1));
        gate.add(Arc::new(AtomicBool::new(true)));
        tokio::time::timeout(Duration::from_secs(5), gate.wait(LEAD, Duration::from_millis(50))).await.expect("the wait has an end");
    }

    #[tokio::test]
    async fn a_helper_turn_that_panics_lets_the_others_go_on() {
        let gate = Arc::new(Gate::new(Some(1)));
        let flag = Arc::new(AtomicBool::new(false));
        gate.add(flag.clone());
        let turn = tokio::spawn({
            let (flag, gate) = (flag.clone(), gate.clone());
            async move {
                let _running = Running::start(flag, gate);
                panic!("a tool of the helper failed");
            }
        });
        assert!(turn.await.is_err(), "the turn panicked");
        assert!(!flag.load(Ordering::SeqCst), "the flag is clear after the panic");
        tokio::time::timeout(Duration::from_secs(5), gate.wait(LEAD, LONG)).await.expect("the lead goes on");
    }
}
