// THE CHANNELS THIS PROGRAM ANSWERS ON: the admin channels a service is started or stopped and the machine turned off
// over, the status views, the hardware watchdog's question and the restart settings.
//
// EACH TAKES ONE REQUEST AND IS LEFT AGAIN. A request whose work is not over yet - a stop, a stored change - is answered
// when it is, by whoever finishes it; the door stays open for the next one meanwhile, and a holder that has gone finds
// its answer nowhere.

use super::*;
use wire::Handles;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Door {
	// Stop, start, power: the shell's, PermissionManager's for `stop` and its like, ConsoleService's for every shell it
	// spawns.
	Admin,
	// The status of every service: the graph's, the BMC service's, the one PermissionManager holds for `lssvc`.
	Status,
	// The same, for one launch: minted when it is asked for by name, and gone with the program it was given to.
	Launch,
	// The watchdog service's question.
	Liveness,
	// The restart settings, for one operator's launch.
	Policy,
}

// HOW MANY LAUNCHES MAY HOLD ONE OF THE DOORS MINTED FOR THEM AT ONCE, of each kind. Every one is a place in the one wait
// set there is, and a program that is granted one in a loop must not be able to take them all.
const LAUNCHES: usize = 16;

// A development build's hook: `alive` goes unanswered, and nothing else changes - what the watchdog gate needs to see
// the machine reset by the hardware rather than by anything this supervisor does.
#[cfg(feature = "development")]
static LIVENESS_SILENT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
// AND THE SLEEP GATE'S: the next sleep's resume hangs once the drivers are back - the watchdog re-armed, `alive` still
// unanswered - so the hardware's expiry is what ends it.
#[cfg(feature = "development")]
pub(super) static SLEEP_HANG: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

// `alive`, answered with the sequence it asked about: an answer is the proof - the kernel schedules and delivers, and
// this supervisor's standing loop runs.
struct Liveness;

impl proto::system::supervisor_liveness::Service for Liveness {
	fn alive(&mut self, sequence: u64) -> Result<u64, Error> {
		Ok(sequence)
	}
}

impl Supervisor {
	// A FRESH DOOR FOR ONE LAUNCH, its place in the wait set taken before the far end is anybody's. None where every place
	// of its kind is taken, or the kernel had no room.
	pub(super) fn open_door(&mut self, door: Door) -> Option<u64> {
		if self.doors.iter().filter(|(kind, _)| *kind == door).count() >= LAUNCHES {
			return None;
		}
		let (near, far) = channel()?;
		self.doors.push((door, near));
		Some(far)
	}

	// Its holder has gone, or could not be given it.
	fn close_door(&mut self, channel: u64) {
		self.doors.retain(|(_, near)| *near != channel);
		self.settings.asker_gone(channel);
		self.retire(channel);
	}

	// ONE REQUEST off a door.
	pub(super) fn serve_door(&mut self, door: Door, channel: u64) {
		let (bytes, handles) = match take(channel) {
			Taken::Message { bytes, handles } => (bytes, handles),
			Taken::Nothing => return,
			Taken::Gone => {
				self.close_door(channel);
				return;
			}
		};
		// NOTHING ANY OF THESE TAKES CARRIES A HANDLE.
		io::close_all(&handles);
		match door {
			Door::Admin => self.serve_admin(channel, &bytes),
			Door::Policy => self.serve_policy(channel, bytes),
			Door::Status | Door::Launch => {
				let mut reply: Vec<u8> = alloc::vec![0u8; lifecycle::STATUS_REPLY_BYTES];
				let written = supervisor::dispatch(&mut lifecycle::StatsApi { supervisor: self }, &bytes, &mut Handles::new(), &mut reply, &mut Handles::new());
				match written {
					Some(written) => self.out.post(channel, &reply[..written], 0, clock().saturating_add(STATUS_TICKS)),
					// A LAUNCH WHOSE QUESTION HAS NO ANSWER is told so by its channel closing: it would wait for ever otherwise.
					None if door == Door::Launch => self.close_door(channel),
					None => {}
				}
			}
			Door::Liveness => {
				#[cfg(feature = "development")]
				if LIVENESS_SILENT.load(Ordering::Relaxed) {
					return;
				}
				let mut reply: [u8; 64] = [0u8; 64];
				if let Some(written) = proto::system::supervisor_liveness::dispatch(&mut Liveness, &bytes, &mut Handles::new(), &mut reply, &mut Handles::new()) {
					self.out.post(channel, &reply[..written], 0, clock().saturating_add(STATUS_TICKS));
				}
			}
		}
	}

	// Handle one admin request: the bare name of a service to stop, `+name` for one to start, or a power verb. The reserved
	// prefixes follow each other's shape: a real service name can never begin with one, so a verb needs no separate field
	// and an old client cannot stumble into it.
	pub(super) fn serve_admin(&mut self, admin: u64, name: &[u8]) {
		// AND THE REBOOT WITHOUT ITS NOTICE: `!reboot-without-notice` is the orderly reboot with the shutdown notice left
		// out, so a timer that survives the reset keeps what it was armed with - the BMC watchdog gate's case that can fail.
		let without_notice = cfg!(feature = "development") && name == b"!reboot-without-notice";
		// THE ORDERLY SEQUENCE (the shell's graceful `poweroff` / `reboot`), taken at once whatever is under way: a sleep's
		// transaction ends at its next step and the sequence runs once it has ended.
		if name == b"!poweroff" || name == b"!reboot" || (without_notice && !self.sleeper.running()) {
			let action: u64 = if name == b"!poweroff" { POWER_OFF } else { POWER_REBOOT };
			self.ask_power(action, without_notice, alloc::format!("the admin channel's {}", roles::text(name)));
			return;
		}
		// ANY OTHER REQUEST THAT WOULD START, STOP OR RESTART A SERVICE is refused while a sleep's transaction runs, as a
		// transaction already running.
		if self.sleeper.running() {
			self.reply(admin, b"SLEEPING");
			return;
		}
		#[cfg(feature = "development")]
		if self.serve_hook(admin, name) {
			return;
		}
		if let Some(wanted) = name.strip_prefix(b"+") {
			match index_of(wanted) {
				Some(target) => self.operator_start(target, admin),
				None => self.reply(admin, b"NOTSTARTED"),
			}
			return;
		}
		match index_of(name) {
			// STARTING AND WAITING ARE STOPPED TOO: what is asked is that it be down and stay down, and one between two
			// attempts would otherwise come up a moment after the answer that it was not running.
			Some(target) if matches!(self.set.rows[target].state, State::Ready | State::Starting | State::Waiting | State::Stopping) => self.begin_stop(target, admin),
			_ => self.reply(admin, b"NOTFOUND"),
		}
	}

	// THE GATES' HOOKS, in a development build alone. A shipping build does not have the verbs, and the names fall through
	// to the not-found answer.
	#[cfg(feature = "development")]
	fn serve_hook(&mut self, admin: u64, name: &[u8]) -> bool {
		// `alive` goes unanswered from here on and nothing else changes, so the timer's expiry is the hardware's doing.
		if name == b"!liveness-silence" {
			LIVENESS_SILENT.store(true, Ordering::Relaxed);
			debug_write(b"service_manager: supervisor-liveness answers stopped (development hook)\n");
			self.reply(admin, b"LIVENESS SILENT");
		} else if name == b"!sleep-hang" {
			SLEEP_HANG.store(true, Ordering::Relaxed);
			debug_write(b"service_manager: the next sleep's resume will hang after the drivers (development hook)\n");
			self.reply(admin, b"SLEEP HANG ARMED");
		} else if let Some(words) = name.strip_prefix(b"!drill ") {
			// `!drill <words>`: faults for what this program does next - see `faults`.
			self.add_drill(roles::text(words));
			self.reply(admin, b"DRILL");
		} else if let Some(wanted) = name.strip_prefix(b"!crash ") {
			// `!crash <service>` SIG_KILLs a running service's process, so the standing loop sees its control channel close
			// as it sees any crash.
			let target = if wanted == PROBE_NAME { Some(PROBE) } else { index_of(wanted) };
			match target.filter(|&target| self.set.ready(target)) {
				Some(target) => {
					signal(self.set.rows[target].task, SIG_KILL);
					self.reply(admin, b"CRASHED");
				}
				None => self.reply(admin, b"NOTFOUND"),
			}
		} else {
			return false;
		}
		true
	}
}

// How long a reply waits to be read: what asks these questions is waiting for the answer.
pub(super) const STATUS_TICKS: u64 = 5 * TICKS_PER_SECOND;
