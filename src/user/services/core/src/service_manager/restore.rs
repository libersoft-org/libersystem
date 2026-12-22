// `liber:process@1/hibernation-restore` - A RESTORE'S DOOR, served here on the connection this supervisor mints for the
// image component's `RESTORE` role at every start.
//
// `prepare-replacement`: every binding of the fresh boot stopped - DeviceManager's `stop-all`, the shutdown's teardown -
// and then answered, so the component replaces memory with devices quiet. Asked once the image is read, authenticated,
// held by the kernel and its header invalidated.
//
// `boot-continues`: no image is restored, and the boot goes on. What waited for the verdict is let go: LogService's
// journal on the system volume, ConfigService, everything that writes.
//
// THE BRING-UP WAITS FOR THE VERDICT TOO. Until it only what the image component needs starts - its dependencies and
// theirs: nothing the boot would start after it runs in a machine whose memory is about to be replaced, and none of it
// can write to the held volume and stall behind it.
//
// THE WRITERS ARE LET GO ONCE, AND ONLY WHERE THE IMAGE CAN NO LONGER BE RESTORED: a volume written after an image of the
// machine that had it mounted was taken is destroyed by that image coming back. So this program asks StorageService
// itself to give the hold up - which strikes the image out first, if it is still there - and goes on when that is
// answered, whoever said the boot continues. Where no verdict comes - the component gave none in time, or can no longer
// be started - it is ended first and confirmed gone, and the kernel told to drop what it had read. AND WHERE ANY OF THAT
// CANNOT BE HAD, NOTHING THAT WRITES IS STARTED: a boot that says it has failed can be repeated, and a volume cannot.
//
// UNLESS EVERY BINDING WAS STOPPED FOR A REPLACEMENT THAT DID NOT HAPPEN. Then the boot cannot go on - its disks were among
// them - and the image's header was invalidated before the stop was asked: whatever ends the wait - `boot-continues`
// after a refusal, no verdict in time, the component gone - the machine restarts through SystemManager's service and the
// next boot is a fresh one.

use super::*;
use io::Exchange;
use proto::system::{device_sleep, hibernation_area, hibernation_restore};

const MAX_RESTORE_CLIENTS: usize = 2;
static RESTORE_CLIENTS: [AtomicU64; MAX_RESTORE_CLIENTS] = [const { AtomicU64::new(0) }; MAX_RESTORE_CLIENTS];

// HOW LONG DEVICEMANAGER'S TEARDOWN MAY TAKE before the restore goes on without its answer. Ten minutes: the teardown
// forces every driver that does not answer its stop in time, one after another, and on an emulated port that is every
// driver - past the one minute this once was, after which the answer arrived on a door nobody read any more. The image
// component waits this long and one call more (`hibernation_service`'s `STOP_TICKS`).
const STOP_TICKS: u64 = 10 * 60 * TICKS_PER_SECOND;
// HOW LONG THE VERDICT IS WAITED FOR: the TPM's own minute, and an image as large as memory read, authenticated and
// decrypted - which on an emulated aarch64 or riscv64 machine took past the fifteen minutes this once was. An hour: the
// wait ends at the verdict, so only a component that never gives one is held this long.
const VERDICT_TICKS: u64 = 60 * 60 * TICKS_PER_SECOND;
// How long StorageService has to strike the image out and let the writes go.
const RELEASE_TICKS: u64 = 60 * TICKS_PER_SECOND;
// How long the wait goes on before it is said.
const SAID_TICKS: u64 = 2 * TICKS_PER_SECOND;

// THE SERVICES STARTED BEFORE THE VERDICT: the image component and every service it depends on, directly or not. All of
// them where no image component is in the manifest.
pub(super) fn before_verdict() -> [bool; N] {
	let Some(root) = index_of(b"hibernation_service") else { return [true; N] };
	let mut closure = [false; N];
	let mut stack: Vec<usize> = alloc::vec![root];
	while let Some(at) = stack.pop() {
		if closure[at] {
			continue;
		}
		closure[at] = true;
		stack.extend(MANIFEST[at].deps.iter().filter_map(|dep| index_of(dep)));
	}
	closure
}

// A FRESH CONNECTION, narrowed to a client role's ceiling where it is handed over. None when the table is full.
pub(super) fn mint() -> Option<u64> {
	let slot = RESTORE_CLIENTS.iter().find(|slot| slot.load(Ordering::Relaxed) == 0)?;
	let (near, far): (u64, u64) = channel()?;
	slot.store(near, Ordering::Relaxed);
	Some(far)
}

// The near ends of every connection.
pub(super) fn clients() -> impl Iterator<Item = u64> {
	RESTORE_CLIENTS.iter().map(|slot| slot.load(Ordering::Relaxed)).filter(|&near| near != 0)
}

// How the wait for the verdict is being ended, where it is not the component's own word that ends it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
	Waiting,
	// The component is being ended, and nothing goes on before it has.
	Killing,
	// The writes could not be let go safely. For the rest of this boot.
	Barred,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
	// Every binding stopped, for a replacement.
	StopAll,
	// The hold on the system volume's writes given up.
	Release,
}

// One question out, and the request it was made for: the component's, on its door, or nobody's.
struct Question {
	purpose: Purpose,
	exchange: Exchange,
	door: u64,
	request: Vec<u8>,
}

pub(super) struct Restore {
	// When the component first came up, and whether the wait was said.
	since: u64,
	said: bool,
	// Whether DeviceManager was asked to stop every binding for a replacement at this boot.
	stopped: bool,
	asked: Option<Question>,
	ending: Ending,
	// LOGSERVICE'S JOURNAL, owed until the verdict: a flush that waited on held writes would stall LogService and every
	// program that logs through it. Zero when none is owed.
	journal: u64,
}

impl Restore {
	pub(super) const fn new() -> Restore {
		Restore { since: 0, said: false, stopped: false, asked: None, ending: Ending::Waiting, journal: 0 }
	}

	// The image component is up.
	pub(super) fn started(&mut self, now: u64) {
		if self.since == 0 {
			self.since = now;
		}
	}

	pub(super) fn is_barred(&self) -> bool {
		self.ending == Ending::Barred
	}

	pub(super) fn keep_journal(&mut self, client: u64) {
		io::close_all(&[core::mem::replace(&mut self.journal, client)]);
	}

	// The channel StorageService's answer comes on: DeviceManager's comes on its control channel, which is read there.
	pub(super) fn watched(&self) -> impl Iterator<Item = u64> + '_ {
		self.asked.iter().filter(|question| question.purpose == Purpose::Release).map(|question| question.exchange.channel())
	}

	pub(super) fn wake_at(&self, now: u64) -> u64 {
		let asked = self.asked.as_ref().map_or(0, |question| question.exchange.wake_at(now));
		if self.since == 0 || self.ending != Ending::Waiting {
			return asked;
		}
		sooner(asked, self.since.saturating_add(if self.said { VERDICT_TICKS } else { SAID_TICKS }))
	}
}

// The answer to one request, whatever it asked.
struct Api {
	answer: Result<(), Error>,
}

impl hibernation_restore::Service for Api {
	fn prepare_replacement(&mut self) -> Result<(), Error> {
		self.answer.clone()
	}

	fn boot_continues(&mut self) -> Result<(), Error> {
		self.answer.clone()
	}
}

impl Supervisor {
	fn answer_restore(&mut self, door: u64, request: &[u8], answer: Result<(), Error>) {
		let mut reply = [0u8; 64];
		if let Some(written) = hibernation_restore::dispatch(&mut Api { answer }, request, &mut wire::Handles::new(), &mut reply, &mut wire::Handles::new()) {
			self.out.post(door, &reply[..written], 0, 0);
		}
	}

	// ONE REQUEST on the component's door. A closed connection is retired.
	pub(super) fn serve_restore(&mut self, near: u64) {
		let request = match take(near) {
			Taken::Message { bytes, handles } => {
				io::close_all(&handles);
				bytes
			}
			Taken::Nothing => return,
			Taken::Gone => {
				for slot in RESTORE_CLIENTS.iter() {
					if slot.load(Ordering::Relaxed) == near {
						slot.store(0, Ordering::Relaxed);
					}
				}
				if let Some(question) = self.restore.asked.as_mut().filter(|question| question.door == near) {
					question.door = 0;
				}
				self.retire(near);
				return;
			}
		};
		// NO IMAGE IS RESTORED INTO A BOOT THAT HAS GONE ON, by this instance or by one that replaced it.
		let waits = self.verdict_owed && self.restore.ending == Ending::Waiting;
		match request.first_chunk().map(|op| u16::from_le_bytes(*op)) {
			_ if self.restore.asked.is_some() => self.answer_restore(near, &request, Err(Error::Again)),
			Some(hibernation_restore::OP_PREPARE_REPLACEMENT) if waits => {
				let Some((_, manager)) = self.set.at(b"device_manager") else {
					print(b"ServiceManager: restore: DeviceManager does not run - memory is replaced with nothing to stop\n");
					self.answer_restore(near, &request, Ok(()));
					return;
				};
				print(b"ServiceManager: restore: every binding of this boot is stopped before memory is replaced\n");
				self.restore.stopped = true;
				let (bytes, _) = io::request_of(|script| device_sleep::Client::new(script).stop_all());
				let exchange = Exchange::new(manager, bytes, self.sleeper.correlation(), clock().saturating_add(STOP_TICKS));
				self.restore.asked = Some(Question { purpose: Purpose::StopAll, exchange, door: near, request });
			}
			Some(hibernation_restore::OP_PREPARE_REPLACEMENT) => self.answer_restore(near, &request, Err(Error::Denied)),
			Some(hibernation_restore::OP_BOOT_CONTINUES) if waits && !self.restore.stopped => self.ask_release(near, request),
			// AFTER THE BINDINGS WERE STOPPED the boot does not go on: answered, and the machine restarts.
			Some(hibernation_restore::OP_BOOT_CONTINUES) if waits => {
				self.answer_restore(near, &request, Ok(()));
				self.restart_fresh();
			}
			_ => self.answer_restore(near, &request, Ok(())),
		}
	}

	// ASK STORAGESERVICE TO GIVE THE HOLD UP. Where it does not run it holds nothing - and neither does the one that serves a
	// copy in memory: there is no image beside a copy, and that instance does not take the connection this would be asked on.
	fn ask_release(&mut self, door: u64, request: Vec<u8>) {
		let holds = self.set.at(b"storage_service").is_some() && !self.boot.in_memory;
		let root = if holds { self.kept.end_of(b"storage_service", b"HIBERNATION") } else { 0 };
		if root == 0 {
			self.answer_restore(door, &request, Ok(()));
			self.verdict_given();
			return;
		}
		let (bytes, _) = io::request_of(|script| hibernation_area::Client::new(script).verdict(&false));
		let exchange = Exchange::new(root, bytes, self.sleeper.correlation(), clock().saturating_add(RELEASE_TICKS));
		self.restore.asked = Some(Question { purpose: Purpose::Release, exchange, door, request });
	}

	// THE BOOT GOES ON: what waited for that is let go, once.
	fn verdict_given(&mut self) {
		if self.restore.ending == Ending::Waiting {
			print(b"ServiceManager: restore: no image is restored - the boot goes on\n");
		} else {
			print(b"ServiceManager: restore: the image is given up and cannot be restored any more - the boot goes on\n");
		}
		self.restore.ending = Ending::Waiting;
		self.verdict_owed = false;
		self.mark(b"restore", "verdict");
		self.release_journal();
	}

	fn bar(&mut self, why: &str) {
		self.restore.ending = Ending::Barred;
		print(alloc::format!("ServiceManager: restore: {why} - this boot has FAILED: nothing that writes the system volume is started, since the image could still replace it\n").as_bytes());
	}

	// DeviceManager's answer on its control channel, if it is one to a `stop-all`. Whether it was.
	pub(super) fn restore_stopped(&mut self, channel: u64, bytes: &[u8]) -> bool {
		let Some(question) = self.restore.asked.take_if(|question| question.purpose == Purpose::StopAll && question.exchange.channel() == channel && question.exchange.is_answered_by(bytes)) else { return false };
		let answer = match question.exchange.read(bytes, |script| device_sleep::Client::new(script).stop_all()) {
			Some(Ok(left)) => {
				if !left.is_empty() {
					print(alloc::format!("ServiceManager: restore: still bound after the teardown: {}\n", left.join(", ")).as_bytes());
				}
				Ok(())
			}
			Some(Err(error)) => Err(error),
			None => Err(Error::TimedOut),
		};
		self.answer_restore(question.door, &question.request, answer);
		true
	}

	// StorageService has gone, and the hold it kept with it: nothing it held was written.
	pub(super) fn restore_volume_lost(&mut self) {
		if let Some(question) = self.restore.asked.take_if(|question| question.purpose == Purpose::Release) {
			self.answer_restore(question.door, &question.request, Ok(()));
			self.verdict_given();
		}
	}

	// THE COMPONENT HAS GONE. Its replacement is started like any other's and gives the verdict it did not - unless the
	// bindings are stopped already.
	pub(super) fn restore_lost(&mut self) {
		if self.verdict_owed && self.restore.stopped {
			self.restart_fresh();
		}
	}

	// ---- the wait, and its end ------------------------------------------------------

	pub(super) fn drive_restore(&mut self, now: u64) -> bool {
		if let Some(mut question) = self.restore.asked.take() {
			let going = question.exchange.drive(now);
			let answer = if question.purpose == Purpose::Release { self.read_release(&question) } else { None };
			if answer.is_none() && going {
				self.restore.asked = Some(question);
				return false;
			}
			match question.purpose {
				Purpose::StopAll => self.answer_restore(question.door, &question.request, Err(Error::TimedOut)),
				Purpose::Release => {
					let released = answer.unwrap_or(Err(Error::TimedOut));
					self.answer_restore(question.door, &question.request, released.clone());
					match released {
						Ok(()) => self.verdict_given(),
						Err(error) => self.bar(&alloc::format!("StorageService did not let the held writes go ({error:?})")),
					}
				}
			}
			return true;
		}
		if !self.verdict_owed || self.shutting_down {
			return false;
		}
		let Some(component) = index_of(b"hibernation_service") else { return false };
		match self.restore.ending {
			Ending::Barred => false,
			Ending::Waiting => {
				let up = self.set.ready(component);
				let since = self.restore.since;
				if up && clients().next().is_none() {
					self.give_up(component, "the image component holds no door, so no verdict is waited for");
				} else if since != 0 && now >= since.saturating_add(VERDICT_TICKS) {
					self.give_up(component, "the image component gave no verdict in time");
				} else if !up && !self.may_still_come_up() {
					self.give_up(component, "the image component cannot be started");
				} else {
					if since != 0 && !self.restore.said && now >= since.saturating_add(SAID_TICKS) {
						self.restore.said = true;
						print(b"ServiceManager: restore: the boot waits for the image component's verdict on the image found at mount\n");
					}
					return false;
				}
				true
			}
			Ending::Killing => {
				if self.set.rows[component].reap.is_some() {
					return false;
				}
				// WHAT IT HAD READ INTO THE KERNEL is dropped: with the component gone nobody else could replace memory with it,
				// and nothing that comes later is to find it there.
				let dropped = if self.boot.hibernation == 0 { 0 } else { restore_commit(self.boot.hibernation, true) };
				if dropped < 0 {
					self.bar(&alloc::format!("the kernel did not drop the image it holds ({dropped})"));
				} else {
					self.ask_release(0, Vec::new());
				}
				true
			}
		}
	}

	// StorageService's answer, if it has come.
	fn read_release(&mut self, question: &Question) -> Option<Result<(), Error>> {
		loop {
			match take(question.exchange.channel()) {
				Taken::Message { bytes, handles } => {
					io::close_all(&handles);
					// ANOTHER'S LATE ANSWER, on a root the component's own requests travelled on.
					if question.exchange.is_answered_by(&bytes) {
						return Some(question.exchange.read(&bytes, |script| hibernation_area::Client::new(script).verdict(&false)).unwrap_or(Err(Error::Corrupt)));
					}
				}
				Taken::Nothing => return None,
				Taken::Gone => return Some(Err(Error::Closed)),
			}
		}
	}

	// Whether anything is under way, or left to try, among what the component needs - itself among them.
	fn may_still_come_up(&self) -> bool {
		self.first_starts_held() || (0..N).filter(|&idx| self.before_verdict[idx]).any(|idx| self.set.rows[idx].attempt.is_some() || (self.set.rows[idx].state == State::Waiting && self.set.rows[idx].retry) || (self.may_start_now(idx, State::Absent) && self.has_its_dependencies(idx)))
	}

	// NO VERDICT IS COMING. The component is ended first: one that is only slow could still ask for memory to be replaced.
	fn give_up(&mut self, component: usize, why: &str) {
		print(alloc::format!("ServiceManager: restore: {why}\n").as_bytes());
		if self.restore.stopped {
			self.restart_fresh();
			return;
		}
		self.restore.ending = Ending::Killing;
		// WHAT NEVER STARTED STAYS AS IT IS: an operator who brings up what it waited for brings it up too, and it finds no
		// image then.
		let (from, epoch) = (self.set.rows[component].state, self.set.rows[component].epoch);
		if from == State::Absent {
			return;
		}
		self.cancel_start(component);
		let row = &mut self.set.rows[component];
		row.retry = false;
		row.state = State::Failed;
		row.failure = Failure::Stopped;
		row.reason = String::from(why);
		self.lifecycle.record(component, from, State::Failed, epoch, Reason::StopRequested);
		if from == State::Ready {
			let abandoned = self.withdraw(component);
			self.reap(component, abandoned);
		}
	}

	// A BOOT WHOSE BINDINGS WERE STOPPED FOR A REPLACEMENT THAT DID NOT HAPPEN - see the head of this file. The call returns
	// only when the machine did not restart.
	fn restart_fresh(&mut self) {
		if self.restore.ending == Ending::Barred {
			return;
		}
		print(b"ServiceManager: restore: every binding was stopped for a replacement that did not happen - the machine restarts, and boots fresh\n");
		match system_power::Client::new(ChannelTransport { chan: self.boot.power }).reboot() {
			Some(Ok(())) => print(b"ServiceManager: restore: the machine did not restart, and the power service reported no error\n"),
			Some(Err(_)) => print(b"ServiceManager: restore: the power service refused to restart the machine\n"),
			None => print(b"ServiceManager: restore: the power service did not answer; the machine is still running\n"),
		}
		self.bar("the machine did not restart");
	}

	// LOGSERVICE'S JOURNAL HANDED OVER, if it is owed and may be.
	pub(super) fn release_journal(&mut self) {
		let Some((_, channel)) = self.set.at(b"log_service").filter(|_| !self.verdict_owed && self.restore.journal != 0) else { return };
		let journal = core::mem::take(&mut self.restore.journal);
		self.out.post(channel, b"STORAGE", journal, 0);
		self.mark(b"journal", "handed over");
	}
}
