//! One service's or one device's run of failures: how many attempts it has cost, and when the next one is due.
//!
//! THE RUN LASTS UNTIL IT HAS BEEN WELL FOR LONG ENOUGH, and not until something came up. A program that starts, runs for
//! a second and dies has not recovered, and clearing its count each time it reported in would try it for ever.
//!
//! WHAT IS KEPT IS FACTS - the attempts spent, the failures counted, when the last one was - and never the next due tick.
//! That is worked out from the policy in force whenever it is asked for, so a changed delay moves a wait already running
//! and a lowered limit ends one, without anything having to go round and correct what was written down before.

use crate::restart_policy::{Policy, Then};
use crate::start_failure::Class;

/// A run of failures.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Streak {
	spent: u32,
	failures: u32,
	failed_at: u64,
	up_since: Option<u64>,
}

/// What comes after a failure.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Next {
	/// Another attempt, at this tick or as soon after it as it may run.
	Attempt { due: u64 },
	/// None: what the policy says happens then.
	Over { why: Over, then: Then },
}

/// Why there is no further attempt.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Over {
	/// Every attempt the policy allows has been made.
	Spent,
	/// The failure is one that starting again does not change.
	Permanent,
	/// It cannot be started a second time, or not after a crash.
	Once,
}

impl Over {
	pub const fn text(self) -> &'static str {
		match self {
			Over::Spent => "every attempt its policy allows has been made",
			Over::Permanent => "starting it again would fail the same way",
			Over::Once => "it is not started a second time",
		}
	}
}

impl Streak {
	pub const fn new() -> Streak {
		Streak { spent: 0, failures: 0, failed_at: 0, up_since: None }
	}

	/// It came up at `now`.
	pub fn up(&mut self, now: u64) {
		self.up_since = Some(now);
	}

	/// When it will have been up for as long as `policy` asks, or `None` while it is not up.
	pub fn healthy_at(&self, policy: &Policy) -> Option<u64> {
		self.up_since.map(|since| since.saturating_add(policy.reset_ticks()))
	}

	/// Whether it has been up without a fault for as long as `policy` asks.
	pub fn healthy(&self, policy: &Policy, now: u64) -> bool {
		self.healthy_at(policy).is_some_and(|at| now >= at)
	}

	/// The attempts spent, as they stand at `now`.
	pub fn spent(&self, policy: &Policy, now: u64) -> u32 {
		if self.healthy(policy, now) { 0 } else { self.spent }
	}

	/// The failures in this run, as they stand at `now`.
	pub fn failures(&self, policy: &Policy, now: u64) -> u32 {
		if self.healthy(policy, now) { 0 } else { self.failures }
	}

	/// When the last failure was, or `None` where this run has none.
	pub fn failed_at(&self) -> Option<u64> {
		(self.failures != 0).then_some(self.failed_at)
	}

	/// It failed at `now`. The number of this failure in its run, which starts afresh after a healthy interval.
	pub fn fail(&mut self, policy: &Policy, now: u64) -> u32 {
		if self.healthy(policy, now) {
			*self = Streak::new();
		}
		self.up_since = None;
		self.failures = self.failures.saturating_add(1);
		self.failed_at = now;
		self.failures
	}

	/// It ended at `now` and that is no failure: it was asked to stop, or it was lost to a sleep. What it had spent stays
	/// spent, unless it had been well for long enough by then, and the wait after its next failure is where it was.
	pub fn down(&mut self, policy: &Policy, now: u64) {
		if self.healthy(policy, now) {
			*self = Streak::new();
		}
		self.up_since = None;
	}

	/// An attempt is being made that counts.
	pub fn charge(&mut self) {
		self.spent = self.spent.saturating_add(1);
	}

	/// A charge that turned out to have bought no attempt, given back.
	pub fn refund(&mut self) {
		self.spent = self.spent.saturating_sub(1);
	}

	/// When the attempt after the last failure is due under `policy`.
	pub fn due(&self, policy: &Policy) -> u64 {
		self.failed_at.saturating_add(policy.wait_ticks(self.failures))
	}

	/// What comes after the last failure under `policy`. `again` is whether it can be started again at all.
	pub fn next(&self, policy: &Policy, class: Class, again: bool) -> Next {
		let over = |why| Next::Over { why, then: policy.then };
		if !again {
			over(Over::Once)
		} else if class == Class::Permanent {
			over(Over::Permanent)
		} else if !policy.attempts.allows(self.spent) {
			over(Over::Spent)
		} else {
			Next::Attempt { due: self.due(policy) }
		}
	}
}

/// Whether failure number `failures` of a run is written down: the first, and then each time the number has doubled. A
/// service tried for ever would otherwise fill the journal with itself.
pub const fn said(failures: u32) -> bool {
	failures.is_power_of_two()
}

#[cfg(test)]
mod tests;
