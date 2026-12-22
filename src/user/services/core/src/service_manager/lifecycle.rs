// WHAT IS KNOWN OF EVERY SERVICE, as others are shown it; and the orderly shutdown's teardown of them all.

use super::*;
use io::Exchange;
use proto::system::{ShutdownAction, shutdown_notice};
use stop::KILL_DRAIN_TICKS;

// Whether `dependent` declares `on` among its dependencies.
pub(super) fn depends(dependent: usize, on: usize) -> bool {
	MANIFEST[dependent].deps.iter().any(|dep| index_of(dep) == Some(on))
}

// Whether service `idx` depends on any service in the teardown scope.
pub(super) fn depends_on_scoped(idx: usize, scope: &[bool; N]) -> bool {
	service_logic::service_lifecycle::depends_on_any(idx, N, |node| scope[node], depends)
}

// ---- the orderly shutdown ----------------------------------------------------------

// WHAT DIES WITH THE MACHINE rather than before it: the shell - the issuing terminal, which holds no supervised
// Process here - and the ConsoleService that hosts it. Killing the console host ends the shell's attachment to the
// kernel console, and the kernel's console loop takes a shell that attached and went away for the operator typing
// `exit`: it halts. So a teardown that killed ConsoleService stopped the machine THERE - the rest of the services
// never stopped and the power request was never made; the orderly `reboot` left a halted guest.
fn dies_with_the_machine(node: usize) -> bool {
	Some(node) == index_of(b"shell") || Some(node) == index_of(b"console_service")
}

fn is_torn_down(set: &Set, node: usize) -> bool {
	set.ready(node) && !dies_with_the_machine(node)
}

// The reverse-dependency teardown order for a graceful shutdown: every currently running service but the two that die with
// the machine, ordered so a dependent always precedes every dependency it declares.
pub(super) fn shutdown_order(set: &Set) -> Vec<usize> {
	service_logic::service_lifecycle::reverse_dependency_order(N, |node| is_torn_down(set, node), depends).unwrap_or_default()
}

// Verify the selftest shutdown ordering: every running non-shell service is present, and each dependent appears before
// every dependency that is also in the order.
pub(super) fn verify_shutdown_order(order: &[usize], set: &Set) -> bool {
	service_logic::service_lifecycle::verify_reverse_dependency_order(order, N, |node| is_torn_down(set, node), depends)
}

// HOW LONG THE ORDERLY SEQUENCE WAITS FOR LOGSERVICE TO TAKE ONE "stopped" RECORD: half a second. A record it does not
// take in that time is not worth a sequence the forced power-off deadline ends half done.
const SHUTDOWN_LOG_TICKS: u64 = TICKS_PER_SECOND / 2;

// DEVICEMANAGER'S BOUND FOR STOPPING ITS DRIVERS: its own `stop_all` spends at most one heartbeat deadline and one
// teardown allowance over every binding, three seconds; this is that and two seconds for the answer to come back.
const DEVICE_MANAGER_STOP_TICKS: u64 = 5 * TICKS_PER_SECOND;

// DEVICEMANAGER IS ASKED TO STOP, AND KILLED ONLY AFTER IT ANSWERED OR ITS BOUND PASSED. Asked, it stops every driver in
// reverse dependency order - each told `STOP`, its device quiesced, its claim given back once it exited - and answers.
// KILLED FIRST, as every other service is, it took every claim with it at once while its drivers still ran: the kernel
// revoked their registers under them and each faulted on its next write - its device never reset, in an orderly
// power-off. True once it answered or ended; false past the bound, or when it could not be asked.
fn stop_device_manager(control: u64) -> bool {
	if !try_send(control, b"STOP", 0) {
		return false;
	}
	let deadline: u64 = clock().saturating_add(DEVICE_MANAGER_STOP_TICKS);
	loop {
		match take(control) {
			Taken::Message { bytes, handles } => {
				io::close_all(&handles);
				// ITS ANSWER, and nothing else it may have queued before the request.
				if bytes.starts_with(b"DeviceManager: stopped") {
					return true;
				}
			}
			Taken::Gone => return true,
			Taken::Nothing => {
				if clock() >= deadline {
					return false;
				}
				wait(control, deadline);
			}
		}
	}
}

impl Supervisor {
	// Tear the whole service tree down for a graceful power-off. LogService flushes first; every service whose row declares
	// the shutdown notice is told next, under one bound; every other service then stops in reverse-dependency order -
	// DeviceManager asked to stop its drivers before it is killed (`stop_device_manager`). The issuing shell and the console
	// that hosts it are excluded from the order and die with the machine. `notice_ticks` is the notice's bound; `None`
	// leaves the notice out, which only a development hook asks for.
	//
	// THE ONE STRETCH THAT WAITS, and nothing is waiting for this program while it does: no service is started or answered
	// any more, and the machine is off at the end of it.
	pub(super) fn shutdown_all(&mut self, action: ShutdownAction, notice_ticks: Option<u64>) {
		if let Some((_, log)) = self.set.at(b"log_service") {
			let _ = try_send(log, b"FLUSH", 0);
		}
		if let Some(ticks) = notice_ticks {
			self.notify_shutdown(action, ticks);
		}
		for idx in shutdown_order(&self.set) {
			let name = MANIFEST[idx].name;
			let (channel, task) = (self.set.rows[idx].channel, self.set.rows[idx].task);
			if name == b"device_manager" && !stop_device_manager(channel) {
				console_report(name, b"did not stop its drivers within its bound - it is killed with them running");
			}
			// ITS PROCESS SAYS WHEN IT HAS ENDED; its channel only says that nobody holds the other end.
			signal(task, SIG_KILL);
			let until = clock().saturating_add(KILL_DRAIN_TICKS);
			while !poll_ready(task) && clock() < until {
				wait(task, until);
			}
			if !poll_ready(task) {
				console_report(name, b"did not end within its bound after SIG_KILL - it is left behind");
			}
			if name == b"log_service" {
				let connection = self.journal.lost();
				self.retire(connection);
			}
			self.retire(channel);
			let row = &mut self.set.rows[idx];
			row.channel = 0;
			row.state = State::Stopped;
			row.failure = Failure::Stopped;
			self.record_within(name, b"stopped", SHUTDOWN_LOG_TICKS);
			console_report(name, b"stopped");
		}
	}

	// THE ORDERLY SHUTDOWN NOTICE: `prepare(action)` of `shutdown-notice`, sent at once to every running service whose row
	// declares the notice - on the control channel held for it, the one LogService's `FLUSH` travels on - and the answers
	// waited for under ONE bound, `notice_ticks`. A service that has not answered by then is killed with the rest; a
	// message on a control channel that is not the answer is not served while the sequence runs.
	//
	// Only this orderly sequence tells anybody: the immediate power paths - the Power key, Ctrl+Alt+Delete, a power button
	// pressed while no power-state policy follows it - reach SystemManager's `system-power` directly and stay notice-free by
	// design. A power button the policy follows takes this sequence.
	fn notify_shutdown(&mut self, action: ShutdownAction, notice_ticks: u64) {
		let deadline: u64 = clock().saturating_add(notice_ticks);
		let mut waiting: Vec<(usize, Exchange)> = Vec::new();
		for idx in (0..N).filter(|&idx| MANIFEST[idx].notices & NOTICE_SHUTDOWN != 0 && self.set.ready(idx)) {
			let (bytes, _) = io::request_of(|script| shutdown_notice::Client::new(script).prepare(&action));
			waiting.push((idx, Exchange::new(self.set.rows[idx].channel, bytes, self.sleeper.correlation(), deadline)));
		}
		loop {
			let now = clock();
			waiting.retain_mut(|(idx, exchange)| {
				let going = exchange.drive(now);
				loop {
					match take(exchange.channel()) {
						Taken::Message { bytes, handles } => {
							io::close_all(&handles);
							if exchange.is_answered_by(&bytes) {
								let taken = matches!(exchange.read(&bytes, |script| shutdown_notice::Client::new(script).prepare(&action)), Some(Ok(_)));
								console_report(MANIFEST[*idx].name, if taken { b"answered the shutdown notice" } else { b"refused the shutdown notice" });
								return false;
							}
						}
						Taken::Gone => return false,
						Taken::Nothing => break,
					}
				}
				if !going {
					console_report(MANIFEST[*idx].name, b"did not answer the shutdown notice within its bound");
				}
				going
			});
			if waiting.is_empty() {
				return;
			}
			let handles: Vec<u64> = waiting.iter().map(|(_, exchange)| exchange.channel()).collect();
			let wake = waiting.iter().fold(deadline, |wake, (_, exchange)| wake.min(exchange.wake_at(now)));
			wait_any(&handles, wake);
		}
	}
}

// ---- the status --------------------------------------------------------------------

// The status answer's bound: every row with room to spare, and far inside a message's.
pub(super) const STATUS_REPLY_BYTES: usize = 32 * 1024;

// The name a reader sees. `starting` and `stopping` are words for states that always existed and once had no name: a
// process that had been launched and had not reported in was called `running`, which is the one thing it certainly was
// not. AND `waiting` IS NOT `failed`: one is started again by itself and the other by nobody.
fn state_name(state: State) -> &'static str {
	match state {
		State::Absent => "pending",
		State::Starting => "starting",
		State::Ready => "running",
		State::Waiting => "waiting",
		State::Stopping => "stopping",
		State::Stopped => "stopped",
		State::Failed => "failed",
	}
}

// What the supervisor WANTS, as one word.
fn desired_name(desired: Desired) -> &'static str {
	match desired {
		Desired::Running => "running",
		Desired::Stopped => "stopped",
	}
}

// Why the last transition happened. A restart count says how often; this says what for.
fn reason_name(reason: Reason) -> &'static str {
	match reason {
		Reason::Started => "started",
		Reason::ReportedReady => "reported ready",
		Reason::BootstrapRefused => "bootstrap refused",
		Reason::NoReport => "no report",
		Reason::Faulted => "faulted",
		Reason::StopRequested => "stop requested",
		Reason::BudgetSpent => "restart budget spent",
	}
}

pub(super) struct StatsApi<'a> {
	pub supervisor: &'a Supervisor,
}

impl StatsApi<'_> {
	fn row(&self, idx: usize, now: u64) -> SupervisorStat {
		let supervisor = self.supervisor;
		let row = &supervisor.set.rows[idx];
		let policy = supervisor.policy_of(idx);
		let latest = supervisor.lifecycle.latest(idx);
		SupervisorStat {
			name: String::from(roles::text(name_of(idx))),
			state: String::from(state_name(row.state)),
			// THE PROBE IS NO MANAGED DEPLOYMENT: it has no declared desired state, and none is made up for it.
			desired: if idx == PROBE { String::new() } else { String::from(desired_name(row.desired)) },
			// THE INSTANCE THIS ROW IS ABOUT. A running service answers with its own process. A failed or stopped one has no
			// process left, and answering 0 there threw away the identity of the instance the last transition was about - which is
			// the instance somebody reading a failure is asking after.
			epoch: if row.state == State::Ready { row.epoch } else { latest.map_or(0, |transition| transition.epoch) },
			last_reason: latest.map_or_else(String::new, |transition| String::from(reason_name(transition.reason))),
			restarts: row.restarts,
			watchdog_trips: row.trips,
			last_failure: if row.reason.is_empty() { String::from(row.failure.text()) } else { row.reason.clone() },
			policy: policy.text(),
			spent: row.streak.spent(&policy, now),
			due_ms: (row.state == State::Waiting && row.retry).then(|| row.streak.due(&policy).saturating_sub(now).saturating_mul(1000) / TICKS_PER_SECOND),
		}
	}
}

// A row for something that is not one of this program's services: nothing is known of it but its name and what is said.
fn plain(name: &str, state: &str, failure: String) -> SupervisorStat {
	SupervisorStat { name: String::from(name), state: String::from(state), desired: String::new(), epoch: 0, last_reason: String::new(), restarts: 0, watchdog_trips: 0, last_failure: failure, policy: String::new(), spent: 0, due_ms: None }
}

impl supervisor::Service for StatsApi<'_> {
	fn status(&mut self) -> Result<Vec<SupervisorStat>, Error> {
		let now = clock();
		let mut out: Vec<SupervisorStat> = (0..ALL).map(|idx| self.row(idx, now)).collect();
		// ONE ROW FOR EVERY DRIVER OF THE MANIFEST, not from a literal here: it was a list of six written in Rust, and two
		// drivers in the image were missing from it, which nothing could detect because the list and the image had no common
		// source.
		for name in DRIVER_NAMES {
			out.push(plain(roles::text(name), if self.supervisor.facts.of(name) { "running" } else { "pending" }, String::new()));
		}
		// THE LAST SLEEP, WHEN IT FAILED: a row of its own, which the system graph shows as a failed node naming the step
		// and the driver or service that refused or failed it - the third place a failed sleep is told, beside the log and
		// `sleepctl last`. A refused `SUSPEND` leaves its binding online with no failure of its own, so without this the
		// graph showed nothing at all.
		if let Some(failure) = self.supervisor.sleeper.failure() {
			out.push(plain("sleep", "failed", failure));
		}
		Ok(out)
	}
}
