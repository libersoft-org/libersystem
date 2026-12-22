//! THE SYSTEM AROUND SERVICEMANAGER: every service of the manifest as a small program that takes its roles in the order the
//! manifest gives them, reports, and answers what is asked of it - and does any of that late, wrongly or not at all where a
//! scenario's `Script` says so.
//!
//! ONE PROGRAM FOR EVERY SERVICE. What a scenario is about is what the supervisor does when a service fails to do its part,
//! so what each one really does behind its roots is left out, and only what the supervisor itself asks for is answered.

use super::kernel::{Kernel, OUTSIDE, Pid, SUPERVISOR};
use super::{CAP_CONFIG, CAP_STORAGE, MANIFEST, N, PROBE_NAME, ROLES, Role, RoleKind};
use abi::*;
use proto::system::{DriversSuspended, Entry, Error, HibernationStatus, ResourceLimits, WakeReason, Woke};
use proto::system::{application_freeze, config, device_sleep, hibernation_area, hibernation_image, hibernation_restore, log, network, permission, platform_sleep, process, provider_catalogue_admin, sleep_entry, sleep_notice, system_power, tpm_admin, volume, volume_admin};
use service_logic::driver_settings::{DriverSettings, applied};
use service_logic::start_failure::Class;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use wire::{Reader, Sink, VecWriter};

thread_local! {
	static WORLD: RefCell<World> = RefCell::new(World::new());
}

/// Look at the world, or change it. Never from within itself: a syscall of the supervisor's needs it too.
pub fn world<T>(what: impl FnOnce(&mut World) -> T) -> T {
	WORLD.with_borrow_mut(what)
}

// WHAT THE RUNTIME CALLS where the real one traps into the kernel.
#[unsafe(no_mangle)]
unsafe extern "Rust" fn supervision_syscall(number: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
	world(|world| match unsafe { world.k.syscall(number, a0, a1, a2, a3) } {
		Some(result) => result,
		None if number == SYS_WAIT => world.wait(&[a0], a1) as u64,
		None => world.wait(unsafe { core::slice::from_raw_parts(a0 as *const u64, a1 as usize) }, a2) as u64,
	})
}

/// How a start's report comes.
#[derive(Clone, Copy)]
pub enum Report {
	/// So many ticks after the last role.
	In(u64),
	Never,
	/// The typed failure, and the program ends.
	Fails(Class, &'static str),
	/// It ends without a word.
	Ends,
	Says(&'static [u8]),
}

/// What becomes of a request.
#[derive(Clone, Copy)]
pub enum How {
	Now,
	/// Done at once, and answered so many ticks later.
	In(u64),
	/// Read, and neither done nor answered.
	Never,
	/// Done, and never answered.
	Lost,
	Refused(Error),
	/// Not even taken: the channel it would come on is full. For the release of a launch alone.
	Stalled,
}

/// How one service behaves from its next start on.
#[derive(Clone)]
pub struct Script {
	pub report: Report,
	/// How many role messages it reads before it stops reading.
	pub takes: usize,
	/// By what is asked - `mint`, `launch config_service`, `set` - and everything not named is answered at once.
	pub how: Vec<(String, How)>,
	/// From SIG_KILL to its end; `None` never ends.
	pub dies_in: Option<u64>,
	/// How long it is up before it crashes by itself.
	pub lives: Option<u64>,
}

impl Default for Script {
	fn default() -> Script {
		Script { report: Report::In(0), takes: usize::MAX, how: Vec::new(), dies_in: Some(0), lives: None }
	}
}

impl Script {
	pub fn reports(report: Report) -> Script {
		Script { report, ..Script::default() }
	}

	pub fn asked(what: &str, how: How) -> Script {
		Script { how: vec![(String::from(what), how)], ..Script::default() }
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
	Roles,
	Waiting(u64),
	Up,
	// Alive, and reading nothing.
	Hung,
}

// One channel it answers on.
struct Face {
	tag: String,
	handle: u64,
	// Launches it was asked for on this connection and has not let run: they go with it.
	prepared: Vec<Pid>,
}

struct Later {
	at: u64,
	on: u64,
	bytes: Vec<u8>,
	handles: Vec<u64>,
}

/// An answer to something a scenario had this service ask.
#[derive(Debug)]
pub struct Heard {
	pub at: u64,
	pub bytes: Vec<u8>,
	pub handles: Vec<u64>,
}

pub struct Service {
	pub name: String,
	program: String,
	row: Option<usize>,
	pub boot: u64,
	stage: Stage,
	slot: usize,
	taken: usize,
	probes: usize,
	probes_left: usize,
	// It serves a copy of the volume in memory.
	in_memory: bool,
	pub script: Script,
	pub roles: Vec<(String, u64)>,
	faces: Vec<Face>,
	later: Vec<Later>,
	// What found no room, in its order: a program that owes a message waits for it.
	unsent: VecDeque<Later>,
	/// The near end of every disk DeviceManager serves, and of every probe of one.
	pub blocks: Vec<u64>,
	pub probed: Vec<u64>,
	up_at: u64,
	// The channels a scenario asked something on, and what came back there or on its control channel.
	pub asking: Vec<u64>,
	pub heard: Vec<Heard>,
	// Channels it was handed and only holds.
	kept: Vec<u64>,
	// ConfigService's hold on the storage: how often a write of its tree went through this instance.
	pub settings: Vec<DriverSettings>,
}

/// What SystemManager and whoever is at the machine see.
#[derive(Default)]
pub struct Outside {
	up: u64,
	power: u64,
	pub reports: Vec<String>,
	/// `reboot` and `off`, as they were asked for.
	pub powered: Vec<&'static str>,
	pub enter: Option<How>,
	later: Vec<Later>,
}

pub struct World {
	pub k: Kernel,
	services: BTreeMap<Pid, Service>,
	pub outside: Outside,
	/// One format for each disk DeviceManager finds: 5 is the one the system volume is served from.
	pub disks: Vec<u8>,
	/// Those of them an operator has turned off, by their place.
	pub excluded: Vec<usize>,
	/// Whether this machine's firmware is ACPI.
	pub acpi: bool,
	/// The configuration tree, which outlives every instance of its owner.
	pub store: BTreeMap<String, String>,
	/// The journal LogService kept: source and event.
	pub journal: Vec<(String, String)>,
	/// Everything that happened, in order.
	pub trace: Vec<(u64, String)>,
	pub limits: HashMap<String, ResourceLimits>,
	next: HashMap<String, VecDeque<Script>>,
	always: HashMap<String, Script>,
	still: u32,
}

// ---- the wire, by hand where one message is one field ------------------------------------

fn word(bytes: &[u8]) -> Option<u16> {
	bytes.first_chunk().map(|op| u16::from_le_bytes(*op))
}

fn done(request: &[u8], body: impl FnOnce(&mut VecWriter) -> Option<()>) -> Vec<u8> {
	let mut writer = VecWriter::new();
	writer.raw(&request[2..6]).unwrap();
	writer.u8(1).unwrap();
	body(&mut writer).unwrap();
	writer.into_inner().unwrap()
}

fn refused(request: &[u8], error: Error) -> Vec<u8> {
	let mut writer = VecWriter::new();
	writer.raw(&request[2..6]).unwrap();
	writer.u8(0).unwrap();
	error.write(&mut writer).unwrap();
	writer.into_inner().unwrap()
}

fn nothing(_: &mut VecWriter) -> Option<()> {
	Some(())
}

// The place a channel in an answer has among its bytes.
fn channel_in(writer: &mut VecWriter) -> Option<()> {
	writer.u32(0)
}

// The services that read their roles through `rt::receive_roles`, which holds each to the rights its kind may have. The
// others read by hand.
const USES_THE_COMMON_READER: [&str; 23] = [
	"acpi_service",
	"admin_service",
	"bluetooth_bond_store",
	"bluetooth_service",
	"bmc_service",
	"brightness_policy",
	"camera_service",
	"device_service",
	"font_catalogue",
	"hibernation_service",
	"log_service",
	"media_import_service",
	"midi_service",
	"modem_service",
	"power_service",
	"processor_power_service",
	"session_service",
	"smartcard_service",
	"spool_service",
	"time_service",
	"tpm_service",
	"typec_service",
	"watchdog_service",
];

fn name_of(row: usize) -> String {
	String::from_utf8(MANIFEST[row].name.to_vec()).unwrap()
}

impl Service {
	// `program` STARTED, and which row of the manifest it is: said by its program where one row runs it, and by its first
	// role where several do.
	fn new(program: &str, world: &mut World) -> Service {
		let program = program.strip_suffix(".lsexe").unwrap_or(program);
		let mut service = Service { name: String::from(program), program: String::from(program), row: None, boot: 0, stage: Stage::Roles, slot: 0, taken: 0, probes: 0, probes_left: 0, in_memory: false, script: Script::default(), roles: Vec::new(), faces: Vec::new(), later: Vec::new(), unsent: VecDeque::new(), blocks: Vec::new(), probed: Vec::new(), up_at: 0, asking: Vec::new(), heard: Vec::new(), kept: Vec::new(), settings: Vec::new() };
		let rows: Vec<usize> = (0..N).filter(|&row| MANIFEST[row].program == program.as_bytes()).collect();
		match rows.as_slice() {
			[row] => service.is_row(*row, world),
			[] if program.as_bytes() == PROBE_NAME => service.script = world.script_for(program),
			// ONE OF SEVERAL, and nobody's name yet.
			_ => service.name = format!("one of {program}"),
		}
		service
	}

	fn is_row(&mut self, row: usize, world: &mut World) {
		self.row = Some(row);
		self.name = name_of(row);
		self.script = world.script_for(&self.name);
	}

	fn plan(&self) -> &'static [Role] {
		self.row.map_or(&[], |row| ROLES[row])
	}

	fn how(&self, what: &str) -> How {
		let find = |wanted: &str| self.script.how.iter().find(|(asked, _)| asked == wanted).map(|(_, how)| *how);
		find(what).or_else(|| find(what.split(' ').next()?)).unwrap_or(How::Now)
	}

	pub fn role(&self, tag: &str) -> u64 {
		self.roles.iter().rev().find(|(held, _)| held == tag).map_or(0, |(_, handle)| *handle)
	}

	/// From now on `what` is answered like this.
	pub fn answers(&mut self, what: &str, how: How) {
		self.script.how.retain(|(asked, _)| asked != what);
		self.script.how.push((String::from(what), how));
	}

	fn wake_at(&self) -> Option<u64> {
		let mut wake = self.later.iter().map(|later| later.at).min();
		let mut also = |at: u64| wake = Some(wake.map_or(at, |wake| wake.min(at)));
		if let Stage::Waiting(until) = self.stage {
			also(until);
		}
		if let (Stage::Up, Some(lives)) = (self.stage, self.script.lives) {
			also(self.up_at + lives);
		}
		wake
	}

	// ---- its start -------------------------------------------------------------------

	// Whatever it can do now. Whether it did anything.
	fn run(&mut self, w: &mut World, me: Pid) -> bool {
		if self.boot == 0 {
			self.boot = w.k.bootstrap(me);
			w.k.dies_in(me, self.script.dies_in);
		}
		let mut moved = self.answer_late(w, me);
		while let Some(next) = self.unsent.front() {
			if w.k.send(me, next.on, &next.bytes, &next.handles) == ERR_WOULD_BLOCK {
				return moved;
			}
			self.unsent.pop_front();
			moved = true;
		}
		match self.stage {
			Stage::Hung => return moved,
			Stage::Roles => {
				while self.stage == Stage::Roles && !w.k.has_ended(me) && self.take_role(w, me) {
					moved = true;
				}
				return moved;
			}
			Stage::Waiting(until) if w.k.now < until => return moved,
			Stage::Waiting(_) => {
				self.report(w, me);
				return true;
			}
			Stage::Up => {}
		}
		if self.script.lives.is_some_and(|lives| w.k.now >= self.up_at + lives) {
			w.say(format!("crash {}", self.name));
			w.k.end(me);
			return true;
		}
		moved | self.serve(w, me)
	}

	fn take_role(&mut self, w: &mut World, me: Pid) -> bool {
		if self.slot == self.plan().len() && self.probes_left == 0 && (self.row.is_some() || self.program.as_bytes() == PROBE_NAME) {
			return self.has_its_roles(w);
		}
		if self.taken >= self.script.takes {
			return false;
		}
		let (bytes, handles) = match w.k.receive(me, self.boot) {
			Ok(message) => message,
			Err(ERR_WOULD_BLOCK) => return false,
			// WHOEVER STARTED IT HAS GONE, and so does it.
			Err(_) => {
				w.k.end(me);
				return true;
			}
		};
		self.taken += 1;
		if self.row.is_none() {
			let of = |row: usize| ROLES[row].first().is_some_and(|role| bytes.starts_with(role.tag) || (role.tag == b"BLOCK" && bytes.starts_with(b"LIVEVOL")));
			let Some(row) = (0..N).find(|&row| MANIFEST[row].program == self.program.as_bytes() && of(row)) else {
				w.k.faults.push(format!("{} was started with {:?}, which opens no plan of its", self.program, String::from_utf8_lossy(&bytes)));
				w.k.end(me);
				return true;
			};
			self.is_row(row, w);
			w.k.dies_in(me, self.script.dies_in);
		}
		if self.probes_left > 0 {
			assert!(bytes == b"PROBE", "{} was owed a probe", self.name);
			self.probes_left -= 1;
			self.kept.extend(handles);
			return true;
		}
		// ONE ROLE COMES ANY NUMBER OF TIMES, NONE AMONG THEM: a node for each component that runs.
		if self.plan()[self.slot].tag == b"NODE" {
			if bytes.starts_with(b"NODE") {
				self.roles.push((String::from_utf8_lossy(&bytes[4..]).lines().next().unwrap_or_default().into(), 0));
				self.kept.extend(handles);
				return true;
			}
			self.slot += 1;
		}
		let role = &self.plan()[self.slot];
		let tag = if role.tag == b"BLOCK" && bytes.starts_with(b"LIVEVOL") { b"LIVEVOL" } else { role.tag };
		if !bytes.starts_with(tag) {
			w.k.faults.push(format!("{} was sent {:?} where {:?} is due", self.name, String::from_utf8_lossy(&bytes), String::from_utf8_lossy(tag)));
		}
		self.slot += 1;
		let handle = handles.first().copied().unwrap_or(0);
		self.judge(w, role, handle);
		if role.tag == b"BLOCK" {
			self.probes = u32::from_le_bytes(*bytes.last_chunk().unwrap()) as usize;
			self.probes_left = self.probes;
			self.in_memory = tag == b"LIVEVOL";
		}
		// THE HOLD ON THE WRITES IS A DISK'S: the instance that serves a copy never takes this one.
		if role.tag == b"HIBERNATION" && self.in_memory {
			w.k.close(me, handle);
			return true;
		}
		// SOME READ LIKE ROOTS AND ARE CLIENTS' ENDS: the supervisor answers on them.
		let asks_on_it = role.tag == b"SUPERVISOR" || (role.tag == b"ADMIN" && matches!(self.name.as_str(), "shell" | "console_service"));
		if role.kind == RoleKind::ServeRoot && !asks_on_it && handle != 0 {
			self.faces.push(Face { tag: String::from_utf8_lossy(role.tag).into(), handle, prepared: Vec::new() });
		}
		self.roles.push((String::from_utf8_lossy(role.tag).into(), handle));
		true
	}

	// WHAT `rt::receive_roles` REFUSES A START FOR, by the same numbers.
	fn judge(&self, w: &mut World, role: &Role, handle: u64) {
		let kind = match role.kind {
			RoleKind::ServeRoot => rt::RoleKind::ServeRoot,
			RoleKind::Client => rt::RoleKind::Client,
			RoleKind::Factory => rt::RoleKind::Factory,
			RoleKind::Privilege => rt::RoleKind::Privilege,
			RoleKind::Package => rt::RoleKind::Package,
			RoleKind::Device => rt::RoleKind::Device,
			RoleKind::Payload => rt::RoleKind::Payload,
		};
		let tag = String::from_utf8_lossy(role.tag);
		if handle == 0 {
			// THE SYSTEM VOLUME'S OWN BLOCK CHANNEL IS EMPTY where the probes that follow it are what it is found among.
			if role.required && role.kind != RoleKind::Payload && role.tag != b"BLOCK" {
				w.k.faults.push(format!("{} was sent {tag} without what it carries", self.name));
			}
			return;
		}
		let rights = w.k.rights(handle);
		if rights & kind.required_rights() != kind.required_rights() {
			w.k.faults.push(format!("{} was sent {tag} with fewer rights than it needs", self.name));
		}
		let checks = USES_THE_COMMON_READER.contains(&self.name.as_str());
		let allowed = kind.maximum_rights();
		if checks && !role.handed_on && allowed != 0 && rights & !allowed != 0 {
			w.k.faults.push(format!("{} was sent {tag} with more rights than it may have", self.name));
		}
	}

	fn has_its_roles(&mut self, w: &mut World) -> bool {
		match self.script.report {
			Report::Never => {
				self.stage = Stage::Hung;
				w.say(format!("silent {}", self.name));
			}
			Report::In(ticks) => self.stage = Stage::Waiting(w.k.now + ticks),
			_ => self.stage = Stage::Waiting(w.k.now),
		}
		true
	}

	fn report(&mut self, w: &mut World, me: Pid) {
		let boot = self.boot;
		let mut text: Vec<u8> = match self.script.report {
			Report::Fails(class, why) => {
				let mut message = [0u8; abi::boot_report::FAILURE_BYTES];
				let length = abi::boot_report::write_failure(&mut message, class, b"start", why.as_bytes());
				w.k.send(me, boot, &message[..length], &[]);
				w.k.end(me);
				return;
			}
			Report::Ends => {
				w.k.end(me);
				return;
			}
			Report::Says(bytes) => bytes.to_vec(),
			_ if self.name.as_bytes() == PROBE_NAME => b"WatchdogProbe: online".to_vec(),
			_ => format!("{}: online", self.program).into_bytes(),
		};
		w.say(format!("up {}", self.name));
		self.stage = Stage::Up;
		self.up_at = w.k.now;
		match self.name.as_str() {
			"storage_service" => {
				text.push(0);
				text.extend((0..self.probes).map(|at| w.disks.get(at).copied().unwrap_or(1)));
				if let How::Never = self.how("table") {
					text.pop();
				}
				w.k.send(me, boot, &text, &[]);
			}
			"device_manager" => self.report_disks(w, me, text),
			"acpi_service" => {
				let text: &[u8] = if w.acpi { b"AcpiService: online - instance 1" } else { b"AcpiService: online - no tables" };
				w.k.send(me, boot, text, &[]);
			}
			_ => {
				w.k.send(me, boot, &text, &[]);
				// NO IMAGE IS RESTORED, which the first instance of a boot says and the boot waits for.
				if self.name == "hibernation_service" && self.does("continue") {
					let on = self.role("RESTORE");
					let mut request = hibernation_restore::OP_BOOT_CONTINUES.to_le_bytes().to_vec();
					request.extend_from_slice(&1u32.to_le_bytes());
					w.k.send(me, on, &request, &[]);
					self.asking.push(on);
				}
				let owed = if self.name == "permission_manager" { 9 } else { usize::from(self.name == "resource_manager") };
				// THE SECOND OF THEM AND THEN NOTHING, or the rest only later.
				let at_once = if let How::Now = self.how("proofs") { owed } else { owed.min(2) };
				for _ in 0..at_once {
					w.k.send(me, boot, b"a proof", &[]);
				}
				if let How::In(ticks) = self.how("proofs") {
					self.later.extend((at_once..owed).map(|_| Later { at: w.k.now + ticks, on: boot, bytes: b"a proof".to_vec(), handles: Vec::new() }));
				}
			}
		}
	}

	fn report_disks(&mut self, w: &mut World, me: Pid, text: Vec<u8>) {
		let count = w.disks.len();
		let mut far = |nears: &mut Vec<u64>| {
			let (near, far) = w.k.channel(me).unwrap();
			nears.push(near);
			far
		};
		let blocks: Vec<u64> = (0..count).map(|_| far(&mut self.blocks)).collect();
		let probes: Vec<u64> = (0..count).map(|_| far(&mut self.probed)).collect();
		let mut counted = b"BLOCKS".to_vec();
		counted.extend_from_slice(&(count as u32).to_le_bytes());
		w.k.send(me, self.boot, &text, &blocks[..count.min(1)]);
		// ITS DRIVERS RUN BEFORE IT HAS SAID ALL IT OWES, each in the Domain it was started in.
		let (task, driver) = w.k.load(me, "a driver", me, 0);
		w.k.start(driver);
		self.kept.push(task);
		if let How::Never = self.how("disks") {
			return;
		}
		let mut owe = |bytes: &[u8], handles: Vec<u64>| self.unsent.push_back(Later { at: 0, on: self.boot, bytes: bytes.to_vec(), handles });
		owe(&counted, Vec::new());
		blocks.iter().skip(1).for_each(|block| owe(b"BLOCK", vec![*block]));
		probes.iter().for_each(|probe| owe(b"PROBE", vec![*probe]));
	}

	// ---- what it answers -------------------------------------------------------------

	fn answer_late(&mut self, w: &mut World, me: Pid) -> bool {
		let now = w.k.now;
		let mut due: Vec<Later> = self.later.extract_if(.., |later| later.at <= now).collect();
		due.sort_by_key(|later| later.at);
		let moved = !due.is_empty();
		for later in due {
			self.send(w, me, later.on, &later.bytes, &later.handles);
		}
		moved
	}

	fn send(&mut self, w: &mut World, me: Pid, on: u64, bytes: &[u8], handles: &[u64]) {
		if !w.k.holds(me, on) || w.k.send(me, on, bytes, handles) != 0 {
			handles.iter().for_each(|&handle| w.k.close(me, handle));
		}
	}

	// ANSWERED AS THE SCRIPT SAYS. What the answer carries goes with it or is closed.
	fn answer(&mut self, w: &mut World, me: Pid, what: &str, on: u64, request: &[u8], bytes: Vec<u8>, handles: Vec<u64>) {
		match self.how(what) {
			How::Now => self.send(w, me, on, &bytes, &handles),
			How::In(ticks) => self.later.push(Later { at: w.k.now + ticks, on, bytes, handles }),
			How::Never | How::Lost | How::Stalled => handles.iter().for_each(|&handle| w.k.close(me, handle)),
			How::Refused(error) => {
				handles.iter().for_each(|&handle| w.k.close(me, handle));
				// A REFUSED MINT IS AN EMPTY ANSWER: the reserved request has no other.
				let bytes = if word(request) == Some(CONNECT_OP) { Vec::new() } else { refused(request, error) };
				self.send(w, me, on, &bytes, &[]);
			}
		}
	}

	// Whether a request that changes something changes it.
	fn does(&self, what: &str) -> bool {
		!matches!(self.how(what), How::Never | How::Refused(_) | How::Stalled)
	}

	fn serve(&mut self, w: &mut World, me: Pid) -> bool {
		let mut moved = false;
		for on in self.asking.clone() {
			while let Ok((bytes, handles)) = w.k.receive(me, on) {
				self.heard.push(Heard { at: w.k.now, bytes, handles });
				moved = true;
			}
		}
		loop {
			match w.k.receive(me, self.boot) {
				Ok((bytes, handles)) => {
					moved = true;
					self.control(w, me, &bytes, handles);
					if self.stage != Stage::Up || w.k.has_ended(me) {
						return true;
					}
				}
				Err(ERR_WOULD_BLOCK) => break,
				Err(_) => {
					w.k.end(me);
					return true;
				}
			}
		}
		let mut at = 0;
		while at < self.faces.len() {
			let (tag, on) = (self.faces[at].tag.clone(), self.faces[at].handle);
			match w.k.receive(me, on) {
				Ok((bytes, handles)) => {
					moved = true;
					self.asked(w, me, at, &tag, on, &bytes, handles);
				}
				Err(ERR_WOULD_BLOCK) => at += 1,
				// WHAT A LAUNCHER PREPARED AND DID NOT LET RUN GOES WITH IT.
				Err(_) => {
					let face = self.faces.remove(at);
					for pid in face.prepared {
						w.say(format!("abandon {}", w.k.name(pid)));
						w.k.end(pid);
					}
					w.k.close(me, on);
					moved = true;
				}
			}
		}
		moved
	}

	// A MESSAGE ON ITS CONTROL CHANNEL.
	fn control(&mut self, w: &mut World, me: Pid, bytes: &[u8], handles: Vec<u64>) {
		let on = self.boot;
		if matches!(bytes, b"OK" | b"DENIED" | b"DOWN") {
			self.heard.push(Heard { at: w.k.now, bytes: bytes.to_vec(), handles });
			// THE CANARY'S OWN CHECK: a name it may resolve, and one it may not.
			if self.program.as_bytes() == PROBE_NAME && self.heard.len() == 2 {
				let both = self.heard.iter().any(|heard| heard.bytes == b"OK") && self.heard.iter().any(|heard| heard.bytes == b"DENIED");
				self.send(w, me, on, if both { b"CONFIG-OK DENIED-OK" } else { b"CHECK-FAILED" }, &[]);
			}
			return;
		}
		if word(bytes) == Some(HEARTBEAT_OP) {
			self.send(w, me, on, b"PONG", &[]);
			return;
		}
		let name = self.name.clone();
		match (name.as_str(), bytes) {
			("log_service", _) if word(bytes) == Some(CONNECT_OP) => return self.mint(w, me, "journal", on, bytes),
			("log_service", b"FLUSH") => return w.say("flush"),
			("log_service", b"STORAGE") => {
				w.say("journal on the volume");
				self.kept.extend(handles);
				return;
			}
			("watchdog_probe", b"CRASH") => {
				w.k.end(me);
				return;
			}
			("watchdog_probe", b"CHECK") => {
				for name in [CAP_CONFIG, CAP_STORAGE] {
					let mut request = RESOLVE_OP.to_le_bytes().to_vec();
					request.extend_from_slice(name);
					w.k.send(me, on, &request, &[]);
				}
				return;
			}
			("watchdog_probe", b"HANG") => {
				self.stage = Stage::Hung;
				return;
			}
			("device_manager", b"DRIVERS") => {
				self.kept.extend(handles);
				if self.does("drivers") {
					self.phase_two(w, me);
				}
				return;
			}
			("device_manager", b"STOP") => {
				w.say("device_manager stop");
				return self.answer(w, me, "stop", on, bytes, b"DeviceManager: stopped".to_vec(), Vec::new());
			}
			("device_manager", _) if bytes.starts_with(b"RESTARTCFG") => {
				let settings = DriverSettings::decode(bytes).expect("a set of driver settings that reads");
				let revision = settings.revision;
				w.say(format!("driver settings {revision}"));
				if self.does("settings") {
					self.settings.push(settings);
				}
				let reply = handles[0];
				self.kept.push(reply);
				return self.answer(w, me, "settings", reply, &[0; 6], applied(revision), Vec::new());
			}
			("device_manager", _) if [&b"POLICY"[..], b"POLICYCFG", b"POLICYTREE", b"DEVPERM", b"DEVREG", b"ACPI"].contains(&bytes) || bytes.starts_with(driver_binding::SystemRoot::TAG) => {
				w.say(format!("{name} took {}", String::from_utf8_lossy(bytes)));
				// ONE OF THEM IS A ROOT TO ANSWER ON, and the others lead to somebody else.
				match bytes {
					b"POLICY" => self.faces.push(Face { tag: String::from("POLICY"), handle: handles[0], prepared: Vec::new() }),
					_ => self.kept.extend(handles),
				}
				return;
			}
			_ => {}
		}
		assert!(bytes.len() >= 6, "{name} was sent {:?}", String::from_utf8_lossy(bytes));
		let (what, body): (&str, Vec<u8>) = match word(bytes) {
			Some(sleep_notice::OP_ANNOUNCE) => ("announce", done(bytes, nothing)),
			Some(sleep_notice::OP_HOLD_WRITES) => ("hold", done(bytes, nothing)),
			Some(sleep_notice::OP_RELEASE_WRITES) => ("release writes", done(bytes, nothing)),
			Some(sleep_notice::OP_RESUMED) => ("resumed", done(bytes, nothing)),
			Some(device_sleep::OP_CHECK) => ("check", done(bytes, |writer| writer.u16(0))),
			Some(device_sleep::OP_SUSPEND) => ("suspend", done(bytes, |writer| DriversSuspended { failed: String::new(), why: String::new(), wake_nodes: Vec::new(), awake_by_ms: 0 }.write(writer))),
			Some(device_sleep::OP_RESUME | device_sleep::OP_RESUME_FOR_IMAGE) => ("resume", done(bytes, |writer| writer.u16(0))),
			Some(device_sleep::OP_STOP_ALL) => ("stop-all", done(bytes, |writer| writer.u16(0))),
			Some(platform_sleep::OP_PREPARE) => ("prepare", done(bytes, nothing)),
			Some(platform_sleep::OP_WAKE) => ("wake", done(bytes, nothing)),
			Some(hibernation_image::OP_STATUS) => ("image", done(bytes, |writer| HibernationStatus { set_up: true, why: String::new(), partition_bytes: 0, memory_bytes: 0, last_image: String::from("none") }.write(writer))),
			Some(proto::system::shutdown_notice::OP_PREPARE) => ("shutdown notice", done(bytes, nothing)),
			other => panic!("{name} was sent a request nobody knows: {other:?}"),
		};
		w.say(format!("{name} {what}"));
		self.answer(w, me, what, on, bytes, body, Vec::new());
	}

	fn phase_two(&mut self, w: &mut World, me: Pid) {
		let on = self.boot;
		let mut say = |bytes: &[u8]| self.answer(w, me, "drivers", on, &[0; 6], bytes.to_vec(), Vec::new());
		for fact in [&b"NET\0"[..], b"GPU\0", b"SND\0", b"INPUT\0", b"USB\0", b"INPUT2\0", b"KEYS", b"TRUSTEDKEYS", b"USBBUS"] {
			say(fact);
		}
		let disks = w.disks.len();
		let mut excluded = b"EXCLUDE".to_vec();
		excluded.extend((0..disks).map(|at| u8::from(w.excluded.contains(&at))));
		self.answer(w, me, "drivers", on, &[0; 6], excluded, Vec::new());
	}

	fn mint(&mut self, w: &mut World, me: Pid, tag: &str, on: u64, request: &[u8]) {
		let (near, far) = w.k.channel(me).unwrap();
		self.faces.push(Face { tag: String::from(tag), handle: near, prepared: Vec::new() });
		w.say(format!("{} mint {tag}", self.name));
		self.answer(w, me, &format!("mint {tag}"), on, request, Vec::new(), vec![far]);
	}

	// A REQUEST ON ONE OF ITS ROOTS, or on a connection of one.
	fn asked(&mut self, w: &mut World, me: Pid, at: usize, tag: &str, on: u64, bytes: &[u8], handles: Vec<u64>) {
		let name = self.name.clone();
		match word(bytes) {
			Some(HEARTBEAT_OP) => return self.send(w, me, on, b"PONG", &[]),
			Some(CONNECT_OP) => return self.mint(w, me, tag, on, bytes),
			_ => {}
		}
		let op = word(bytes).unwrap_or(0);
		let mut fields = Reader::new(&bytes[6..]);
		match (name.as_str(), tag, op) {
			("process_service", "SUPERVISE", process::OP_LAUNCH_PREPARED | process::OP_LAUNCH_PREPARED_LIMITED) => {
				let program = fields.string_lp().unwrap();
				let what = format!("launch {program}");
				if op == process::OP_LAUNCH_PREPARED_LIMITED {
					w.limits.insert(program.clone(), ResourceLimits::read(&mut fields).unwrap());
				}
				w.say(&what);
				if !self.does(&what) {
					handles.iter().for_each(|&handle| w.k.close(me, handle));
					return self.answer(w, me, &what, on, bytes, Vec::new(), Vec::new());
				}
				let (task, pid) = w.k.load(me, &program, SUPERVISOR, handles[0]);
				self.faces[at].prepared.push(pid);
				if let How::Stalled = self.how(&format!("release {program}")) {
					w.k.stall(me, on, true);
				}
				let koid = w.k.koid(pid);
				let reply = done(bytes, |writer| {
					writer.u32(0)?;
					writer.u64(koid)?;
					writer.bytes_lp(program.as_bytes())
				});
				self.answer(w, me, &what, on, bytes, reply, vec![task]);
			}
			("process_service", "SUPERVISE", process::OP_RELEASE) => {
				let pid = w.k.pid_of_koid(fields.u64().unwrap()).unwrap();
				let program = String::from(w.k.name(pid));
				let what = format!("release {program}");
				w.say(&what);
				let held = self.faces[at].prepared.iter().position(|&prepared| prepared == pid);
				let does = self.does(&what) && held.is_some();
				if does {
					self.faces[at].prepared.remove(held.unwrap());
					w.k.start(pid);
				}
				self.answer(w, me, &what, on, bytes, done(bytes, |writer| writer.boolean(does)), Vec::new());
			}
			("process_service", "SUPERVISE", application_freeze::OP_FREEZE | application_freeze::OP_THAW) => {
				let what = if op == application_freeze::OP_FREEZE { "freeze" } else { "thaw" };
				w.say(what);
				self.answer(w, me, what, on, bytes, done(bytes, nothing), Vec::new());
			}
			("storage_service", "ADMIN", volume_admin::OP_OPEN_DIRECTORY) => {
				let path = fields.string_lp().unwrap();
				self.hand_out(w, me, &format!("open {path}"), on, bytes, "directory");
			}
			("permission_manager", "SERVE", permission::OP_RUN) => {
				w.say("run");
				handles.iter().for_each(|&handle| w.k.close(me, handle));
				self.answer(w, me, "run", on, bytes, refused(bytes, Error::Denied), Vec::new());
			}
			(_, "SERVE", volume::OP_OPEN) if self.program == "storage_service" => self.answer(w, me, "read", on, bytes, refused(bytes, Error::NotFound), Vec::new()),
			("storage_service", "SERVE", volume::OP_MKDIR) => self.answer(w, me, "mkdir", on, bytes, done(bytes, nothing), Vec::new()),
			("storage_service", "HIBERNATION", hibernation_area::OP_VERDICT) => {
				w.say("the held writes let go");
				self.answer(w, me, "verdict", on, bytes, done(bytes, nothing), Vec::new());
			}
			("device_manager", "CATADMIN", provider_catalogue_admin::OP_OPEN_CONSUMER) => self.hand_out(w, me, "consumer", on, bytes, "consumer"),
			("network_service", "SERVE", network::OP_OPEN) => self.hand_out(w, me, "network", on, bytes, "network"),
			("tpm_service", "ADMIN", tpm_admin::OP_MINT) => {
				self.kept.extend(handles);
				self.hand_out(w, me, "seal", on, bytes, "seal");
			}
			("log_service", "journal", log::OP_EMIT) => {
				let entry = Entry::read(&mut fields).unwrap();
				if self.does("record") {
					w.journal.push((entry.source, entry.fields[0].value.clone()));
				}
				self.answer(w, me, "record", on, bytes, done(bytes, nothing), Vec::new());
			}
			("config_service", _, config::OP_GET) => {
				let key = fields.string_lp().unwrap();
				let reply = match w.store.get(&key) {
					Some(value) => done(bytes, |writer| writer.bytes_lp(value.as_bytes())),
					None => refused(bytes, Error::NotFound),
				};
				self.answer(w, me, &format!("get {key}"), on, bytes, reply, Vec::new());
			}
			("config_service", "RESTARTOWNER", config::OP_SET | config::OP_REMOVE) => {
				let key = fields.string_lp().unwrap();
				let value = (op == config::OP_SET).then(|| fields.string_lp().unwrap());
				let what = format!("{} {key}", if value.is_some() { "set" } else { "remove" });
				w.say(value.as_ref().map_or(what.clone(), |value| format!("{what} = {value}")));
				let mut reply = done(bytes, nothing);
				if self.does(&what) {
					match value {
						Some(value) => drop(w.store.insert(key, value)),
						None if w.store.remove(&key).is_none() => reply = refused(bytes, Error::NotFound),
						None => {}
					}
				}
				self.answer(w, me, &what, on, bytes, reply, Vec::new());
			}
			_ => panic!("{name} was asked operation {op} on {tag}"),
		}
	}

	fn hand_out(&mut self, w: &mut World, me: Pid, what: &str, on: u64, request: &[u8], tag: &str) {
		let (near, far) = w.k.channel(me).unwrap();
		self.faces.push(Face { tag: String::from(tag), handle: near, prepared: Vec::new() });
		w.say(format!("{} {what}", self.name));
		self.answer(w, me, what, on, request, done(request, channel_in), vec![far]);
	}
}

impl World {
	pub fn new() -> World {
		World { k: Kernel::new(), services: BTreeMap::new(), outside: Outside::default(), disks: vec![5, 4], excluded: Vec::new(), acpi: false, store: BTreeMap::new(), journal: Vec::new(), trace: Vec::new(), limits: HashMap::new(), next: HashMap::new(), always: HashMap::new(), still: 0 }
	}

	pub fn say(&mut self, what: impl AsRef<str>) {
		self.trace.push((self.k.now, String::from(what.as_ref())));
	}

	/// How often something happened.
	pub fn times(&self, what: &str) -> usize {
		self.trace.iter().filter(|(_, said)| said == what).count()
	}

	/// The tick something last happened at.
	pub fn last(&self, what: &str) -> Option<u64> {
		self.trace.iter().rev().find(|(_, said)| said == what).map(|(at, _)| *at)
	}

	// ---- the scripts ------------------------------------------------------------------

	/// The next start of `name` goes like this, and the one after that as before.
	pub fn once(&mut self, name: &str, script: Script) {
		self.next.entry(String::from(name)).or_default().push_back(script);
	}

	/// Every start of `name` from now on.
	pub fn always(&mut self, name: &str, script: Script) {
		self.always.insert(String::from(name), script);
	}

	fn script_for(&mut self, name: &str) -> Script {
		self.next.get_mut(name).and_then(VecDeque::pop_front).or_else(|| self.always.get(name).cloned()).unwrap_or_default()
	}

	// ---- the services -----------------------------------------------------------------

	/// The process of `name`'s newest instance that has not ended.
	pub fn pid(&self, name: &str) -> Option<Pid> {
		self.services.iter().rev().find(|(pid, service)| service.name == name && !self.k.has_ended(**pid)).map(|(pid, _)| *pid)
	}

	/// That instance.
	pub fn of(&mut self, name: &str) -> &mut Service {
		let pid = self.pid(name).unwrap_or_else(|| panic!("{name} does not run"));
		self.services.get_mut(&pid).unwrap()
	}

	/// Every instance of `name` that runs, one still dying among them.
	pub fn instances(&self, name: &str) -> usize {
		self.services.iter().filter(|(pid, service)| service.name == name && self.k.runs(**pid)).count()
	}

	/// How many processes called `name` have not ended, services or not.
	pub fn processes(&self, name: &str) -> usize {
		(0..).map_while(|pid| self.k.exists(pid).then_some(pid)).filter(|&pid| self.k.name(pid) == name && self.k.runs(pid)).count()
	}

	pub fn crash(&mut self, name: &str) {
		let pid = self.pid(name).unwrap_or_else(|| panic!("{name} does not run"));
		self.say(format!("crash {name}"));
		self.k.end(pid);
	}

	/// Whether `name` has no room for anything more on the root it serves as `tag`, or on its control channel.
	pub fn stall(&mut self, name: &str, tag: &str, full: bool) {
		let pid = self.pid(name).unwrap();
		let service = self.of(name);
		let on = if tag == "control" { service.boot } else { service.faces.iter().find(|face| face.tag == tag).unwrap_or_else(|| panic!("{name} serves no {tag}")).handle };
		self.k.stall(pid, on, full);
	}

	/// `name`, which had stopped reading its roles, reads the rest, and what it says finds room again.
	pub fn reads_on(&mut self, name: &str) {
		let pid = self.pid(name).unwrap();
		let service = self.of(name);
		service.script.takes = usize::MAX;
		let boot = service.boot;
		self.k.deepen(pid, boot, 64);
	}

	/// `name` asks the supervisor for `capability` again.
	pub fn resolve(&mut self, name: &str, capability: &[u8]) {
		let (pid, boot) = (self.pid(name).unwrap(), self.of(name).boot);
		let mut request = RESOLVE_OP.to_le_bytes().to_vec();
		request.extend_from_slice(capability);
		assert_eq!(self.k.send(pid, boot, &request, &[]), 0);
	}

	/// `name` sends `bytes` on `on`, which it holds, and hears what comes back.
	pub fn ask(&mut self, name: &str, on: u64, bytes: &[u8]) {
		let pid = self.pid(name).unwrap();
		assert_eq!(self.k.send(pid, on, bytes, &[]), 0, "{name} could not ask");
		let service = self.of(name);
		if !service.asking.contains(&on) {
			service.asking.push(on);
		}
	}

	pub fn ask_role(&mut self, name: &str, role: &str, bytes: &[u8]) {
		let on = self.of(name).role(role);
		assert!(on != 0, "{name} holds no {role}");
		self.ask(name, on, bytes);
	}

	/// What `name` has heard since this was last asked.
	pub fn heard(&mut self, name: &str) -> Vec<Heard> {
		core::mem::take(&mut self.of(name).heard)
	}

	// ---- the machine ------------------------------------------------------------------

	/// Start it: the channel ServiceManager is given, with the whole hand-off in it.
	pub fn boot(&mut self, window: u64, live: bool, selftest: bool) -> u64 {
		let mut programs: Vec<Vec<u8>> = (0..N).filter(|&row| MANIFEST[row].pinned).map(|row| MANIFEST[row].program.to_vec()).collect();
		programs.push(PROBE_NAME.to_vec());
		programs.iter_mut().for_each(|program| program.extend_from_slice(b".lsexe"));
		programs.sort();
		programs.dedup();
		let entries: Vec<(&[u8], &[u8])> = programs.iter().map(|program| (program.as_slice(), program.as_slice())).collect();
		let archive = abi::bootstrap::build_package(&entries).unwrap();
		let (up, bootstrap) = self.k.channel(OUTSIDE).unwrap();
		let (power, client) = self.k.channel(OUTSIDE).unwrap();
		(self.outside.up, self.outside.power) = (up, power);
		let mut package = b"PACKAGE".to_vec();
		package.extend_from_slice(&(archive.len() as u64).to_le_bytes());
		let archive = self.k.memory(OUTSIDE, archive);
		let volume = self.k.memory(OUTSIDE, vec![0; 16]);
		let words = |tag: &[u8], words: &[u64]| -> Vec<u8> { tag.iter().copied().chain(words.iter().flat_map(|word| word.to_le_bytes())).collect() };
		let boot_window = words(b"BOOTWIN", &[self.k.now + window, window]);
		let mut privileges = (0..4).map(|_| self.k.privilege(OUTSIDE)).collect::<Vec<_>>();
		let console = core::mem::take(&mut privileges);
		let messages: Vec<(Vec<u8>, Vec<u64>)> = vec![
			(package, vec![archive]),
			(if live { b"LIVEVOL".to_vec() } else { b"RAMDISK".to_vec() }, vec![volume]),
			(b"SYSPOWER".to_vec(), vec![client]),
			(vec![b'M', b'O', b'D', b'E', u8::from(selftest)], Vec::new()),
			(b"CONSOLECAPS".to_vec(), console),
			(boot_window, Vec::new()),
			(words(b"ROOTSEL", &[0, 0, 0]), Vec::new()),
		];
		for (bytes, handles) in messages {
			assert_eq!(self.k.send(OUTSIDE, up, &bytes, &handles), 0);
		}
		for tag in [&b"FIRMWARE"[..], b"CLOCKSRC", b"HIBERNATE", b"PROCPOWER", b"IDLELATENCY"] {
			let privilege = self.k.privilege(OUTSIDE);
			assert_eq!(self.k.send(OUTSIDE, up, tag, &[privilege]), 0);
		}
		self.k.adopt(bootstrap, SUPERVISOR);
		bootstrap
	}

	/// THE SUPERVISOR WAITS: everything else runs, and where nothing can, time passes.
	fn wait(&mut self, handles: &[u64], deadline: u64) -> i64 {
		assert!(handles.len() <= MAX_WAIT_HANDLES, "{} channels in one wait", handles.len());
		let from = self.k.now;
		self.run();
		loop {
			for (at, &handle) in handles.iter().enumerate() {
				match self.k.ready(SUPERVISOR, handle) {
					Ok(true) => return at as i64,
					Ok(false) => {}
					Err(error) => return error,
				}
			}
			if deadline != 0 && self.k.now >= deadline {
				// A SUPERVISOR THAT COMES BACK AND BACK AT ONE TICK is one that never sleeps.
				self.still = if self.k.now == from { self.still + 1 } else { 0 };
				assert!(self.still < 100_000, "the supervisor spins at tick {}\n{}", self.k.now, self.k.console);
				return ERR_TIMED_OUT;
			}
			if self.run() {
				continue;
			}
			let due = self.services.iter().filter(|(pid, _)| !self.k.has_ended(**pid) && !self.k.is_dying(**pid)).filter_map(|(_, service)| service.wake_at());
			let due = due.chain(self.k.next_end()).chain(self.outside.later.iter().map(|later| later.at)).chain((deadline != 0).then_some(deadline)).min();
			let Some(due) = due else { panic!("the supervisor sleeps for ever at tick {}, and nothing is coming\n{}", self.k.now, self.k.console) };
			self.k.now = self.k.now.max(due);
			self.still = 0;
			self.k.end_what_is_due();
		}
	}

	// One round of everybody. Whether anybody did anything.
	fn run(&mut self) -> bool {
		let mut moved = self.run_outside();
		let mut pid = OUTSIDE + 1;
		while self.k.exists(pid) {
			if self.k.runs(pid) && !self.k.is_dying(pid) {
				let mut service = match self.services.remove(&pid) {
					Some(service) => service,
					None if self.k.name(pid) == "a driver" => {
						pid += 1;
						continue;
					}
					None => {
						let program = String::from(self.k.name(pid));
						Service::new(&program, self)
					}
				};
				moved |= service.run(self, pid);
				self.services.insert(pid, service);
			}
			pid += 1;
		}
		moved
	}

	fn run_outside(&mut self) -> bool {
		let mut moved = false;
		let now = self.k.now;
		for later in self.outside.later.extract_if(.., |later| later.at <= now).collect::<Vec<_>>() {
			self.k.send(OUTSIDE, later.on, &later.bytes, &later.handles);
			moved = true;
		}
		let (up, power) = (self.outside.up, self.outside.power);
		while let Ok((bytes, _)) = self.k.receive(OUTSIDE, up) {
			moved = true;
			if !matches!(word(&bytes), Some(sleep_entry::OP_ENTER | sleep_entry::OP_OFF_HIBERNATED)) || bytes.len() < 6 || bytes.is_ascii() && bytes.len() > 20 {
				self.outside.reports.push(String::from_utf8_lossy(&bytes).into());
				continue;
			}
			self.say("the machine sleeps");
			let woke = done(&bytes, |writer| Woke { wake: WakeReason::Timer, detail: 0, slept: 0, cores: Vec::new() }.write(writer));
			match self.outside.enter.unwrap_or(How::Now) {
				How::Now => drop(self.k.send(OUTSIDE, up, &woke, &[])),
				How::In(ticks) => self.outside.later.push(Later { at: now + ticks, on: up, bytes: woke, handles: Vec::new() }),
				How::Refused(error) => drop(self.k.send(OUTSIDE, up, &refused(&bytes, error), &[])),
				How::Never | How::Lost | How::Stalled => {}
			}
		}
		while let Ok((bytes, _)) = self.k.receive(OUTSIDE, power) {
			moved = true;
			if word(&bytes) == Some(CONNECT_OP) {
				let (_, far) = self.k.channel(OUTSIDE).unwrap();
				self.k.send(OUTSIDE, power, &[], &[far]);
				continue;
			}
			let what = if word(&bytes) == Some(system_power::OP_REBOOT) { "reboot" } else { "off" };
			self.say(what);
			self.outside.powered.push(what);
			self.k.send(OUTSIDE, power, &done(&bytes, nothing), &[]);
		}
		moved
	}
}
