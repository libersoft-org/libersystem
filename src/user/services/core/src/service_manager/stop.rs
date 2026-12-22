// WHAT HAPPENS WHEN A SERVICE ENDS, whoever ended it: a failure is counted and what its policy says comes next is decided
// at once; what is left of the instance is ended and confirmed gone; an operator's stop goes down the reverse
// dependency order one confirmed ending at a time.
//
// NONE OF IT WAITS. A process is asked to end and its handle says when it has, in the standing loop's wait set with
// everything else - so a service that takes its whole bound to die holds up nobody's `alive`, retry or stop but its own.
//
// AND NOTHING NEW IS STARTED OVER SOMETHING THAT HAS NOT ENDED. A service whose last instance could not be confirmed gone
// keeps its place taken: a second DeviceManager binding under the first one's drivers is worse than none.

use super::*;
use restart_policy::{Attempts, Then, time_text};
use restart_schedule::{Next, Over, said};
use roles::text;
use service_logic::service_lifecycle::{Barrier, Candidate, may_start, next_startable};
use service_logic::start_failure::Class;
use service_logic::{restart_policy, restart_schedule};
use start::{Abandoned, CRASHED, Why};

// How long a SIG_KILLed service is given to end, in a stop or a shutdown, before it is said that it has not.
pub(super) const KILL_DRAIN_TICKS: u64 = 200;
// How long before a Domain that could not be killed is tried again.
const DOMAIN_RETRY_TICKS: u64 = 100;

// THE STARTS THAT CANNOT BE MADE TWICE: what each is handed is handed over once, whole, and is gone from here when the
// start fails. The disks and the live image; the font catalogue's admin root and the other operator roots
// PermissionManager takes; DisplayService's and the shell's ends of channels whose peers must see them close; the key
// channels, and the pointer channel InputService made for ConsoleService. `check-bootstrap-plan` holds this list against
// the manifest's exclusive roles and against what `roles` takes.
pub(super) const ONE_SHOT: [&[u8]; 9] = [b"storage_service", b"media_storage", b"iso_storage", b"udf_storage", b"permission_manager", b"display_service", b"shell", b"input_service", b"console_service"];

// Whether a start of it that failed can be made again in place.
pub(super) fn repeatable(idx: usize) -> bool {
	idx == PROBE || !ONE_SHOT.contains(&MANIFEST[idx].name)
}

// Whether a crash of it is mended by a new instance. An `escalate` service's clients hold the channels they were handed at
// their own start, and a replacement would leave every one of them dead.
pub(super) fn replaced_after_a_crash(idx: usize) -> bool {
	idx == PROBE || MANIFEST[idx].restart == Restart::Transparent
}

// What is left of an instance, until it is confirmed gone.
pub(super) struct Reap {
	task: u64,
	domain: u64,
	// When it is said that it has not ended, and whether it was.
	until: u64,
	late: bool,
	// When the Domain is tried again, after a kill the kernel refused.
	again: u64,
	// Until when a gate has it seem not to have ended.
	#[cfg(feature = "development")]
	lingers: u64,
}

impl Reap {
	pub(super) fn task(&self) -> u64 {
		#[cfg(feature = "development")]
		if self.lingers != 0 {
			return 0;
		}
		self.task
	}

	pub(super) fn wake_at(&self) -> u64 {
		let bound = if self.late { 0 } else { self.until };
		#[cfg(feature = "development")]
		let bound = sooner(bound, self.lingers);
		sooner(bound, if self.domain != 0 { self.again } else { 0 })
	}
}

// ONE OPERATOR'S STOP: the services in it, and who is told when they are down.
pub(super) struct StopJob {
	members: Vec<usize>,
	admin: u64,
	told: bool,
	cursor: usize,
}

impl Supervisor {
	// ---- a failure -----------------------------------------------------------------

	// A SERVICE THAT WAS RUNNING HAS ENDED, seen once by its control channel closing.
	pub(super) fn crashed(&mut self, idx: usize) {
		let sleeping = self.sleeper.running();
		if idx != PROBE {
			self.sleeper.lost(sleep::Target::Service(idx));
		}
		let abandoned = self.withdraw(idx);
		if self.set.rows[idx].state == State::Stopping {
			// ENDED WHILE IT WAS BEING STOPPED, which is what was asked of it.
			self.reap(idx, abandoned);
			return;
		}
		// THE PROBE KILLED FOR A MISSED HEARTBEAT HUNG, and that is what took it down whatever its channel says.
		let failure = &mut self.set.rows[idx].failure;
		if *failure != Failure::Hung {
			*failure = Failure::Crashed;
		}
		self.set.rows[idx].reason.clear();
		self.failed(idx, CRASHED, Reason::Faulted, sleeping);
		self.reap(idx, abandoned);
	}

	// THE INSTANCE'S CHANNELS AND ROOTS TAKEN BACK: nobody is given a connection to it from here on, and what was asked on
	// them ends. What is left to end is answered.
	pub(super) fn withdraw(&mut self, idx: usize) -> Abandoned {
		let row = &mut self.set.rows[idx];
		let channel = core::mem::take(&mut row.channel);
		let abandoned = Abandoned { task: core::mem::take(&mut row.task), domain: core::mem::take(&mut row.domain), running: true };
		self.drop_requester(channel);
		self.lost(idx, channel);
		// WHAT WAS STARTING ON TOP OF IT IS GIVEN UP FIRST: a request such a start has out on one of the roots closed below
		// would otherwise end unanswered, and be counted against a service that did nothing wrong.
		if idx != PROBE {
			self.cancel_dependents(idx);
		}
		self.retire(channel);
		if idx != PROBE {
			for slot in 0..MAX_ROLES {
				let root = core::mem::take(&mut self.kept.ends[idx][slot]);
				self.retire(root);
			}
		}
		abandoned
	}

	// COUNTED, AND WHAT COMES NEXT DECIDED, at the tick it failed. The caller has written down what is known of the
	// failure; `sleeping` is whether a sleep's transaction holds every launch back.
	pub(super) fn failed(&mut self, idx: usize, class: Class, reason: Reason, sleeping: bool) {
		let now = clock();
		let policy = self.policy_of(idx);
		let name = name_of(idx);
		let crash = reason == Reason::Faulted;
		let again = if crash { replaced_after_a_crash(idx) } else { repeatable(idx) };
		let row = &mut self.set.rows[idx];
		let count = row.streak.fail(&policy, now);
		// THE FIRST FAILURE OF A RUN IS SAID, and then one each time their number has doubled.
		row.said = said(count);
		let tell = row.said;
		let why = row.reason.clone();
		let next = row.streak.next(&policy, class, again);
		self.mark(
			name,
			if crash {
				"crashed"
			} else if class == Class::Permanent {
				"refused"
			} else {
				"failed"
			},
		);
		if tell {
			if crash {
				console_report(name, if sleeping { b"crashed during a sleep's transaction - restarted once it has ended" } else { b"crashed" });
				self.record_event(name, b"crashed");
			} else {
				// A SERVICE THAT DID NOT START SAYS SO, on the console, by name. It was silent once, and a failed
				// PermissionManager showed as a gap between two lines nobody counts - the first visible symptom was the shell
				// never appearing, four services later.
				print(alloc::format!("ServiceManager: {}: FAILED to start\nServiceManager: {}: {why}\n", text(name), text(name)).as_bytes());
				self.record_event(name, why.as_bytes());
			}
		}
		let (from, epoch) = (self.set.rows[idx].state, self.set.rows[idx].epoch);
		match next {
			Next::Attempt { due } => {
				self.set.rows[idx].retry = true;
				self.set.rows[idx].state = State::Waiting;
				self.lifecycle.record(idx, from, State::Waiting, epoch, reason);
				if tell {
					let made = self.set.rows[idx].streak.spent(&policy, now) + 1;
					let of = match policy.attempts {
						Attempts::Finite(limit) => alloc::format!(" of {limit}"),
						Attempts::Unlimited => String::new(),
					};
					print(alloc::format!("ServiceManager: {}: it is started again in {} - retry {made}{of}\n", text(name), time_text(due.saturating_sub(now).saturating_mul(1000) / TICKS_PER_SECOND)).as_bytes());
				}
			}
			Next::Over { why, then } => {
				self.lifecycle.record(idx, from, State::Failed, epoch, if why == Over::Spent { Reason::BudgetSpent } else { reason });
				self.given_up(idx, why, then);
			}
		}
	}

	// THERE IS NO NEXT ATTEMPT: it stays failed, and what its policy says happens then happens now. Said whatever the run's
	// count is - this is the end of the run.
	fn given_up(&mut self, idx: usize, why: Over, then: Then) {
		let name = name_of(idx);
		self.set.rows[idx].retry = false;
		self.set.rows[idx].state = State::Failed;
		self.mark(name, "over");
		console_report(name, b"escalated");
		self.record_event(name, b"escalated");
		print(alloc::format!("ServiceManager: {}: {} - it stays failed\n", text(name), why.text()).as_bytes());
		// THE PROBE NEVER RESTARTS THE MACHINE. It exists to be killed, and proves the machinery and nothing about the system.
		if then == Then::Reboot && idx != PROBE {
			match self.settings.guard.permits() {
				Ok(()) => self.ask_power(POWER_REBOOT, false, alloc::format!("{}'s restart policy", text(name))),
				Err(refused) => {
					print(alloc::format!("ServiceManager: {}: its policy restarts the machine, and it does not: {refused}\n", text(name)).as_bytes());
					self.record_event(name, alloc::format!("policy reboot suppressed: {refused}").as_bytes());
				}
			}
		}
	}

	// THE POLICY CHANGED UNDER RUNS OF FAILURES ALREADY GOING: one that has now had its attempts ends here, once, and one
	// that has not is due when the new schedule says - which nothing has to write down, since the due tick is worked out
	// from the failure whenever it is asked for.
	pub(super) fn reconsider(&mut self) {
		for idx in 0..ALL {
			if self.set.rows[idx].state != State::Waiting || !self.set.rows[idx].retry {
				continue;
			}
			let policy = self.policy_of(idx);
			if let Next::Over { why, then } = self.set.rows[idx].streak.next(&policy, Class::Transient, true) {
				let epoch = self.set.rows[idx].epoch;
				self.lifecycle.record(idx, State::Waiting, State::Failed, epoch, Reason::BudgetSpent);
				self.given_up(idx, why, then);
			}
		}
	}

	// WHAT NEEDED `idx` WHILE IT WAS STARTING HAS LOST IT, and its start with it. That counts for nothing: it waits for the
	// dependency as it did before - unless it was given something that cannot be given twice, and then it is over.
	fn cancel_dependents(&mut self, idx: usize) {
		for dependent in 0..N {
			if self.set.rows[dependent].attempt.is_none() || !depends(dependent, idx) {
				continue;
			}
			let Some((why, taken)) = self.cancel_start(dependent) else { continue };
			let row = &mut self.set.rows[dependent];
			if taken && !repeatable(dependent) {
				row.reason = alloc::format!("{} ended while it was starting", text(MANIFEST[idx].name));
				row.failure = Failure::Bootstrap;
				self.failed(dependent, Class::Transient, Reason::BootstrapRefused, false);
				continue;
			}
			// AN OPERATOR'S HAS BEEN ANSWERED, and stays down as an answer that it did not start says.
			row.state = match why {
				Why::First => State::Absent,
				Why::Retry => State::Waiting,
				Why::Operator(_) => State::Failed,
			};
			row.retry = why == Why::Retry;
		}
	}

	// ---- what is left of an instance ----------------------------------------------

	pub(super) fn reap(&mut self, idx: usize, abandoned: Abandoned) {
		let Abandoned { mut task, domain, running } = abandoned;
		if task != 0 {
			if running {
				signal(task, SIG_KILL);
			} else {
				// LOADED AND NEVER LET RUN: there is nothing to wait for.
				close(core::mem::take(&mut task));
			}
		}
		let now = clock();
		#[cfg(feature = "development")]
		let lingers = self.faults.lingers(idx, now);
		self.set.rows[idx].reap = Some(Reap {
			task,
			domain,
			until: now.saturating_add(KILL_DRAIN_TICKS),
			late: false,
			again: 0,
			#[cfg(feature = "development")]
			lingers,
		});
		self.drive_reap(idx, now);
	}

	// Whether it is all gone, or something of it moved.
	pub(super) fn drive_reap(&mut self, idx: usize, now: u64) -> bool {
		let name = name_of(idx);
		let row = &mut self.set.rows[idx];
		let Some(reap) = row.reap.as_mut() else { return false };
		let mut moved = false;
		// THE SUBTREE FIRST, and also where the manager itself has already gone: its drivers live in Domains beneath this one,
		// each holding a device claim, and a claim held by a process nobody supervises is one the next manager cannot take.
		// CLOSED ONCE THE KILL SUCCEEDED and not before - a handle given up on a Domain that still runs is the last way to end
		// it.
		if reap.domain != 0 && now >= reap.again {
			if domain_kill(reap.domain) >= 0 {
				close(core::mem::take(&mut reap.domain));
				console_report(name, b"its driver subtree was killed with it");
				moved = true;
			} else {
				if reap.again == 0 {
					console_report(name, b"its driver subtree could not be killed - it is not started again until it has been");
				}
				reap.again = now.saturating_add(DOMAIN_RETRY_TICKS);
			}
		}
		#[cfg(feature = "development")]
		if reap.lingers != 0 && now >= reap.lingers {
			reap.lingers = 0;
		}
		if reap.task() != 0 && poll_ready(reap.task) {
			close(core::mem::take(&mut reap.task));
			moved = true;
		}
		if reap.task == 0 && reap.domain == 0 {
			row.reap = None;
			let stopping = row.state == State::Stopping;
			self.mark(name, "gone");
			if stopping {
				self.stopped(idx);
			}
			return true;
		}
		if !reap.late && now >= reap.until {
			reap.late = true;
			console_report(name, b"did not end within its bound after SIG_KILL - it is left behind");
			return true;
		}
		moved
	}

	// ---- an operator's stop --------------------------------------------------------

	// STOP `target` AND WHAT DEPENDS ON IT, dependents first - the shell excepted, which depends on everything and is the
	// terminal this was asked on.
	pub(super) fn begin_stop(&mut self, target: usize, admin: u64) {
		let mut scope = [false; N];
		scope[target] = true;
		let mut grew = true;
		while grew {
			grew = false;
			for idx in 0..N {
				if !scope[idx] && lifecycle::depends_on_scoped(idx, &scope) {
					scope[idx] = true;
					grew = true;
				}
			}
		}
		if let Some(shell) = index_of(b"shell") {
			scope[shell] = false;
		}
		// WANTED DOWN FROM NOW ON, every one of them, and before anything of it is ended: a retry that fell due meanwhile
		// would otherwise start what this is taking down.
		let mut members: Vec<usize> = Vec::new();
		for idx in (0..N).filter(|&idx| scope[idx]) {
			let state = self.set.rows[idx].state;
			if matches!(state, State::Failed | State::Stopped) {
				continue;
			}
			self.set.rows[idx].desired = Desired::Stopped;
			self.set.rows[idx].retry = false;
			// WHAT NEVER STARTED IS DOWN ALREADY.
			if state == State::Absent {
				self.set.rows[idx].state = State::Stopped;
				continue;
			}
			members.push(idx);
		}
		// STARTS NOT YET FINISHED ARE GIVEN UP FIRST: what they were using is about to go.
		for &idx in &members {
			if self.set.rows[idx].attempt.is_some() {
				self.set.rows[idx].state = State::Stopping;
				self.cancel_start(idx);
			} else if self.set.rows[idx].state == State::Waiting {
				self.set.rows[idx].state = State::Stopping;
				if self.set.rows[idx].reap.is_none() {
					self.stopped(idx);
				}
			}
		}
		self.stops.push(StopJob { members, admin, told: false, cursor: 0 });
		self.drive_stops();
	}

	// Whether any stop moved.
	pub(super) fn drive_stops(&mut self) -> bool {
		let mut moved = false;
		let mut jobs = core::mem::take(&mut self.stops);
		jobs.retain_mut(|job| {
			let mut round = 0;
			while round < job.members.len() {
				let idx = job.members[job.cursor % job.members.len()];
				let row = &self.set.rows[idx];
				let waits = job.members.iter().any(|&other| other != idx && depends(other, idx) && matches!(self.set.rows[other].state, State::Ready | State::Stopping));
				if row.state == State::Ready && !waits && !job.members.iter().any(|&other| self.set.rows[other].state == State::Stopping) {
					self.set.rows[idx].state = State::Stopping;
					let abandoned = self.withdraw(idx);
					self.reap(idx, abandoned);
					moved = true;
					round = 0;
				} else if row.state == State::Stopping {
					// ONE AT A TIME, AND IT IS NOT DOWN YET.
					break;
				} else {
					job.cursor += 1;
					round += 1;
				}
			}
			let down = |idx: &usize| self.set.rows[*idx].state == State::Stopped;
			let late = job.members.iter().any(|&idx| self.set.rows[idx].reap.as_ref().is_some_and(|reap| reap.late));
			let done = job.members.iter().all(down);
			if !job.told && (done || late) {
				// ANSWERED ONCE. A member that has not ended makes this an incomplete stop, whatever becomes of it later: the
				// rest goes on without the operator waiting for it.
				job.told = true;
				let mut reply: Vec<u8> = if done { b"STOPPED\n".to_vec() } else { b"INCOMPLETE\n".to_vec() };
				let names: Vec<&[u8]> = self.stop_order.iter().filter(|idx| job.members.contains(idx)).map(|&idx| MANIFEST[idx].name).collect();
				reply.extend_from_slice(&names.join(&b'\n'));
				if !done {
					reply.extend_from_slice(b"\n");
					let left: Vec<&[u8]> = job.members.iter().filter(|idx| !down(idx)).map(|&idx| MANIFEST[idx].name).collect();
					reply.extend_from_slice(b"still up: ");
					reply.extend_from_slice(&left.join(&b' '));
				}
				self.reply(job.admin, &reply);
				moved = true;
			}
			!done
		});
		// A STOP ASKED FOR MEANWHILE was put beside the ones this went over.
		jobs.append(&mut self.stops);
		self.stops = jobs;
		if self.stops.is_empty() {
			self.stop_order.clear();
		}
		moved
	}

	// It is down, and gone.
	fn stopped(&mut self, idx: usize) {
		let row = &mut self.set.rows[idx];
		let epoch = row.epoch;
		row.state = State::Stopped;
		row.desired = Desired::Stopped;
		row.failure = Failure::Stopped;
		row.reason.clear();
		self.lifecycle.record(idx, State::Stopping, State::Stopped, epoch, Reason::StopRequested);
		self.record_event(name_of(idx), b"stopped");
		console_report(name_of(idx), b"stopped");
		self.stop_order.push(idx);
	}

	// ---- the starts that may be made ----------------------------------------------

	fn barrier(&self) -> Barrier {
		Barrier { verdict_owed: self.verdict_owed, sleeping: self.sleeper.running(), shutting_down: self.shutting_down }
	}

	// Everything it depends on is up. The probe depends on the bring-up being over and on nothing else.
	pub(super) fn has_its_dependencies(&self, idx: usize) -> bool {
		if idx == PROBE { self.brought_up && !self.probe_held } else { MANIFEST[idx].deps.iter().all(|dep| index_of(dep).is_some_and(|at| self.set.ready(at))) }
	}

	pub(super) fn may_start_now(&self, idx: usize, state: State) -> bool {
		let row = &self.set.rows[idx];
		may_start(Candidate { pending: row.state == state && row.reap.is_none(), wanted: row.desired == Desired::Running, before_verdict: idx != PROBE && self.before_verdict[idx], spent_inputs: row.spent }, self.barrier())
	}

	// START WHAT MAY BE STARTED: every retry that is due, and one first start at a time, in the manifest's order. Whether
	// anything was.
	//
	// ONE FIRST START AT A TIME, because the order services come up in is a thing other programs read: the reports relayed up
	// the boot chain are in it. A retry waits for nobody.
	pub(super) fn dispatch_starts(&mut self, now: u64) -> bool {
		let mut moved = false;
		for idx in 0..ALL {
			if !self.may_start_now(idx, State::Waiting) || !self.has_its_dependencies(idx) {
				continue;
			}
			// JUDGED AGAIN AS IT IS ABOUT TO BE MADE, under the policy in force now.
			let policy = self.policy_of(idx);
			if let Next::Attempt { due } = self.set.rows[idx].streak.next(&policy, Class::Transient, true)
				&& due <= now
			{
				self.begin_start(idx, Why::Retry);
				moved = true;
			}
		}
		if !self.first_starts_held() {
			let pending = |idx: usize| self.may_start_now(idx, State::Absent);
			let ready = |dep: &[u8]| index_of(dep).is_some_and(|at| self.set.ready(at));
			let next = next_startable(self.cursor, N, pending, |idx| MANIFEST[idx].deps, ready).or_else(|| next_startable(0, N, pending, |idx| MANIFEST[idx].deps, ready));
			if let Some(idx) = next {
				self.cursor = idx + 1;
				self.begin_start(idx, Why::First);
				moved = true;
			} else if self.may_start_now(PROBE, State::Absent) && self.brought_up {
				self.begin_start(PROBE, Why::First);
				moved = true;
			}
		}
		moved
	}

	// Whether a first start is under way, or something every later one relies on is still being fetched.
	pub(super) fn first_starts_held(&self) -> bool {
		self.phase.is_some() || self.is_reserving() || self.set.rows.iter().any(|row| row.attempt.as_ref().is_some_and(|attempt| attempt.why == Why::First))
	}

	// Whether a first start could be made now, or is being.
	pub(super) fn first_starts_left(&self) -> bool {
		(self.verdict_owed && !self.restore.is_barred()) || self.first_starts_held() || (0..N).any(|idx| self.may_start_now(idx, State::Absent) && self.has_its_dependencies(idx))
	}

	// When the next retry is due, among those that may be made.
	pub(super) fn next_retry(&self) -> u64 {
		let mut wake = 0;
		for idx in 0..ALL {
			if self.may_start_now(idx, State::Waiting) && self.has_its_dependencies(idx) {
				wake = sooner(wake, self.set.rows[idx].streak.due(&self.policy_of(idx)).max(1));
			}
		}
		wake
	}

	// ---- an operator's start -------------------------------------------------------

	// START A SERVICE THAT IS DOWN, with its count afresh. Refused for one whose inputs are gone, for one that has served and
	// whose clients would be left with dead channels, and while what is left of the last instance has not ended: saying no
	// is better than a service nobody can reach.
	pub(super) fn operator_start(&mut self, idx: usize, admin: u64) {
		let row = &self.set.rows[idx];
		let down = matches!(row.state, State::Stopped | State::Failed) && row.reap.is_none() && !row.spent;
		let may = down && repeatable(idx) && (replaced_after_a_crash(idx) || !row.served) && self.has_its_dependencies(idx) && !self.verdict_owed && !self.shutting_down;
		if !may {
			self.reply(admin, b"NOTSTARTED");
			return;
		}
		self.set.rows[idx].streak = restart_schedule::Streak::new();
		self.begin_start(idx, Why::Operator(admin));
	}

	// ---- the machine's power -------------------------------------------------------

	// THE ORDERLY SEQUENCE IS ACCEPTED: nothing is started from here on, and what was being started is given up. It runs
	// at once, or when the sleep's transaction it ends has unwound.
	pub(super) fn ask_power(&mut self, action: u64, without_notice: bool, door: String) {
		if self.shutting_down {
			return;
		}
		self.shutting_down = true;
		for idx in 0..ALL {
			if self.cancel_start(idx).is_some() || self.set.rows[idx].retry {
				self.set.rows[idx].retry = false;
				self.set.rows[idx].state = State::Stopped;
			}
		}
		self.cancel_settings();
		self.cancel_resolves();
		if self.sleeper.running() {
			self.sleeper.end_by(sleep::Door { name: door, action });
		} else {
			self.power_due = Some((action, without_notice));
		}
	}

	// THE ORDERLY SEQUENCE: the service tree torn down in reverse-dependency order - the shutdown notice first, unless the
	// development hook leaves it out - and the machine powered off or rebooted through SystemManager's service.
	pub(super) fn run_power(&mut self, action: u64, without_notice: bool) {
		let notice: proto::system::ShutdownAction = if action == POWER_REBOOT { proto::system::ShutdownAction::Reboot } else { proto::system::ShutdownAction::PowerOff };
		// SAID AS IT BEGINS, whichever door it came in by: what happens to the machine from here on is this sequence's.
		print(if action == POWER_REBOOT { b"supervisor: the orderly reboot begins\n" } else { b"supervisor: the orderly power-off begins\n" });
		if without_notice {
			debug_write(b"service_manager: the shutdown notice is skipped (development hook)\n");
		}
		// WHAT WAS GIVEN UP IS ENDED BEFORE WHAT IT WAS USING, within one bound for all of it.
		let until = clock().saturating_add(KILL_DRAIN_TICKS);
		for idx in 0..ALL {
			while self.set.rows[idx].reap.is_some() && clock() < until {
				if !self.drive_reap(idx, clock())
					&& let Some(reap) = self.set.rows[idx].reap.as_ref()
				{
					let watched = if reap.task() != 0 { reap.task() } else { self.park };
					wait(watched, if reap.domain != 0 { until.min(reap.again) } else { until });
				}
			}
		}
		let ticks = if without_notice { None } else { Some(self.settings.shutdown_notice_ticks) };
		self.shutdown_all(notice, ticks);
		// Say so before doing it. Powering off destroys the evidence of why: the machine
		// stops, QEMU exits 0 with no reset and no fault, and from outside that is
		// indistinguishable from a clean shutdown - which is how a suite came to end
		// mid-run with nothing naming who ended it.
		debug_write(b"service_manager: power verb - shutting down\n");
		// THROUGH THE SERVICE THAT HOLDS THE AUTHORITY, not through the syscall: `power` is a CLIENT CHANNEL of the
		// `system_power` service SystemManager serves.
		//
		// The call RETURNS ONLY WHEN IT FAILED - a machine that stops does not come back - so
		// what follows is the refusal path, and this process is the last thing running: if it
		// does not say so, nothing will.
		let mut client = system_power::Client::new(ChannelTransport { chan: self.boot.power });
		let stopped = if action == POWER_REBOOT { client.reboot() } else { client.power_off() };
		match stopped {
			Some(Ok(())) => debug_write(b"service_manager: the machine did not stop, and the power service reported no error\n"),
			Some(Err(_)) => debug_write(b"service_manager: the power service refused to stop the machine\n"),
			None => debug_write(b"service_manager: the power service did not answer; the machine is still running\n"),
		};
	}
}
