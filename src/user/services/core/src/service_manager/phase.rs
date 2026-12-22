// WHAT FOLLOWS A SERVICE'S START AND IS NOT PART OF IT: the drivers on the system volume, asked of DeviceManager once the
// volume is mounted; the directories opened before StorageService's admin endpoint is shared; and the connections handed
// to a service that was already running when what they lead to came up.
//
// EACH IS A REQUEST WITH AN OWNER AND A DEADLINE, driven by the same pass as everything else. The first starts wait for
// the ones a later service relies on - see `Supervisor::first_starts_held` - and for nothing else.

use super::*;
use roles::{Ask, CONFIG_DIRECTORY, Reads, connection_of, open_directory};
use service_logic::phase_two::{self, Answers, Failed, MediaFormats, Staged};
use service_logic::start_failure::Class;

// Where LogService keeps the journal on the system volume.
const JOURNAL_DIRECTORY: &str = "vol://system/log";

// How long before a directory StorageService could not open is asked for again.
const RESERVE_RETRY_TICKS: u64 = TICKS_PER_SECOND;

// WHAT THE SYSTEM STORAGE INSTANCE REPORTS ABOUT EACH BLOCK PROVIDER.
//
// The same values it writes, and it is the producer: this supervisor may not read a filesystem and does not try to. `0`
// is "could not be classified", which is a real answer on a disk this build does not recognise; it never authorizes a
// positional fallback. `FORMAT_SERVED` is the one LiberFS disk `vol://system` is served from, and `1` is every other:
// neither fills a media role.
const FORMAT_ISO9660: u8 = 2;
const FORMAT_UDF: u8 = 3;
const FORMAT_FAT: u8 = 4;
const FORMAT_SERVED: u8 = 5;

// The table behind StorageService's report: one classification per probe it was given.
pub(super) fn format_table(table: &[u8], probed: usize, in_memory: bool) -> Result<Vec<u8>, &'static str> {
	if table.len() != probed {
		return Err("classification report has an incomplete format table");
	}
	if table.iter().any(|format| *format > FORMAT_SERVED) {
		return Err("classification report names an unknown format");
	}
	// ONE DISK SERVES THE SYSTEM VOLUME, and none does where the volume was built in memory.
	let served = table.iter().filter(|format| **format == FORMAT_SERVED).count();
	if served > usize::from(!in_memory) {
		return Err("classification report names more disks serving the system volume than there can be");
	}
	Ok(table.to_vec())
}

// Which probe the system volume is served from, by its position in the hand-off.
fn served_probe(formats: &[u8]) -> Option<usize> {
	formats.iter().position(|format| *format == FORMAT_SERVED)
}

// ---- the drivers on the system volume ----------------------------------------------

// WHICH OF THE DRIVERS THE STATUS VIEW KNOWS A FACT ABOUT CAME UP, as DeviceManager said it. Each is one byte in a message
// it was already sending: asking it for its bindings from here once deadlocked the boot, and a driver nothing here knows a
// fact about reads as pending rather than being left out.
#[derive(Clone, Copy, Default)]
pub(super) struct Facts {
	pub blk: bool,
	pub net: bool,
	pub gpu: bool,
	pub snd: bool,
	pub input: bool,
	pub usb: bool,
}

impl Facts {
	pub(super) fn of(&self, driver: &[u8]) -> bool {
		match driver {
			b"driver.virtio_blk" => self.blk,
			b"driver.virtio_net" => self.net,
			b"driver.virtio_gpu" => self.gpu,
			b"driver.virtio_snd" => self.snd,
			b"driver.virtio_input" => self.input,
			b"driver.xhci" => self.usb,
			_ => false,
		}
	}
}

// One of the two connections the drivers are asked with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fetched {
	Waiting,
	Here(u64),
}

// THE EXCHANGE: the stored device policy and a StorageService connection of its own over DeviceManager's control channel,
// and what came of the drivers as the answer. ANSWERED BY TAG, STAGED, AND TAKEN WHOLE - what each tag means and when the
// set is complete is `phase_two`'s. A set that is not complete by the deadline is a failure and not a partial answer: one
// of its tags says which disks an operator turned off.
pub(super) struct Phase {
	staged: Option<Staged>,
	deadline: u64,
	policy: Fetched,
	volume: Fetched,
	asked: bool,
}

impl Phase {
	pub(super) fn wake_at(&self) -> u64 {
		self.deadline
	}
}

// ---- the requests nobody's start is waiting on -------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Errand {
	PolicyTree,
	Volume,
	Journal,
	Reserve(Scope),
	Launcher,
	Acpi,
	Freezer,
}

pub(super) struct Errands {
	out: Vec<(Ticket, Errand, Reads)>,
}

impl Errands {
	pub(super) const fn new() -> Errands {
		Errands { out: Vec::new() }
	}

	fn is_out(&self, wanted: impl Fn(Errand) -> bool) -> bool {
		self.out.iter().any(|(_, errand, _)| wanted(*errand))
	}
}

// THE THREE DIRECTORIES WHOSE CLIENTS THIS PROGRAM KEEPS - see `Scopes`.
pub(super) struct Reservations {
	retry_at: u64,
	// Given up on: what needs one fails its start and says which.
	over: bool,
}

impl Reservations {
	pub(super) const fn new() -> Reservations {
		Reservations { retry_at: 0, over: false }
	}

	// ONE THAT IS DUE AND WAS NOT MADE waits for something else than time.
	pub(super) fn wake_at(&self, now: u64) -> u64 {
		if self.retry_at > now { self.retry_at } else { 0 }
	}
}

impl Supervisor {
	fn send_errand(&mut self, errand: Errand, ask: Ask) {
		let deadline = self.start_deadline(clock());
		let ticket = self.lines.ask(ask.on, ask.bytes, ask.handles, deadline);
		self.errands.out.push((ticket, errand, ask.reads));
	}

	fn connect_errand(&mut self, errand: Errand, on: u64) {
		if on == 0 {
			return;
		}
		let (bytes, handles) = io::connect_request();
		self.send_errand(errand, Ask { on, bytes, handles, reads: Reads::Connection, tag: b"", rights: None, optional: true });
	}

	// ---- after a start --------------------------------------------------------------

	// WHAT A SERVICE'S START OWES THE REST, the same at every start of it: the first, a retry an hour later and an
	// operator's.
	pub(super) fn after_start(&mut self, idx: usize, formats: Vec<u8>, blocks: Vec<u64>, probes: Vec<u64>) {
		let channel = self.set.rows[idx].channel;
		match MANIFEST[idx].name {
			b"device_manager" => {
				self.facts.blk = !blocks.is_empty();
				self.offered = blocks;
				self.probes = probes;
				// THE OPERATOR ENDPOINT IS MINTED THE MOMENT DEVICEMANAGER CAN ANSWER: PermissionManager starts near the end of
				// the bring-up and is the only thing allowed to hand this connection on.
				match rt::channel() {
					Some((server, client)) => {
						self.out.post(channel, b"POLICY", client, 0);
						self.policy_admin = server;
					}
					None => print(b"ServiceManager: no channel for the device policy endpoint; the operator verbs are unreachable this boot\n"),
				}
				self.hand_policy_owner();
			}
			b"storage_service" => {
				self.formats = formats;
				self.announce_system_root();
				self.begin_phase();
				// LOGSERVICE STARTS BEFORE THIS ONE, so the client its journal is kept through is delivered late.
				let admin = self.kept.end_of(b"storage_service", CAP_ADMIN);
				self.send_errand(Errand::Journal, open_directory(admin, JOURNAL_DIRECTORY, true, b"", None));
			}
			b"process_service" => self.connect_errand(Errand::Freezer, self.kept.end_of(b"process_service", b"SUPERVISE")),
			// THE DEVELOPMENT AGENT LAUNCHES THROUGH PERMISSIONMANAGER like anything else, and starts with the drivers, long
			// before it: DeviceManager passes this connection on. Ignored by a boot that has no agent.
			b"permission_manager" => self.connect_errand(Errand::Launcher, self.kept.end_of(b"permission_manager", CAP_SERVE)),
			// DEVICEMANAGER ASKS THE ACPI SERVICE FOR ITS NODES' CHANNELS over a connection of its admin root, each instance's
			// own.
			b"acpi_service" => self.connect_errand(Errand::Acpi, self.kept.end_of(b"acpi_service", CAP_ADMIN)),
			b"hibernation_service" => self.restore.started(clock()),
			b"config_service" => {
				let owner = self.kept.take_end_of(b"config_service", b"RESTARTOWNER");
				self.settings.connect(owner);
				self.hand_policy_owner();
			}
			// THE SHELL'S AND THE CONSOLE'S CHANNELS TO STOP AND START SERVICES ON, which this program answers.
			b"shell" | b"console_service" => {
				let admin = self.kept.take_end_of(MANIFEST[idx].name, CAP_ADMIN);
				if admin != 0 {
					self.doors.push((Door::Admin, admin));
				}
			}
			_ => {}
		}
	}

	// DEVICEMANAGER'S CONNECTION TO CONFIGSERVICE AS THE OWNER OF THE STORED DEVICE POLICY, handed over whichever of the two
	// started last. Until it arrives DeviceManager decides from the records it read at phase two; from here on what is
	// stored is what the live owner says.
	//
	// NEVER AN ORDINARY CONNECTION IN ITS PLACE. ConfigService tells the owner from everybody else by which channel a
	// request arrives on, so a connection minted from its public root is refused every write a policy needs.
	fn hand_policy_owner(&mut self) {
		let (Some((_, manager)), Some(_)) = (self.set.at(b"device_manager"), self.set.at(b"config_service")) else { return };
		let owner = self.kept.take_end_of(b"config_service", b"POLICYOWNER");
		if owner != 0 {
			self.out.post(manager, b"POLICYCFG", owner, 0);
		}
	}

	// TELL DEVICEMANAGER WHERE THE SYSTEM VOLUME IS, before its drivers are asked for: the device it is on refuses every
	// policy verb, and no other does. A table that names no disk says nothing either way, so nothing is sent and every
	// device that may hold the volume stays protected.
	fn announce_system_root(&mut self) {
		let Some((_, manager)) = self.set.at(b"device_manager") else { return };
		if self.boot.in_memory {
			self.out.post(manager, &driver_binding::SystemRoot::memory_message(), 0, 0);
		} else if let Some(probe) = served_probe(&self.formats) {
			self.out.post(manager, &driver_binding::SystemRoot::disk_message(probe as u32), 0, 0);
		}
	}

	// Whether the system volume is known to be on a disk.
	pub(super) fn is_root_a_disk(&self) -> bool {
		served_probe(&self.formats).is_some()
	}

	// ---- phase two ------------------------------------------------------------------

	fn begin_phase(&mut self) {
		let now = clock();
		// THE BOOT WINDOW FROM NOW, and never past the boot's own end while there is one.
		let window = BOOT_WINDOW.load(Ordering::Relaxed).max(start::BASELINE_BOOT_WINDOW);
		let until = now.saturating_add(window);
		let deadline = match self.boot_deadline() {
			0 => until,
			end => until.min(end),
		};
		let staged = Staged::new(self.offered.len()).filter(|_| self.set.at(b"device_manager").is_some());
		self.phase = Some(Phase { staged, deadline, policy: Fetched::Waiting, volume: Fetched::Waiting, asked: false });
		// THE POLICY AS A DIRECTORY CLIENT that can read ConfigService's tree and nothing else, and can write nothing.
		// ConfigService itself is not up yet and must not be started for this: it writes the volume, and until a hibernation
		// image's verdict nothing may.
		let admin = self.kept.end_of(b"storage_service", CAP_ADMIN);
		self.send_errand(Errand::PolicyTree, open_directory(admin, CONFIG_DIRECTORY, false, b"", None));
		let volume = self.kept.end_of(b"storage_service", CAP_SERVE);
		self.connect_errand(Errand::Volume, volume);
	}

	pub(super) fn drive_phase(&mut self, now: u64) -> bool {
		let Some(phase) = self.phase.as_mut() else { return false };
		let Some(manager) = self.set.at(b"device_manager").map(|(_, channel)| channel).filter(|_| phase.staged.is_some()) else {
			self.end_phase(Err(Failed::NotAsked));
			return true;
		};
		if phase.staged.as_ref().is_some_and(Staged::complete) {
			let staged = phase.staged.take();
			let answers = staged.map_or(Err(Failed::Malformed), |staged| staged.finish().map_err(|_| Failed::Malformed));
			self.end_phase(answers);
			return true;
		}
		let asked = phase.asked;
		if now >= phase.deadline {
			self.end_phase(Err(if asked { Failed::Expired } else { Failed::NotAsked }));
			return true;
		}
		if !asked && let (Fetched::Here(policy), Fetched::Here(volume)) = (phase.policy, phase.volume) {
			// THE POLICY FIRST, and its tag even where there is none to send: DeviceManager decides what a boot without the
			// records does, and says so once.
			phase.asked = true;
			let deadline = phase.deadline;
			self.out.post(manager, b"POLICYTREE", policy, deadline);
			self.out.post(manager, b"DRIVERS", volume, deadline);
			return true;
		}
		false
	}

	// One answer of DeviceManager's.
	pub(super) fn phase_answer(&mut self, bytes: &[u8], handles: Vec<u64>) {
		let Some(staged) = self.phase.as_mut().and_then(|phase| phase.staged.as_mut()) else {
			io::close_all(&handles);
			return;
		};
		// ONE CHANNEL AT MOST TRAVELS WITH AN ANSWER, and one that was not taken is closed here.
		let taken = match *handles.as_slice() {
			[] => staged.take(bytes, 0),
			[handle] => staged.take(bytes, handle),
			_ => Err(Failed::Malformed),
		};
		if let Err(failed) = taken {
			io::close_all(&handles);
			self.end_phase(Err(failed));
		}
	}

	// DeviceManager has gone.
	pub(super) fn phase_lost(&mut self) {
		if self.phase.is_some() {
			self.end_phase(Err(Failed::Closed));
		}
	}

	// THE DISKS THE MEDIA VOLUMES ARE GIVEN, chosen once and before any of them starts. Every offered disk leaves `offered`:
	// one that filled no role is closed, and all of them are where phase two gave no answer.
	fn end_phase(&mut self, driven: Result<Answers, Failed>) {
		let Some(phase) = self.phase.take() else { return };
		if let Some(staged) = phase.staged
			&& let Err(channels) = staged.finish()
		{
			io::close_all(&channels);
		}
		// WHAT WAS FETCHED AND NEVER SENT: one still on its way is closed as it arrives.
		if !phase.asked {
			for fetched in [phase.policy, phase.volume] {
				if let Fetched::Here(handle) = fetched {
					io::close_all(&[handle]);
				}
			}
		}
		match driven {
			Ok(answers) => {
				self.media = phase_two::choose(&mut self.offered, &self.formats, &answers.excluded, MediaFormats { fat: FORMAT_FAT, iso: FORMAT_ISO9660, udf: FORMAT_UDF }, |handle| {
					close(handle);
				});
				self.facts = Facts { blk: self.facts.blk, net: answers.net, gpu: answers.gpu, snd: answers.snd, input: answers.input, usb: answers.usb };
				self.keys = answers.keys;
				self.trusted_keys = answers.trusted_keys;
			}
			Err(failed) => {
				io::close_all(&core::mem::take(&mut self.offered));
				print(alloc::format!("ServiceManager: the drivers on the system volume gave no complete answer - {}; no media volume is given a disk\n", roles::text(failed.reason())).as_bytes());
			}
		}
	}

	// ---- the errands' answers -------------------------------------------------------

	// Whether `ticket` was one of these.
	pub(super) fn errand_answered(&mut self, ticket: Ticket, ended: Ended) -> bool {
		let Some(at) = self.errands.out.iter().position(|(held, _, _)| *held == ticket) else { return false };
		let (_, errand, reads) = self.errands.out.swap_remove(at);
		let connection = match ended {
			Ended::Answered { bytes, handles } => connection_of(reads, bytes, handles),
			Ended::Unsent | Ended::Unanswered => Err(service_logic::start_failure::StartFailure::transient("it was not answered in time")),
		};
		let handle = *connection.as_ref().unwrap_or(&0);
		let manager = self.set.at(b"device_manager").map_or(0, |(_, channel)| channel);
		match errand {
			Errand::PolicyTree | Errand::Volume => match self.phase.as_mut().filter(|phase| !phase.asked) {
				Some(phase) if errand == Errand::PolicyTree => phase.policy = Fetched::Here(handle),
				Some(phase) => phase.volume = Fetched::Here(handle),
				None => io::close_all(&[handle]),
			},
			Errand::Journal => {
				if let Err(failure) = connection {
					print(alloc::format!("ServiceManager: log_service: the journal stays in memory - {JOURNAL_DIRECTORY}: {}\n", failure.why).as_bytes());
				}
				self.restore.keep_journal(handle);
				self.release_journal();
			}
			Errand::Reserve(scope) => match connection {
				Ok(client) => self.scopes.keep(scope, client),
				Err(failure) => {
					let now = clock();
					// WITHIN THE BOOT WINDOW AND NO LONGER: PermissionManager's start waits for these, and the endpoint they are
					// opened on is its alone from then on. ONE REFUSED FOR GOOD is not asked for again, and holds up neither of the
					// others.
					let end = self.boot_deadline();
					let refused = failure.class == Class::Permanent;
					if refused {
						self.scopes.refuse(scope);
					} else {
						self.reservations.over = end == 0 || now.saturating_add(RESERVE_RETRY_TICKS) >= end;
						self.reservations.retry_at = if self.reservations.over { 0 } else { now.saturating_add(RESERVE_RETRY_TICKS) };
					}
					if refused || self.reservations.over {
						print(alloc::format!("ServiceManager: {}: no client could be opened for it - {}\n", scope.path(), failure.why).as_bytes());
					}
				}
			},
			// The far end of the registry channel ProcessService already holds goes to the agent beside its launcher: each side
			// is connected without either having had to wait for the other.
			Errand::Launcher => {
				if handle != 0 {
					self.out.post(manager, b"DEVPERM", handle, 0);
				}
				let registry = core::mem::take(&mut self.registry);
				if registry != 0 {
					self.out.post(manager, b"DEVREG", registry, 0);
				}
			}
			Errand::Acpi => match connection {
				Ok(client) => self.out.post(manager, b"ACPI", client, 0),
				Err(failure) => print(alloc::format!("ServiceManager: the ACPI service's admin root minted no connection - {}\n", failure.why).as_bytes()),
			},
			Errand::Freezer => match connection {
				Ok(client) => self.sleeper.keep_process(client),
				Err(failure) => print(alloc::format!("ServiceManager: no connection to freeze the applications on - {}\n", failure.why).as_bytes()),
			},
		}
		true
	}

	// ---- the directories --------------------------------------------------------------

	// OPENED ONCE THE WRITES ARE FREE, and before anybody else speaks on the endpoint they are opened on. One at a time: a
	// failure of one is a reason not to ask for the next yet.
	pub(super) fn drive_reservations(&mut self, now: u64) -> bool {
		if self.shutting_down || self.verdict_owed || self.reservations.over || now < self.reservations.retry_at || self.errands.is_out(|errand| matches!(errand, Errand::Reserve(_))) {
			return false;
		}
		let admin = self.set.at(b"storage_service").map_or(0, |_| self.kept.end_of(b"storage_service", CAP_ADMIN));
		let Some(scope) = self.scopes.missing().filter(|_| admin != 0) else { return false };
		self.reservations.retry_at = 0;
		self.send_errand(Errand::Reserve(scope), open_directory(admin, scope.path(), true, b"", None));
		true
	}

	// Whether something a later first start relies on is still being opened.
	pub(super) fn is_reserving(&self) -> bool {
		if self.set.at(b"storage_service").is_none() {
			return false;
		}
		self.errands.is_out(|errand| matches!(errand, Errand::Reserve(_) | Errand::Journal)) || (!self.verdict_owed && !self.reservations.over && self.scopes.missing().is_some())
	}
}
