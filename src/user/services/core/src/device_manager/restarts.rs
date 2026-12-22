// HOW OFTEN A DEVICE IS BOUND AGAIN, AND HOW SOON: `service_logic::restart_policy`'s rules, applied to this program's
// nodes.
//
// THE DEVICE IS WHAT IS COUNTED, not the driver: every candidate of a node spends the one count, each judged by its own
// driver's policy, and the count goes on through incidents until the device has been well for as long as the policy asks.
//
// TWO QUESTIONS, ASKED APART. The policy says whether there is another bind and from which tick on. The incident says
// whether the chain it would be in has the time for it - and a bind the policy allows is not refused for that: the chain
// ends, the tick and the count stay, and the standing loop opens a chain for it when it is due. A bring-up pass has the
// boot's window and nothing past it, so what does not fit there is left to the standing loop as well, see `carried`.
//
// THE SETTINGS COME WHOLE, from ServiceManager, and until the first set the ones this system ships with hold. The device
// the system volume is on is bound again by those whatever is set, and so is every device it may be on while nobody has
// said which one it is.

use super::*;
use crate::device_reply::DEVICE_REPLY_BYTES;
use alloc::string::String;
use driver_binding::{Admission, Chain, SystemRoot};
use service_logic::binding_rows;
use service_logic::driver_settings::{self, DriverSettings};
use service_logic::restart_policy::{Kind, Policy};
use service_logic::restart_schedule::{Over, Streak, said};

// EVERY DRIVER OF THIS BUILD IN ONE MESSAGE, which is the longest thing the supervisor says here: a buffer it does not fit
// would cut it, and a set that is cut is refused.
pub(super) const CONTROL_BYTES: usize = {
	let longest = driver_settings::longest_message(&driver_names());
	assert!(longest <= abi::MAX_MESSAGE_BYTES);
	if longest < 256 { 256 } else { longest }
};

// THE BINDING SNAPSHOT OF A FULL TABLE, every row at its longest. DeviceService forwards it with one byte more.
pub(super) const SNAPSHOT_BYTES: usize = {
	let names = driver_names();
	let mut longest_name = 0;
	let mut at = 0;
	while at < names.len() {
		if names[at].len() > longest_name {
			longest_name = names[at].len();
		}
		at += 1;
	}
	let longest = binding_rows::reply_bytes(MAX_NODES_IN_FLIGHT, longest_name);
	assert!(longest < DEVICE_REPLY_BYTES && DEVICE_REPLY_BYTES <= abi::MAX_MESSAGE_BYTES);
	longest
};

const fn driver_names() -> [&'static [u8]; DRIVER_REGISTRY.len()] {
	let mut names: [&'static [u8]; DRIVER_REGISTRY.len()] = [b""; DRIVER_REGISTRY.len()];
	let mut at = 0;
	while at < names.len() {
		names[at] = DRIVER_REGISTRY[at].name;
		at += 1;
	}
	names
}

// WHOSE RULES HOLD, and which device none of them reaches.
pub(super) struct Rules {
	settings: DriverSettings,
	root: SystemRoot,
}

impl Rules {
	pub(super) fn new() -> Rules {
		Rules { settings: DriverSettings::shipped(), root: SystemRoot::Unknown }
	}

	pub(super) fn root(&self) -> SystemRoot {
		self.root
	}

	// WHERE THE SYSTEM VOLUME IS, once somebody has said - see `SystemRoot::resolve`. The disks it is not on take the
	// settings from here on.
	pub(super) fn resolve_root(&mut self, body: &[u8], probes: &[BindingId], nodes: &mut [Node]) {
		self.root.resolve(body, probes);
		self.reconsider(nodes);
	}

	// A SET OF SETTINGS, applied whole or not at all. The answer is the message to send back, or None for one that is not
	// answered: a set this program cannot read, or one that is older than what it runs under. The same set again is
	// answered again and changes nothing - its answer may be what got lost.
	pub(super) fn install(&mut self, message: &[u8], nodes: &mut [Node]) -> Option<Vec<u8>> {
		let Some(settings) = DriverSettings::decode(message) else {
			print(b"DeviceManager: a set of restart settings that cannot be read is refused; the last one stays\n");
			return None;
		};
		if settings.revision < self.settings.revision {
			return None;
		}
		let revision = settings.revision;
		if revision > self.settings.revision {
			self.settings = settings;
			self.reconsider(nodes);
		}
		Some(driver_settings::applied(revision))
	}

	// GIVE EACH NODE THE POLICIES ITS CANDIDATES RUN UNDER. A new node is given them before its first bind.
	pub(super) fn govern(&self, nodes: &mut [Node]) {
		for node in nodes {
			node.retries.exemption = match (node.protected(self.root), self.root) {
				(false, _) => "",
				(true, SystemRoot::Unknown) => binding_rows::MAY_HOLD_THE_VOLUME,
				(true, _) => binding_rows::HOLDS_THE_VOLUME,
			};
			node.retries.policies = if node.retries.exemption.is_empty() { node.candidates.iter().map(|entry| self.settings.policy_of(core::str::from_utf8(entry.name).unwrap_or(""))).collect() } else { Vec::new() };
		}
	}

	fn reconsider(&self, nodes: &mut [Node]) {
		self.govern(nodes);
		for node in nodes {
			node.reconsider();
		}
	}
}

// What a node's automatic binds have cost, and what the next one waits for.
#[derive(Default)]
pub(super) struct Retries {
	// One for each candidate, or none where the rules this system ships with hold.
	pub(super) policies: Vec<Policy>,
	// Why no setting reaches this device, or empty.
	pub(super) exemption: &'static str,
	pub(super) streak: Streak,
	// THE TICK A SLEEP TOOK THE DEVICE AT, until the one bind that gives it back has claimed it. That bind is the sleep's:
	// it is not charged and it is not refused for what the policy has left - see `Admission::FreeRebind`.
	pub(super) lost_at: Option<u64>,
	// THE NEXT BIND IS THE STANDING LOOP'S: the chain it was to be in has no time left for it. No bring-up pass waits for
	// such a node.
	pub(super) carried: bool,
}

// Whether another automatic bind follows a failure.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Further {
	No,
	Yes,
	// It does, and this is not a failure to write down: a device tried for ever would fill the console with itself.
	Quietly,
}

impl Node {
	// THE POLICY OF THE DRIVER IT RUNS, or of the one the next bind is for.
	pub(super) fn policy(&self) -> Policy {
		let policies = &self.retries.policies;
		policies.get(self.running.unwrap_or(self.candidate)).or(policies.last()).copied().unwrap_or(Kind::Driver.shipped())
	}

	// How many of its policy's binds this run of failures has spent.
	pub(super) fn spent(&self, now: u64) -> u32 {
		self.retries.streak.spent(&self.policy(), now)
	}

	pub(super) fn failures(&self, now: u64) -> u32 {
		self.retries.streak.failures(&self.policy(), now)
	}

	// Whose account the next bind is on, as far as the count goes.
	pub(super) fn allowance(&self, now: u64) -> Option<Admission> {
		driver_binding::admission(self.retry_once.then_some(self.retry_pending), self.retries.lost_at.is_some(), self.policy().attempts.allows(self.spent(now)))
	}

	// Whether another automatic bind follows failure number `failure` of the run - 0 for an end that is none, which is
	// always written down.
	pub(super) fn further(&self, failure: u32, now: u64) -> Further {
		match self.allowance(now) {
			None | Some(Admission::Operator) => Further::No,
			Some(_) if failure == 0 || said(failure) => Further::Yes,
			Some(_) => Further::Quietly,
		}
	}

	// WHETHER ITS BINDING ENDING FOR `cause` IS ONE OF A LONG RUN: the first failure of a run is written down, and each one
	// the count has doubled at, and always the one nothing follows.
	pub(super) fn ends_quietly(&self, cause: Option<FailureCause>) -> bool {
		let now = clock();
		cause.is_some_and(FailureCause::retryable) && self.stop_intent == driver_binding::StopIntent::Fault && self.further(self.failures(now).saturating_add(1), now) == Further::Quietly
	}

	// ONE BIND, admitted against the count and the chain's time, and charged where it is the policy's.
	pub(super) fn admit_bind_attempt(&mut self, now: u64) -> Option<Admission> {
		let admitted = driver_binding::admit_attempt(self.allowance(now), now, self.incident.deadline, self.incident.teardown_reserve)?;
		if admitted == Admission::Automatic {
			self.retries.streak.charge();
		}
		Some(admitted)
	}

	// The claim was refused, so nothing ran: what was charged for it is given back, and a grant nobody claimed stays.
	pub(super) fn refund_unclaimed_attempt(&mut self, admitted: Admission) {
		if admitted == Admission::Automatic {
			self.retries.streak.refund();
		}
	}

	// The device is claimed, and with it whichever grant the bind was on is used up.
	pub(super) fn claim_admitted(&mut self) {
		if self.retry_once {
			self.retry_pending = false;
		}
		self.retries.lost_at = None;
		self.record.attempts = self.record.attempts.saturating_add(1);
	}

	// ITS BINDING CAME TO AN END. `fault` says whether that is a failure of the run; one that was asked for is not, and
	// neither is a device a sleep took.
	pub(super) fn ended(&mut self, fault: bool, now: u64) {
		let policy = self.policy();
		if fault && self.retries.lost_at.is_none() {
			#[cfg(feature = "development")]
			faults::told(self.driver_name(), self.index, format_args!("failed {now}"));
			self.retries.streak.fail(&policy, now);
		} else {
			self.retries.streak.down(&policy, now);
		}
	}

	// WHEN THE NEXT BIND IS DUE, from the tick of what it follows and the policy in force: a node in `Backoff` waits for
	// that, here or - where the chain ends before it - in the standing loop.
	pub(super) fn await_retry(&mut self) {
		let policy = self.policy();
		let due = match self.retries.lost_at {
			Some(at) => at.saturating_add(policy.wait_ticks(self.failures(clock()))),
			None => self.retries.streak.due(&policy),
		};
		self.retry_at = due.max(1);
		#[cfg(feature = "development")]
		faults::told(self.driver_name(), self.index, format_args!("waits until {due}"));
		if self.incident.opened && !self.incident.allows_backoff(due.saturating_sub(clock())) {
			self.carry();
		}
	}

	// THE CHAIN IS OVER AND ITS NEXT BIND IS NOT. What it is waiting for is kept; the time is the standing loop's to open.
	fn carry(&mut self) {
		self.incident.opened = false;
		self.retries.carried = true;
	}

	// A bind the count allows and the chain has no time for is left where it is.
	pub(super) fn carry_over(&mut self) {
		self.carry();
		self.waiting_for_claim = false;
		if self.record.state == BindingState::Backoff {
			self.retry_at = clock().max(1);
		} else {
			self.restart_requested = true;
		}
	}

	// A chain of its own for a bind an earlier one had no time for, or whose chain ran out while it waited. THE STANDING
	// LOOP'S ALONE: in a bring-up pass this would be a way round the boot's deadline.
	pub(super) fn open_for_a_retry(&mut self) {
		if self.retries.carried || (self.incident.opened && !self.incident.allows_backoff(0)) {
			self.open_chain(Chain::Recovery);
		}
	}

	pub(super) fn open_chain(&mut self, chain: Chain) {
		self.incident = Incident::open(chain);
		self.retries.carried = false;
	}

	// The tick a wait for its next bind ends at, or 0 for a node that waits for none.
	pub(super) fn retry_due(&self) -> u64 {
		if self.record.state == BindingState::Backoff { self.retry_at } else { 0 }
	}

	// The same, for a bring-up pass: 0 too for a bind that is the standing loop's.
	pub(super) fn retry_due_in_this_pass(&self) -> u64 {
		if self.retries.carried { 0 } else { self.retry_due() }
	}

	// THE SETTINGS CHANGED UNDER A NODE THAT IS WAITING. A bind the count no longer allows is called off here and the
	// policy's `then` applied, once; one it still does moves to the tick the new policy puts it at. A bind already under
	// way keeps the count it was admitted by, and a grant - an operator's, or a sleep's - is not the policy's to take.
	fn reconsider(&mut self) {
		if self.retry_due() == 0 || self.retry_once {
			return;
		}
		if self.allowance(clock()).is_none() {
			self.out_of_attempts();
		} else if !self.waiting_for_claim {
			self.await_retry();
		}
	}

	// EVERY BIND THE POLICY ALLOWS HAS BEEN MADE: the device stays as it is until an operator or the next boot - or the
	// next candidate, where that one's own policy allows more.
	fn out_of_attempts(&mut self) {
		say_line(&[&driver_text(self.driver_name()), b" is not bound again: ", Over::Spent.text().as_bytes()]);
		self.call_off();
		spend_candidate(self);
		self.restart_requested = self.candidate < self.candidates.len() && self.allowance(clock()).is_some();
	}

	// NO BIND FOLLOWS, whatever was waited for. A node in `Backoff` has failed; every other state is what it was.
	pub(super) fn call_off(&mut self) {
		self.retry_at = 0;
		self.waiting_for_claim = false;
		self.restart_requested = false;
		self.retries.lost_at = None;
		self.retries.carried = false;
		if self.record.state == BindingState::Backoff {
			let cause = self.record.failure.unwrap_or(FailureCause::HandshakeTimeout);
			self.record.record_failure(cause);
		}
	}

	// ITS RULES AS THE INVENTORY SHOWS THEM: the policy, why there is none, the binds spent, and how many milliseconds the
	// next one is away.
	pub(super) fn retries_shown(&self) -> (String, String, u32, Option<u64>) {
		let now = clock();
		let policy = if self.retries.exemption.is_empty() { self.policy().text() } else { String::new() };
		let due = (self.retry_due() != 0 && !self.waiting_for_claim).then(|| self.retry_at.saturating_sub(now).saturating_mul(1000 / TICKS_PER_SECOND));
		(policy, String::from(self.retries.exemption), self.spent(now), due)
	}
}
