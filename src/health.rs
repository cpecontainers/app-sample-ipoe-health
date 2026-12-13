//! The health check's state, as draft-patterson-intarea-ipoe-health-05
//! section 3.2 describes it, fed one probe result at a time.
//!
//! Checks start at the retry interval. After `limit` successes in a row
//! they slow to the regular interval. If the first `limit` checks all
//! fail, the upstream router is taken not to reflect probes and checking
//! stops, without any recovery: the draft's "unusable".
//!
//! The draft leaves open what happens after a failure has been acted on.
//! Here checking carries on at the retry interval while the line is down,
//! and the first success counts as recovery and starts the climb back to
//! the regular interval. Only the first start can end in unusable, so an
//! outage longer than `limit` checks is never mistaken for a BNG that
//! does not reflect.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Params {
    pub interval: u64,
    pub retry: u64,
    pub limit: u32,
}

impl Default for Params {
    /// The draft's defaults, section 3.1.
    fn default() -> Params {
        Params {
            interval: 120,
            retry: 10,
            limit: 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Status {
    /// Probing at the retry interval until `limit` succeed.
    Starting,
    Up,
    /// At least one probe lost, fewer than `limit` in a row.
    Failing,
    /// `limit` probes lost in a row after the line had been up.
    Down,
    /// The first `limit` probes were all lost. No more are sent.
    Unusable,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Status::Starting => "Starting",
            Status::Up => "Up",
            Status::Failing => "Failing",
            Status::Down => "Down",
            Status::Unusable => "Unusable",
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Up,
    Failed,
    Recovered { down_for: Duration },
    Unusable,
}

#[derive(Debug)]
pub struct Health {
    pub status: Status,
    successes: u32,
    pub failures: u32,
    ever_up: bool,
    down_since: Option<Instant>,
}

impl Default for Health {
    fn default() -> Health {
        Health {
            status: Status::Starting,
            successes: 0,
            failures: 0,
            ever_up: false,
            down_since: None,
        }
    }
}

impl Health {
    /// Seconds until the next probe, or None once checking has stopped.
    pub fn wait(&self, p: &Params) -> Option<u64> {
        match self.status {
            Status::Up => Some(p.interval),
            Status::Unusable => None,
            _ => Some(p.retry),
        }
    }

    /// Starts checking again from the beginning, keeping whether the line
    /// was ever up. A change of settings does this, and is the way out of
    /// unusable.
    pub fn restart(&mut self) {
        self.status = Status::Starting;
        self.successes = 0;
        self.failures = 0;
    }

    pub fn record(&mut self, returned: bool, p: &Params, now: Instant) -> Option<Event> {
        if returned {
            self.failures = 0;
            self.successes += 1;
            match self.status {
                Status::Down => {
                    let down_for = self.down_since.take().map(|t| now - t).unwrap_or_default();
                    self.status = Status::Starting;
                    self.successes = 1;
                    Some(Event::Recovered { down_for })
                }
                Status::Failing => {
                    self.status = Status::Up;
                    None
                }
                Status::Starting if self.successes >= p.limit => {
                    self.status = Status::Up;
                    self.ever_up = true;
                    Some(Event::Up)
                }
                _ => None,
            }
        } else {
            self.successes = 0;
            self.failures += 1;
            match self.status {
                Status::Starting if self.failures >= p.limit && !self.ever_up => {
                    self.status = Status::Unusable;
                    Some(Event::Unusable)
                }
                Status::Starting | Status::Failing if self.failures >= p.limit => {
                    self.status = Status::Down;
                    self.down_since = Some(now);
                    Some(Event::Failed)
                }
                Status::Up if p.limit <= 1 => {
                    self.status = Status::Down;
                    self.down_since = Some(now);
                    Some(Event::Failed)
                }
                Status::Up => {
                    self.status = Status::Failing;
                    None
                }
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(h: &mut Health, results: &[bool]) -> Vec<Event> {
        let p = Params::default();
        let now = Instant::now();
        results
            .iter()
            .filter_map(|&r| h.record(r, &p, now))
            .collect()
    }

    #[test]
    fn limit_successes_bring_it_up_and_slow_it_down() {
        let mut h = Health::default();
        let p = Params::default();
        assert_eq!(h.wait(&p), Some(10));
        assert_eq!(run(&mut h, &[true, true]), []);
        assert_eq!(h.status, Status::Starting);
        assert_eq!(run(&mut h, &[true]), [Event::Up]);
        assert_eq!(h.wait(&p), Some(120));
    }

    #[test]
    fn a_bng_that_never_reflects_is_unusable_and_checking_stops() {
        let mut h = Health::default();
        assert_eq!(run(&mut h, &[false, false, false]), [Event::Unusable]);
        assert_eq!(h.wait(&Params::default()), None);
    }

    #[test]
    fn limit_losses_after_being_up_is_a_failure_then_a_recovery() {
        let mut h = Health::default();
        run(&mut h, &[true, true, true]);
        assert_eq!(run(&mut h, &[false]), []);
        assert_eq!(h.status, Status::Failing);
        assert_eq!(h.wait(&Params::default()), Some(10));
        assert_eq!(run(&mut h, &[false, false]), [Event::Failed]);
        assert_eq!(h.status, Status::Down);
        // A long outage stays down, never unusable.
        assert_eq!(run(&mut h, &[false; 10]), []);
        assert_eq!(h.status, Status::Down);
        assert!(matches!(
            run(&mut h, &[true])[..],
            [Event::Recovered { .. }]
        ));
        assert_eq!(h.status, Status::Starting);
        assert_eq!(run(&mut h, &[true, true]), [Event::Up]);
    }

    #[test]
    fn a_lost_probe_between_successes_changes_nothing_lasting() {
        let mut h = Health::default();
        run(&mut h, &[true, true, true]);
        assert_eq!(run(&mut h, &[false, true, false, false, true]), []);
        assert_eq!(h.status, Status::Up);
    }

    #[test]
    fn after_a_recovery_a_relapse_is_a_failure_not_unusable() {
        let mut h = Health::default();
        run(&mut h, &[true, true, true, false, false, false, true]);
        assert_eq!(run(&mut h, &[false, false, false]), [Event::Failed]);
    }

    #[test]
    fn a_restart_leaves_unusable() {
        let mut h = Health::default();
        run(&mut h, &[false, false, false]);
        h.restart();
        assert_eq!(h.status, Status::Starting);
        assert_eq!(run(&mut h, &[true, true, true]), [Event::Up]);
    }
}
