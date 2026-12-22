// ONE START OF ONE SERVICE, from its launch to the last message it owes: a first start, a retry, a replacement after a
// crash and one an operator asked for are the same steps in the same order.
//
// NOTHING IS PUBLISHED BEFORE ALL OF IT IS DONE. The serve roots made along the way, the doors this program will answer
// on and the disks DeviceManager reports stay with the attempt until its follow-ups are in, and an attempt that ends any
// other way closes every one of them: a dependent started against a service that has said half of what it owes finds the
// other half missing for the rest of the boot.
//
// ONE DEADLINE, SET WHEN IT BEGINS. A message that arrives, a step that completes and a later phase move it no further:
// a service that sends one more byte at every bound would otherwise hold a boot for ever.

use super::*;
use alloc::collections::VecDeque;
use io::{Taken, take};
use proto::system::process;
use roles::{Ask, Fill, Made, Message, Near, Reads, connection_of, seal_grant, text};
use service_logic::request_line::{Ended, Ticket};
use service_logic::start_failure::{Class, Report, StartFailure, class_of, read_report, refusal_of};

#[cfg(feature = "development")]
#[path = "faults.rs"]
pub(super) mod faults;

// HOW LONG A START MAY TAKE, in ticks on the machine the boot window was written for. Long enough for DeviceManager to
// bind a boot disk whose driver misses its first deadline, and short enough to leave the window room for a second start.
const START_TICKS: u64 = 1_500;

// Why this start is made.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Why {
	// The first this boot, which no policy counts.
	First,
	// One the policy counts, after a start that failed or a service that ended.
	Retry,
	// An operator's, whose admin channel is answered once.
	Operator(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
	// A private ProcessService client, for this launch alone: the tokens of a client that disconnects are abandoned.
	Launcher,
	// The program loaded and held stopped, its task known here.
	Prepare,
	// And let run.
	Release,
	Roles,
	Report,
	FollowUps,
}

pub(super) struct Attempt {
	pub why: Why,
	pub deadline: u64,
	step: Step,
	// This program's end of the service's bootstrap channel, and the service's while it is still held here.
	near: u64,
	far: u64,
	launcher: u64,
	task: u64,
	koid: u64,
	domain: u64,
	// Whether the program may be running: it was started, or it was asked to be and nobody said it was not.
	running: bool,
	slot: usize,
	messages: VecDeque<Message>,
	asks: VecDeque<Ask>,
	ticket: Option<Ticket>,
	// What the start made and nobody else has yet: the serve roots by slot, the doors, a connection a grant is asked on.
	roots: Vec<(usize, u64)>,
	nears: Vec<(Near, u64)>,
	seal: u64,
	inbox: VecDeque<(Vec<u8>, Vec<u64>)>,
	gone: bool,
	report: Vec<u8>,
	formats: Vec<u8>,
	disks: Disks,
	// How many messages follow the report, once that is known.
	owed: Option<usize>,
	// How many probe connections StorageService was given, and so how many disks it says something about.
	probed: usize,
	// THE GATES' FAULT FOR THIS START, whether its signal has been sent, and how many messages after the report were taken.
	#[cfg(feature = "development")]
	fault: Option<faults::How>,
	#[cfg(feature = "development")]
	struck: bool,
	#[cfg(feature = "development")]
	followed: usize,
}

// DeviceManager's disks, as they arrive.
#[derive(Default)]
struct Disks {
	published: usize,
	blocks: Vec<u64>,
	probes: Vec<u64>,
}

// The end of an attempt that did not succeed.
pub(super) struct Abandoned {
	pub task: u64,
	pub domain: u64,
	pub running: bool,
}

fn program_of(idx: usize) -> &'static [u8] {
	if idx == PROBE { PROBE_NAME } else { MANIFEST[idx].program }
}

fn is_pinned(idx: usize) -> bool {
	idx == PROBE || MANIFEST[idx].pinned
}

fn roles_of(idx: usize) -> &'static [Role] {
	if idx == PROBE { &[] } else { ROLES[idx] }
}

// WHAT A SERVICE SENDS AFTER ITS REPORT, by service: the proofs PermissionManager and ResourceManager run at every start.
// The kernel's own scenarios read what is in them; here they are the end of a start that is not over before them.
fn proofs(name: &[u8]) -> usize {
	match name {
		// The probe, `date` and the request's, a proof and a summary each; `cat`'s output; `ip`'s and its summary.
		b"permission_manager" => 9,
		b"resource_manager" => 1,
		_ => 0,
	}
}

// THE TWO SERVICES WHOSE FOOTPRINT IS STATED IN FULL, and the numbers that state it.
//
// Every other service runs in the supervisor's own Domain, which is the shape this system has and
// not an oversight: a Domain per service is a resource boundary somebody has to size, and sizing one
// without a measurement produces a number that is either meaningless or a boot that fails under
// load. These two are sized because the milestone sizes them, and because what they hold makes the
// boundary worth the cost - one parses a stranger's radio packets and the other holds every link key
// on the machine.
//
// MEASURED OR NOT, THEY ARE FINITE. The values are the milestone's own initial figures; if a boot
// shows them to be wrong the answer is to measure and change the number, never to widen it to no
// limit - a service running outside its stated footprint is one nothing would notice was outside it.
fn service_limits(name: &[u8]) -> Option<proto::system::ResourceLimits> {
	const MB: u64 = 1024 * 1024;
	match name {
		// DERIVED FROM THE STACK'S OWN BOUNDS: the IPC figure grew to 4 MB for the standing queues the profiles add.
		b"bluetooth_service" => {
			use service_logic::bt_bounds;
			Some(proto::system::ResourceLimits { memory: bt_bounds::DOMAIN_MEMORY as u64, handles: bt_bounds::DOMAIN_HANDLES as u64, threads: bt_bounds::DOMAIN_THREADS as u64, ipc_queue: bt_bounds::DOMAIN_IPC_QUEUES as u64, stack: bt_bounds::DOMAIN_STACK as u64, dma: 0 })
		}
		b"bluetooth_bond_store" => Some(proto::system::ResourceLimits { memory: 16 * MB, handles: 64, threads: 2, ipc_queue: 256 * 1024, stack: MB, dma: 0 }),
		_ => None,
	}
}

// A program under its limits where it has them. THERE IS NO FALLBACK TO AN ORDINARY LAUNCH: a service that came up outside
// its stated limits is a service whose statement describes nothing.
fn prepare(name: &[u8], program: &str, given: Option<proto::system::ResourceLimits>, bootstrap: u64) -> (Vec<u8>, Vec<u64>) {
	match given.or_else(|| service_limits(name)) {
		Some(limits) => io::request_of(|script| process::Client::new(script).launch_prepared_limited(program, &limits, &bootstrap)),
		None => io::request_of(|script| process::Client::new(script).launch_prepared(program, &bootstrap)),
	}
}

impl Attempt {
	fn new(why: Why, deadline: u64, near: u64, far: u64) -> Attempt {
		Attempt {
			why,
			deadline,
			step: Step::Launcher,
			near,
			far,
			launcher: 0,
			task: 0,
			koid: 0,
			domain: 0,
			running: false,
			slot: 0,
			messages: VecDeque::new(),
			asks: VecDeque::new(),
			ticket: None,
			roots: Vec::new(),
			nears: Vec::new(),
			seal: 0,
			inbox: VecDeque::new(),
			gone: false,
			report: Vec::new(),
			formats: Vec::new(),
			disks: Disks::default(),
			owed: None,
			probed: 0,
			#[cfg(feature = "development")]
			fault: None,
			#[cfg(feature = "development")]
			struck: false,
			#[cfg(feature = "development")]
			followed: 0,
		}
	}

	pub(super) fn owns(&self, ticket: Ticket) -> bool {
		self.ticket == Some(ticket)
	}

	// THE CONTROL CHANNEL, once something may be speaking on it. Before the release nothing is, and its peer closing then
	// is ProcessService giving up a launch it says so about itself.
	pub(super) fn control(&self) -> u64 {
		if self.step > Step::Release && !self.gone { self.near } else { 0 }
	}

	// Whether something it could be given only once has been given to it.
	pub(super) fn has_taken_roles(&self) -> bool {
		self.step >= Step::Roles
	}

	pub(super) fn wake_at(&self, now: u64) -> u64 {
		// A send that found the bootstrap channel full is tried again: nothing says when the service has read.
		if self.step == Step::Roles && !self.messages.is_empty() { self.deadline.min(now.saturating_add(io::RESEND_TICKS)) } else { self.deadline }
	}
}

impl PartialOrd for Step {
	fn partial_cmp(&self, other: &Step) -> Option<core::cmp::Ordering> {
		(*self as u8).partial_cmp(&(*other as u8))
	}
}

impl Supervisor {
	// WHEN A START THAT BEGINS NOW IS OVER, and never past the end of the boot while the boot lasts.
	pub(super) fn start_deadline(&self, now: u64) -> u64 {
		let until = now.saturating_add(start_time());
		match self.boot_deadline() {
			0 => until,
			end => until.min(end),
		}
	}

	// BEGIN ONE. What cannot be launched at all has failed before it began, and ends the same way as one that fails later.
	pub(super) fn begin_start(&mut self, idx: usize, why: Why) {
		let now = clock();
		// ONE THAT CANNOT BE MADE AGAIN HAS ITS OWN TIME, whenever the boot ends. Ended by that, a service that was coming up
		// is gone until the next boot, and what needs it is never started: a machine slower than its window would have no
		// shell where it has a late one.
		let deadline = if stop::repeatable(idx) { self.start_deadline(now) } else { now.saturating_add(start_time()) };
		let from = self.set.rows[idx].state;
		self.set.rows[idx].state = State::Starting;
		self.set.rows[idx].retry = false;
		self.set.rows[idx].desired = Desired::Running;
		if why == Why::Retry {
			// CHARGED AS IT STARTS, so one that fails before a child exists has cost an attempt too.
			self.set.rows[idx].streak.charge();
		}
		let Some((near, far)) = channel() else {
			self.set.rows[idx].attempt = Some(Attempt::new(why, deadline, 0, 0));
			self.lifecycle.record(idx, from, State::Starting, 0, Reason::Started);
			self.fail_start(idx, StartFailure::transient("the kernel had no room for its bootstrap channel"), Reason::BootstrapRefused);
			return;
		};
		let mut attempt = Attempt::new(why, deadline, near, far);
		#[cfg(feature = "development")]
		{
			attempt.fault = self.faults.next(idx);
		}
		attempt.probed = if idx != PROBE && MANIFEST[idx].name == b"storage_service" { self.probes.len() } else { 0 };
		// THE PINNED SET IS SPAWNED FROM THE INIT PACKAGE - it is on the path to mounting the system volume, or is the probe,
		// which outlives it - and every other service is loaded from its volume path through ProcessService.
		let launched = if is_pinned(idx) { self.spawn_pinned(idx, &mut attempt) } else { Ok(()) };
		self.lifecycle.record(idx, from, State::Starting, epoch_of(attempt.task), Reason::Started);
		self.set.rows[idx].attempt = Some(attempt);
		self.mark(name_of(idx), "launched");
		if let Err(failure) = launched {
			self.fail_start(idx, failure, Reason::BootstrapRefused);
		}
	}

	fn spawn_pinned(&mut self, idx: usize, attempt: &mut Attempt) -> Result<(), StartFailure> {
		let mut artifact: Vec<u8> = program_of(idx).to_vec();
		artifact.extend_from_slice(services::executable::SUFFIX.as_bytes());
		#[cfg(feature = "development")]
		let artifact = faults::How::artifact_of(attempt.fault, artifact);
		let Some(elf) = self.boot.package.lookup(&artifact) else {
			return Err(StartFailure::permanent("its program is not in the init package"));
		};
		// A DOMAIN OF ITS OWN FOR THE ONE SERVICE THAT OWNS A SUBTREE, AND A FRESH ONE FOR EACH ATTEMPT. DeviceManager
		// launches every driver into a child of it, so killing it takes them all - and what is killed is never launched into
		// again. Without one nothing is spawned: in the supervisor's own Domain a failed manager's drivers would have no
		// handle on them, and would hold the claims the next one binds with.
		if idx != PROBE && MANIFEST[idx].name == b"device_manager" {
			let created: i64 = domain_create(u64::MAX, u64::MAX, u64::MAX);
			if created <= 0 {
				return Err(StartFailure::transient("no Domain could be made for it and its drivers"));
			}
			attempt.domain = created as u64;
		}
		let refused = |code: i64, step: &str| StartFailure { class: class_of(refusal_of(code)), why: alloc::format!("the kernel refused to {step} it ({code})") };
		let domain = attempt.domain;
		#[cfg(feature = "development")]
		let domain = faults::How::domain_of(attempt.fault, domain);
		let (task, thread) = spawn_prepared_in(elf, attempt.far, domain).map_err(|code| refused(code, "load"))?;
		attempt.far = 0;
		attempt.task = task;
		// NAMED HERE FOR THE PROBE, which a test boot faults on purpose: unlabelled, it read in the fault line like an
		// unexplained null-pointer write in a booted system. Everything else is named by what loads it.
		if idx == PROBE {
			set_object_name(task, text(PROBE_NAME));
		}
		let started = process_release(thread);
		if started < 0 {
			return Err(refused(started, "start"));
		}
		attempt.running = true;
		attempt.step = Step::Roles;
		Ok(())
	}

	// ADVANCE IT AS FAR AS IT GOES NOW. Whether anything moved.
	pub(super) fn drive_start(&mut self, idx: usize, now: u64) -> bool {
		let mut moved = false;
		loop {
			let Some(attempt) = self.set.rows[idx].attempt.as_mut() else { return true };
			// WHAT IT SENT IS READ BEFORE THE TIME IS JUDGED: a report that was there at the deadline is a report in time,
			// however late this program came round to it.
			if attempt.control() != 0 {
				self.read_starting(idx);
			}
			match self.step_start(idx) {
				Ok(true) => moved = true,
				Ok(false) => {
					let Some(attempt) = self.set.rows[idx].attempt.as_ref() else { return true };
					if now >= attempt.deadline {
						#[cfg(feature = "development")]
						if attempt.fault == Some(faults::How::Unheard) && attempt.step == Step::Release {
							self.start_answered(idx, Ended::Unanswered);
							return true;
						}
						self.fail_start(idx, StartFailure::transient("it had not finished starting when its time ran out"), Reason::NoReport);
						return true;
					}
					return moved;
				}
				Err((failure, reason)) => {
					self.fail_start(idx, failure, reason);
					return true;
				}
			}
			if self.set.rows[idx].attempt.is_none() {
				return true;
			}
		}
	}

	// What a starting service has sent: a name it wants resolved is answered as a running one's is, and the rest waits for
	// the step that reads it.
	fn read_starting(&mut self, idx: usize) {
		loop {
			let Some(attempt) = self.set.rows[idx].attempt.as_mut() else { return };
			let near = attempt.near;
			match take(near) {
				Taken::Message { bytes, handles } if is_resolve(&bytes) => {
					io::close_all(&handles);
					self.ask_resolve(near, idx, &bytes);
				}
				Taken::Message { bytes, handles } => attempt.inbox.push_back((bytes, handles)),
				Taken::Nothing => return,
				Taken::Gone => {
					attempt.gone = true;
					return;
				}
			}
		}
	}

	// ONE STEP: whether it was taken, or why the start is over.
	fn step_start(&mut self, idx: usize) -> Result<bool, (StartFailure, Reason)> {
		#[cfg(feature = "development")]
		if let Some(result) = self.fault_step(idx) {
			return result;
		}
		let Some(attempt) = self.set.rows[idx].attempt.as_mut() else { return Ok(false) };
		// A CHILD THAT SAYS WHY IT IS GOING IS HEARD WHEREVER THE START HAS GOT TO, and before anything else it could be
		// taken for: a send that fails because it exited has its reason waiting in the queue.
		if let Some((bytes, _)) = attempt.inbox.front()
			&& let Report::Failed(failure) = read_report(bytes, program_of(idx))
		{
			return Err((failure, Reason::BootstrapRefused));
		}
		let closed = || (StartFailure::transient("bootstrap channel closed without a report"), Reason::NoReport);
		if attempt.gone && attempt.inbox.is_empty() {
			return Err(closed());
		}
		match attempt.step {
			Step::Launcher => {
				if attempt.ticket.is_some() {
					return Ok(false);
				}
				let on = self.kept.end_of(b"process_service", b"SUPERVISE");
				if on == 0 {
					return Err((StartFailure::permanent("it is loaded from the volume and ProcessService is not up - its manifest row does not declare `process_service` as a dependency"), Reason::BootstrapRefused));
				}
				let (bytes, handles) = io::connect_request();
				attempt.ticket = Some(self.lines.ask(on, bytes, handles, attempt.deadline));
				Ok(true)
			}
			// RECHECKED BEFORE THE RELEASE IS SENT, since what it needs may have gone while the program was loading. A
			// dependency that went has cancelled this start already; the desired state and the shutdown are read here.
			Step::Prepare | Step::Release if attempt.ticket.is_none() => {
				let preparing = attempt.step == Step::Prepare;
				let bytes_and_handles = if preparing {
					let far = core::mem::take(&mut attempt.far);
					let (program, given) = (text(MANIFEST[idx].program), None);
					#[cfg(feature = "development")]
					let (program, given) = faults::How::launch_of(attempt.fault, program, given);
					prepare(MANIFEST[idx].name, program, given, far)
				} else {
					let koid = attempt.koid;
					io::request_of(|script| process::Client::new(script).release(&koid))
				};
				attempt.ticket = Some(self.lines.ask(attempt.launcher, bytes_and_handles.0, bytes_and_handles.1, attempt.deadline));
				self.mark(name_of(idx), if preparing { "preparing" } else { "releasing" });
				Ok(true)
			}
			Step::Prepare | Step::Release => Ok(false),
			Step::Roles => {
				if let Some(message) = attempt.messages.front() {
					return match try_send_outcome(attempt.near, &message.bytes, message.handle) {
						SendOutcome::Delivered => {
							attempt.messages.pop_front();
							Ok(true)
						}
						SendOutcome::Stalled => Ok(false),
						// ITS REASON FIRST, if it left one.
						SendOutcome::Failed => {
							attempt.gone = true;
							self.read_starting(idx);
							let last = self.set.rows[idx].attempt.as_ref().and_then(|attempt| attempt.inbox.front());
							match last.map(|(bytes, _)| read_report(bytes, program_of(idx))) {
								Some(Report::Failed(failure)) => Err((failure, Reason::BootstrapRefused)),
								_ => Err(closed()),
							}
						}
					};
				}
				if attempt.ticket.is_some() {
					return Ok(false);
				}
				if let Some(ask) = attempt.asks.front_mut() {
					let (bytes, handles) = (core::mem::take(&mut ask.bytes), core::mem::take(&mut ask.handles));
					attempt.ticket = Some(self.lines.ask(ask.on, bytes, handles, attempt.deadline));
					return Ok(true);
				}
				if attempt.slot == roles_of(idx).len() {
					attempt.step = Step::Report;
					return Ok(true);
				}
				let (slot, task) = (attempt.slot, attempt.task);
				attempt.slot += 1;
				let mut made = Made { root: 0, near: None };
				let fill = self.fill(idx, slot, task, &mut made);
				let Some(attempt) = self.set.rows[idx].attempt.as_mut() else { return Ok(false) };
				if made.root != 0 {
					attempt.roots.push((slot, made.root));
				}
				attempt.nears.extend(made.near);
				match fill {
					Fill::Send(messages) => attempt.messages.extend(messages),
					Fill::Ask(asks) => attempt.asks.extend(asks),
					Fill::Fails(failure) => return Err((failure, Reason::BootstrapRefused)),
				}
				Ok(true)
			}
			Step::Report => {
				let Some((bytes, handles)) = attempt.inbox.pop_front() else { return Ok(false) };
				let name: &[u8] = name_of(idx);
				let Report::Online { text, rest } = read_report(&bytes, program_of(idx)) else {
					io::close_all(&handles);
					return Err((StartFailure::transient("what it sent for a report is not one"), Reason::BootstrapRefused));
				};
				attempt.report = text.to_vec();
				if name == b"storage_service" {
					io::close_all(&handles);
					attempt.formats = phase::format_table(rest, attempt.probed, self.boot.in_memory).map_err(|why| (StartFailure::permanent(why), Reason::BootstrapRefused))?;
				} else if name == b"device_manager" {
					// ITS FIRST DISK TRAVELS WITH THE REPORT, and how many there are is what follows it.
					attempt.disks.blocks.extend(handles);
				} else {
					io::close_all(&handles);
					attempt.owed = Some(proofs(name));
				}
				if name != b"device_manager" && attempt.owed.is_none_or(|owed| owed == 0) {
					self.succeed_start(idx);
				} else {
					attempt.step = Step::FollowUps;
					self.mark(name, "reported");
				}
				Ok(true)
			}
			Step::FollowUps => {
				let Some((bytes, handles)) = attempt.inbox.pop_front() else { return Ok(false) };
				let malformed = |handles: &[u64]| {
					io::close_all(handles);
					(StartFailure::transient("what it sent after its report does not match the report"), Reason::BootstrapRefused)
				};
				if name_of(idx) != b"device_manager" {
					io::close_all(&handles);
				} else if let Some(owed) = attempt.owed {
					// N-1 MORE BLOCK CHANNELS, THEN N PROBES, in the order of the table they are read by. A probe may carry
					// nothing - its disk gave no connection - and keeps its place.
					let (tag, into): (&[u8], &mut Vec<u64>) = if owed > attempt.disks.published { (b"BLOCK", &mut attempt.disks.blocks) } else { (b"PROBE", &mut attempt.disks.probes) };
					match *handles.as_slice() {
						[handle] if bytes == tag => into.push(handle),
						[] if bytes == tag && tag == b"PROBE" => into.push(0),
						_ => return Err(malformed(&handles)),
					}
				} else {
					let count = bytes.strip_prefix(b"BLOCKS").and_then(|count| count.try_into().ok()).map(u32::from_le_bytes);
					let Some(published) = count.map(|count| count as usize).filter(|_| handles.is_empty()) else { return Err(malformed(&handles)) };
					// THE REPORT'S DISK IS THE FIRST OF THEM, and where there are none it carried none.
					if attempt.disks.blocks.len() != usize::from(published != 0) {
						return Err(malformed(&[]));
					}
					attempt.disks.published = published;
					attempt.owed = Some(1 + published.saturating_mul(2).saturating_sub(1));
				}
				attempt.owed = attempt.owed.map(|owed| owed.saturating_sub(1));
				#[cfg(feature = "development")]
				{
					attempt.followed += 1;
				}
				if attempt.owed == Some(0) {
					self.succeed_start(idx);
				}
				Ok(true)
			}
		}
	}

	// THE ANSWER to the one request this start had out.
	pub(super) fn start_answered(&mut self, idx: usize, ended: Ended) {
		let Some(attempt) = self.set.rows[idx].attempt.as_mut() else { return };
		#[cfg(feature = "development")]
		if attempt.fault == Some(faults::How::Unheard) && attempt.step == Step::Release && matches!(ended, Ended::Answered { .. }) {
			return;
		}
		attempt.ticket = None;
		let step = attempt.step;
		let failed: StartFailure = match (step, ended) {
			(Step::Launcher, Ended::Answered { handles, .. }) => match io::connection_in(handles) {
				Some(launcher) => {
					attempt.launcher = launcher;
					attempt.step = Step::Prepare;
					self.mark(name_of(idx), "launcher");
					return;
				}
				None => StartFailure::transient("ProcessService minted no connection to launch it with"),
			},
			(Step::Prepare, Ended::Answered { bytes, handles }) => match io::answer_of(bytes, handles, |script| process::Client::new(script).launch_prepared("", &0)) {
				Some(Ok(prepared)) => {
					// KEPT BEFORE THE RELEASE IS SENT, so a child whose release is never answered can still be ended.
					attempt.task = prepared.task;
					attempt.koid = prepared.info.koid;
					attempt.step = Step::Release;
					return;
				}
				Some(Err(error)) => StartFailure { class: class_of(error), why: alloc::format!("ProcessService could not load it: {error:?}") },
				None => StartFailure::transient("ProcessService's answer to its launch does not read"),
			},
			(Step::Release, Ended::Answered { bytes, handles }) => match io::answer_of(bytes, handles, |script| process::Client::new(script).release(&0)) {
				Some(Ok(true)) => {
					attempt.running = true;
					attempt.step = Step::Roles;
					let launcher = core::mem::take(&mut attempt.launcher);
					self.retire(launcher);
					self.mark(name_of(idx), "released");
					return;
				}
				// REFUSED BEFORE IT RAN: there is no child to wait for.
				Some(Ok(false)) => StartFailure::transient("ProcessService no longer held its prepared launch"),
				Some(Err(error)) => StartFailure { class: class_of(error), why: alloc::format!("ProcessService could not start it: {error:?}") },
				None => {
					attempt.running = true;
					StartFailure::transient("ProcessService's answer to its release does not read")
				}
			},
			// IT MAY HAVE BEEN LET RUN and the word of it lost: it is ended by its task, not taken for one that never ran.
			(Step::Release, Ended::Unanswered) => {
				attempt.running = true;
				StartFailure::transient("ProcessService did not say whether it was started")
			}
			(Step::Launcher | Step::Prepare | Step::Release, _) => StartFailure::transient("ProcessService did not answer its launch in time"),
			(_, ended) => match self.role_answered(idx, ended) {
				Some(failure) => failure,
				None => return,
			},
		};
		self.fail_start(idx, failed, Reason::BootstrapRefused);
	}

	// A role's request ended: its message is ready, the next request of it is, or the role cannot be filled.
	fn role_answered(&mut self, idx: usize, ended: Ended) -> Option<StartFailure> {
		let attempt = self.set.rows[idx].attempt.as_mut()?;
		let ask = attempt.asks.pop_front()?;
		let connection = match ended {
			Ended::Answered { bytes, handles } => connection_of(ask.reads, bytes, handles),
			Ended::Unsent | Ended::Unanswered if ask.reads == Reads::Made => Ok(0),
			Ended::Unsent | Ended::Unanswered => Err(StartFailure::transient("its provider did not answer in time")),
		};
		if matches!(ask.reads, Reads::Seal | Reads::SealRoot) {
			let seal = core::mem::take(&mut attempt.seal);
			if seal != 0 {
				self.lines.retire(seal, &mut io::Wire);
				close(seal);
			}
		}
		let connection = match connection {
			Ok(_) if ask.reads == Reads::Made => return None,
			Ok(connection) => connection,
			Err(failure) if !ask.optional => return Some(StartFailure { class: failure.class, why: alloc::format!("{}: {}", text(ask.tag), failure.why) }),
			Err(failure) => {
				print(alloc::format!("ServiceManager: {}: {} goes to it without a connection - {}\n", text(name_of(idx)), text(ask.tag), failure.why).as_bytes());
				attempt.messages.push_back(Message::new(ask.tag, 0));
				return None;
			}
		};
		match ask.reads {
			Reads::SealRoot => {
				attempt.seal = connection;
				match seal_grant(connection, attempt.task, ask.tag) {
					Some(grant) => attempt.asks.push_front(grant),
					None => attempt.messages.push_back(Message::new(ask.tag, 0)),
				}
				return None;
			}
			// KEPT WHOLE and copied for each holder, so the session outlives every one of them.
			Reads::Session => {
				self.session = connection;
				let copy = io::copy_of(connection, ask.rights.unwrap_or(roles::CLIENT_RIGHTS));
				let attempt = self.set.rows[idx].attempt.as_mut()?;
				return match copy {
					Some(copy) => {
						attempt.messages.push_back(Message::new(ask.tag, copy));
						None
					}
					None => Some(StartFailure::transient("the kernel had no room for its session")),
				};
			}
			_ => {}
		}
		let handed = match ask.rights {
			Some(rights) => io::narrowed(connection, rights),
			None => Some(connection),
		};
		match handed {
			Some(handle) => {
				attempt.messages.push_back(Message::new(ask.tag, handle));
				None
			}
			None => Some(StartFailure::transient("the kernel had no room for its connection")),
		}
	}

	// EVERYTHING IT OWED IS IN: published, all at once.
	fn succeed_start(&mut self, idx: usize) {
		let now = clock();
		let Some(mut attempt) = self.set.rows[idx].attempt.take() else { return };
		let name: &'static [u8] = name_of(idx);
		let row = &mut self.set.rows[idx];
		row.channel = attempt.near;
		row.task = attempt.task;
		row.domain = attempt.domain;
		row.epoch = epoch_of(attempt.task);
		row.state = State::Ready;
		row.failure = Failure::None;
		row.reason.clear();
		row.spent |= !stop::repeatable(idx);
		row.streak.up(now);
		let again = core::mem::replace(&mut row.served, true);
		let said = core::mem::replace(&mut row.said, false);
		if again {
			row.restarts = row.restarts.saturating_add(1);
		}
		let epoch = row.epoch;
		self.mark(name, "ready");
		self.lifecycle.record(idx, State::Starting, State::Ready, epoch, Reason::ReportedReady);
		for (slot, root) in attempt.roots.drain(..) {
			self.kept.ends[idx][slot] = root;
		}
		for (near, channel) in attempt.nears.drain(..) {
			match near {
				Near::Door(door) => self.doors.push((door, channel)),
				Near::Registry => self.registry = channel,
			}
		}
		// THE FIRST TIME IT IS UP, ITS OWN REPORT IS RELAYED, in start order; after that this program says what it did.
		if !again {
			self.out.post(self.boot.up, &attempt.report, 0, 0);
		}
		if name == b"acpi_service" {
			self.sleeper.acpi_reported(&attempt.report);
		}
		let event: Option<&'static [u8]> = match attempt.why {
			Why::Operator(_) => Some(b"started"),
			_ if !again => None,
			// A LOOP OF CRASHES IS NOT WRITTEN DOWN TWICE A ROUND: what is said of the failure is said of its end.
			_ => said.then_some(b"restarted"),
		};
		if let Some(event) = event {
			console_report(name, event);
		}
		if let Some(event) = event.or((!again).then_some(b"online")) {
			self.record_event(name, event);
		}
		if let Why::Operator(admin) = attempt.why {
			let mut reply: Vec<u8> = b"STARTED\n".to_vec();
			reply.extend_from_slice(name);
			self.reply(admin, &reply);
		}
		if idx != PROBE {
			self.after_start(idx, attempt.formats, attempt.disks.blocks, attempt.disks.probes);
		}
	}

	// IT IS OVER AND DID NOT SUCCEED. Counted once, here: the exit of the child that caused it is part of the same end.
	pub(super) fn fail_start(&mut self, idx: usize, failure: StartFailure, reason: Reason) {
		let Some((why, (abandoned, _))) = self.abandon_start(idx) else { return };
		let row = &mut self.set.rows[idx];
		row.reason = failure.why;
		row.failure = Failure::Bootstrap;
		self.failed(idx, failure.class, reason, false);
		if let Why::Operator(admin) = why {
			self.reply(admin, b"NOTSTARTED");
		}
		self.reap(idx, abandoned);
	}

	// GIVEN UP BECAUSE SOMETHING ELSE CHANGED - a dependency went, the operator stopped it, the machine is going down. It
	// counts for nothing, and nothing it had begun is seen by anybody.
	pub(super) fn cancel_start(&mut self, idx: usize) -> Option<(Why, bool)> {
		let (why, (abandoned, taken)) = self.abandon_start(idx)?;
		if why == Why::Retry {
			self.set.rows[idx].streak.refund();
		}
		if let Why::Operator(admin) = why {
			self.reply(admin, b"NOTSTARTED");
		}
		self.reap(idx, abandoned);
		Some((why, taken))
	}

	// Everything the attempt held, closed, and what may still be running of it. And whether something was handed to it that
	// cannot be handed over twice.
	fn abandon_start(&mut self, idx: usize) -> Option<(Why, (Abandoned, bool))> {
		let mut attempt = self.set.rows[idx].attempt.take()?;
		if let Some(ticket) = attempt.ticket.take() {
			// A RELEASE THAT WAS DELIVERED MAY HAVE BEEN OBEYED, whatever becomes of its answer.
			attempt.running |= attempt.step == Step::Release && self.lines.delivered(ticket);
			self.lines.cancel(ticket, &mut io::Wire);
		}
		self.retire(attempt.launcher);
		self.retire(attempt.seal);
		attempt.messages.iter().for_each(|message| io::close_all(&[message.handle]));
		attempt.asks.iter().for_each(|ask| io::close_all(&ask.handles));
		attempt.inbox.iter().for_each(|(_, handles)| io::close_all(handles));
		attempt.nears.iter().for_each(|(_, near)| io::close_all(&[*near]));
		io::close_all(&attempt.disks.blocks);
		io::close_all(&attempt.disks.probes);
		for (_, root) in attempt.roots.drain(..) {
			self.retire(root);
		}
		self.drop_requester(attempt.near);
		// THE SERVICE'S END, IF IT WAS NEVER TAKEN: a prepare that failed leaves it here.
		io::close_all(&[attempt.near, attempt.far]);
		let taken = attempt.has_taken_roles();
		self.set.rows[idx].spent |= taken && !stop::repeatable(idx);
		Some((attempt.why, (Abandoned { task: attempt.task, domain: attempt.domain, running: attempt.running }, taken)))
	}
}

// A start's own time, on this machine.
fn start_time() -> u64 {
	START_TICKS.saturating_mul(machine_scale())
}

// The ticks the kernel's boot window is written against, as DeviceManager's `BASELINE_BOOT_WINDOW`.
pub(super) const BASELINE_BOOT_WINDOW: u64 = 3_000;

// How much slower than the machine the bounds were written on this one is: the length of its boot window over that one's.
pub(super) fn machine_scale() -> u64 {
	(BOOT_WINDOW.load(Ordering::Relaxed) / BASELINE_BOOT_WINDOW).max(1)
}

// The class a crash is judged by: what ran and ended may run again.
pub(super) const CRASHED: Class = Class::Transient;
