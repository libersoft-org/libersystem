// THE RESTART SETTINGS: read from the configuration tree, changed for an operator, and handed to DeviceManager for the
// drivers. This program is their one writer - see `service_logic::restart_policy` for what they say.
//
// NOTHING WAITS FOR THEM. Every service is started, and started again, under the settings in force, which are the ones the
// system ships with until a complete set has been read; ConfigService itself is a service like the others and has to be
// up before there is anything to read. A set is put in force whole, once every record of it has come.
//
// ONE THING AT A TIME ON THE OWNER'S CONNECTION, in this order: the settings read, this boot counted, an operator's edit.
// An edit made while a read was going on could be undone by it - the read's answer older than the edit's - and one made
// after a write nobody knows the fate of would be checked against settings that may no longer be the stored ones.
//
// WHAT IS STORED AND WHAT RUNS ARE TOLD APART. A service's setting runs from the moment it is stored. A driver's runs when
// DeviceManager says so, and an operator is told which of the two has happened.

use super::*;
use alloc::collections::VecDeque;
use alloc::format;
use proto::system::{RestartChange, RestartOutcome, RestartParameter, restart_policy as wire_policy};
use service_logic::config_owner::{Answer, Arrived, Connection, Outcome, Owner, Request, Sent};
use service_logic::driver_settings::{DriverSettings, applied_revision};
use service_logic::reboot_guard::{self, Ask, Guard};
use service_logic::restart_policy::{Record, ServiceStart, Target, UNHEALTHY_KEY, conflict, effective, refusal};

// How long one request to the owner may take: an edit is a write of the whole tree to a disk.
const OWNER_TICKS: u64 = 10 * TICKS_PER_SECOND;
// How long before a read that failed is made again.
const LOAD_RETRY_TICKS: u64 = 5 * TICKS_PER_SECOND;
// How many edits may wait, and how long one may before it is told to come again.
const EDITS_KEPT: usize = 8;
const EDIT_TICKS: u64 = 30 * TICKS_PER_SECOND;
// How long DeviceManager has to take a set and say that it runs under it, and how long before one it did not is sent again.
const DELIVERY_TICKS: u64 = 5 * TICKS_PER_SECOND;
const DELIVERY_RETRY_TICKS: u64 = 5 * TICKS_PER_SECOND;

// The watchdog's heartbeat deadline: a healthy program answers a probe in one synchronous round-trip, far inside this
// window; one that misses it is hung. (~1s at the 100-ticks-per-second monotonic clock.) The live window is the
// operator's (the `service.watchdog-ticks` config key); this is the default when the config tree does not answer.
const WATCHDOG_TICKS: u64 = 100;
// Two seconds at the monotonic clock's hundred ticks: the shutdown notice's bound when the config tree does not answer.
const SHUTDOWN_NOTICE_TICKS: u64 = 200;

// This program's end of the owner's connection.
struct Link(u64);

impl Drop for Link {
	fn drop(&mut self) {
		close(self.0);
	}
}

impl Connection for Link {
	fn send(&mut self, message: &[u8]) -> Sent {
		match try_send_outcome(self.0, message, 0) {
			SendOutcome::Delivered => Sent::Delivered,
			SendOutcome::Stalled => Sent::Full,
			SendOutcome::Failed => Sent::Closed,
		}
	}

	fn poll(&mut self) -> Arrived {
		match take(self.0) {
			Taken::Message { bytes, handles } => {
				io::close_all(&handles);
				Arrived::Message(bytes)
			}
			Taken::Nothing => Arrived::Nothing,
			Taken::Gone => Arrived::Closed,
		}
	}
}

// ---- the records -------------------------------------------------------------------

// What is stored: a record for services, one for drivers, and one for each service and driver somebody named.
#[derive(Clone)]
struct Records {
	services: Option<Record>,
	drivers: Option<Record>,
	service: Vec<Option<Record>>,
	driver: Vec<Option<Record>>,
}

impl Records {
	fn none() -> Records {
		Records { services: None, drivers: None, service: alloc::vec![None; N], driver: alloc::vec![None; DRIVER_NAMES.len()] }
	}

	// Where `target`'s record is, or `None` where there is no such service or driver.
	fn slot(&mut self, target: &Target) -> Option<&mut Option<Record>> {
		match target {
			Target::Services => Some(&mut self.services),
			Target::Drivers => Some(&mut self.drivers),
			Target::Service(name) => self.service.get_mut(index_of(name.as_bytes())?),
			Target::Driver(name) => self.driver.get_mut(DRIVER_NAMES.iter().position(|held| driver_name(held) == name)?),
		}
	}

	fn default(&self, kind: Kind) -> Option<Record> {
		match kind {
			Kind::Service => self.services,
			Kind::Driver => self.drivers,
		}
	}

	// Every named record of this kind, by its target.
	fn named(&self, kind: Kind) -> Vec<(Target, Record)> {
		let records = match kind {
			Kind::Service => &self.service,
			Kind::Driver => &self.driver,
		};
		records.iter().enumerate().filter_map(|(at, record)| Some((named_target(kind, at), (*record)?))).collect()
	}
}

// A driver's name without the prefix the manifest and a target write it with.
fn driver_name(name: &[u8]) -> &str {
	let name = roles::text(name);
	name.strip_prefix("driver.").unwrap_or(name)
}

fn named_target(kind: Kind, at: usize) -> Target {
	match kind {
		Kind::Service => Target::Service(String::from(roles::text(MANIFEST[at].name))),
		Kind::Driver => Target::Driver(String::from(driver_name(DRIVER_NAMES[at]))),
	}
}

// EVERY KEY A COMPLETE SET IS READ FROM, one `get` each: the store's own `list` is every program's settings and does not
// fit its reply.
fn target_at(at: usize) -> Option<Target> {
	match at {
		0 => Some(Target::Services),
		1 => Some(Target::Drivers),
		_ if at - 2 < N => Some(named_target(Kind::Service, at - 2)),
		_ if at - 2 - N < DRIVER_NAMES.len() => Some(named_target(Kind::Driver, at - 2 - N)),
		_ => None,
	}
}

// And the two bounds beside them that are this program's and not a restart setting.
const KNOBS: [&str; 2] = ["service.watchdog-ticks", "service.shutdown-notice-ticks"];

fn key_at(at: usize) -> Option<String> {
	match target_at(at) {
		Some(target) => Some(target.key()),
		None => KNOBS.get(at - 2 - N - DRIVER_NAMES.len()).map(|key| String::from(*key)),
	}
}

// A read of the whole set under way, or due.
struct Load {
	from: u64,
	at: usize,
	staged: Records,
	knobs: [Option<u64>; KNOBS.len()],
}

impl Load {
	fn due(from: u64) -> Load {
		Load { from, at: 0, staged: Records::none(), knobs: [None; KNOBS.len()] }
	}
}

// ---- an operator's edit ------------------------------------------------------------

struct Edit {
	// Whoever asked, and what they asked in the bytes they asked it with: the answer is written by the interface's own
	// dispatcher when there is one. 0 once they have gone.
	door: u64,
	request: Vec<u8>,
	deadline: u64,
	parameters: Option<Vec<RestartParameter>>,
	// The targets still to be written, the one being written with what its record becomes, and what came of the others.
	left: VecDeque<Target>,
	writing: Option<(Target, Option<Record>)>,
	begun: bool,
	changes: Vec<RestartChange>,
	// The revision a driver's change waits to hear of.
	awaits: Option<u64>,
}

fn change(target: &Target, outcome: RestartOutcome, why: impl Into<String>) -> RestartChange {
	RestartChange { target: target.name(), outcome, why: why.into() }
}

// What a request asks, read by the interface's own dispatcher; and the same dispatcher again, to write the answer.
struct Api {
	asked: Option<(String, Option<Vec<RestartParameter>>)>,
	answer: Result<Vec<RestartChange>, Error>,
}

impl wire_policy::Service for Api {
	fn set(&mut self, target: String, parameters: Vec<RestartParameter>) -> Result<Vec<RestartChange>, Error> {
		self.asked = Some((target, Some(parameters)));
		self.answer.clone()
	}

	fn reset(&mut self, target: String) -> Result<Vec<RestartChange>, Error> {
		self.asked = Some((target, None));
		self.answer.clone()
	}
}

const REPLY_BYTES: usize = 4096;

fn dispatch(api: &mut Api, request: &[u8]) -> Option<Vec<u8>> {
	let mut reply: Vec<u8> = alloc::vec![0u8; REPLY_BYTES];
	let written = wire_policy::dispatch(api, request, &mut wire::Handles::new(), &mut reply, &mut wire::Handles::new())?;
	reply.truncate(written);
	Some(reply)
}

// ---- DeviceManager's copy ----------------------------------------------------------

// ONE SET ON ITS WAY AT A TIME, with a channel of its own for the answer. A set that was not confirmed is sent again under
// its own number until a newer one takes its place, and the store is not written for that.
struct Delivery {
	revision: u64,
	// The revision the DeviceManager running now has said it runs under.
	confirmed: u64,
	from: u64,
	// The message still to be taken, and the far end that goes with it.
	message: Option<(Vec<u8>, u64)>,
	reply: u64,
	deadline: u64,
}

impl Delivery {
	fn is_wanted(&self) -> bool {
		self.revision != 0 && self.confirmed != self.revision
	}

	// The exchange under way is over, whatever came of it.
	fn close(&mut self) {
		if let Some((_, far)) = self.message.take() {
			close(far);
		}
		if self.reply != 0 {
			close(core::mem::take(&mut self.reply));
		}
	}
}

// ---- all of it ---------------------------------------------------------------------

// What the owner is doing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Task {
	Load,
	Guard,
	Edit,
}

pub(super) struct Settings {
	owner: Owner<Link>,
	task: Option<Task>,
	// The records in force, and whether they are what is stored: they are once a set was read on the connection held now,
	// and are not after a write whose fate nobody knows until it was read again.
	records: Records,
	current: bool,
	load: Option<Load>,
	pub guard: Guard,
	edits: VecDeque<Edit>,
	delivery: Delivery,
	pub watchdog_ticks: u64,
	pub shutdown_notice_ticks: u64,
	over: bool,
}

// `tick`, where it is still to come: one that has passed is something that could not be done yet, and waking for it would
// find the same again.
fn ahead(tick: u64, now: u64) -> u64 {
	if tick > now { tick } else { 0 }
}

impl Settings {
	pub(super) fn new() -> Settings {
		Settings { owner: Owner::new(), task: None, records: Records::none(), current: false, load: None, guard: Guard::new(), edits: VecDeque::new(), delivery: Delivery { revision: 0, confirmed: 0, from: 0, message: None, reply: 0, deadline: 0 }, watchdog_ticks: WATCHDOG_TICKS, shutdown_notice_ticks: SHUTDOWN_NOTICE_TICKS, over: false }
	}

	// The policy service `idx` is started again under. The probe's is the services' default, whatever anybody is named.
	pub(super) fn policy_of(&self, idx: usize) -> Policy {
		effective(Kind::Service, self.records.services, self.records.service.get(idx).copied().flatten())
	}

	fn driver_settings(&self) -> DriverSettings {
		let named = self.records.named(Kind::Driver).into_iter().filter_map(|(target, record)| match target {
			Target::Driver(name) => Some((name, effective(Kind::Driver, self.records.drivers, Some(record)))),
			_ => None,
		});
		DriverSettings { revision: self.delivery.revision, default: effective(Kind::Driver, self.records.drivers, None), named: named.collect() }
	}

	// CONFIGSERVICE'S OWNER END, this instance's: everything is read again on it.
	pub(super) fn connect(&mut self, owner: u64) {
		if owner == 0 || self.over {
			io::close_all(&[owner]);
			return;
		}
		// WHAT WAS ASKED OF THE INSTANCE THAT WENT has been told so already - its connection closed with it - unless this
		// comes first.
		let ended = self.owner.replace(Link(owner));
		self.current = false;
		self.load = Some(Load::due(0));
		if let Some(outcome) = ended {
			self.settle_lost(outcome);
		}
	}

	// A request that ended with its connection: a read is made again anyway, and a write is not known.
	fn settle_lost(&mut self, outcome: Outcome) {
		match self.task.take() {
			Some(Task::Guard) => self.guard.answered(guard_answer(&outcome), clock()),
			Some(Task::Edit) => self.wrote(outcome),
			Some(Task::Load) | None => {}
		}
	}

	// ConfigService has gone. Its connection says so itself, after whatever it answered last.
	pub(super) fn owner_lost(&mut self) {
		self.current = false;
	}

	// DeviceManager has gone, and what it had said it runs under with it.
	pub(super) fn drivers_lost(&mut self) {
		self.delivery.close();
		self.delivery.confirmed = 0;
		self.delivery.from = 0;
	}

	// Whoever asked on `door` has gone. An edit not begun is not made; one that was is finished and told to nobody.
	pub(super) fn asker_gone(&mut self, door: u64) {
		self.edits.retain(|edit| edit.door != door || edit.begun);
		self.edits.iter_mut().filter(|edit| edit.door == door).for_each(|edit| edit.door = 0);
	}

	// The channels an answer is awaited on.
	pub(super) fn watched(&self) -> impl Iterator<Item = u64> + '_ {
		let owner = self.owner.connection().filter(|_| self.owner.busy()).map(|link| link.0);
		owner.into_iter().chain((self.delivery.reply != 0).then_some(self.delivery.reply))
	}

	pub(super) fn wake_at(&self, now: u64) -> u64 {
		let mut wake = self.owner.wake_at(now);
		if self.owner.connected() {
			wake = sooner(wake, self.load.as_ref().map_or(0, |load| ahead(load.from, now)));
			wake = sooner(wake, ahead(self.guard.wake_at(), now));
		}
		wake = sooner(wake, self.edits.iter().fold(0, |wake, edit| sooner(wake, ahead(edit.deadline, now))));
		if self.delivery.reply != 0 {
			wake = sooner(wake, if self.delivery.message.is_some() { self.delivery.deadline.min(now.saturating_add(io::RESEND_TICKS)) } else { self.delivery.deadline });
		} else if self.delivery.is_wanted() {
			wake = sooner(wake, ahead(self.delivery.from, now));
		}
		wake
	}

	// When this boot will have been well for long enough to be counted as healthy - which nothing else waits for.
	pub(super) fn chore_at(&self, supervisor: &Supervisor) -> u64 {
		if self.guard.awaits_health() && self.owner.connected() { ahead(supervisor.well_at(), clock()) } else { 0 }
	}

	// ---- the edits' own arithmetic -------------------------------------------------

	// WHAT `target`'S RECORD BECOMES, or why it cannot: every value and what they come to together, before anything is
	// written - and, for a default, what it comes to under each record that follows it.
	fn planned(&mut self, target: &Target, parameters: Option<&[RestartParameter]>) -> Result<Option<Record>, String> {
		let Some(stored) = self.records.slot(target).map(|slot| *slot) else {
			return Err(String::from(if target.kind() == Kind::Driver { "there is no such driver" } else { "there is no such service" }));
		};
		let record = match parameters {
			None => None,
			Some([]) => return Err(String::from("no parameter was given")),
			Some(parameters) => {
				let mut given = Record::default();
				for parameter in parameters {
					if given.value(&parameter.name).is_some() {
						return Err(format!("{}: given twice", parameter.name));
					}
					given.set(&parameter.name, &parameter.value)?;
				}
				Some(stored.unwrap_or_default().with(given))
			}
		};
		if let Some(record) = &record {
			let start = match target {
				Target::Service(name) => index_of(name.as_bytes()).map(|idx| ServiceStart { repeatable: stop::repeatable(idx), replaced: stop::replaced_after_a_crash(idx) }),
				_ => None,
			};
			if let Some(why) = refusal(target, record, start) {
				return Err(why);
			}
		}
		let kind = target.kind();
		let is_default = matches!(target, Target::Services | Target::Drivers);
		let default = if is_default { record } else { self.records.default(kind) };
		if let Some(why) = conflict(&effective(kind, default, if is_default { None } else { record })) {
			return Err(why);
		}
		if is_default {
			for (named, held) in self.records.named(kind) {
				if let Some(why) = conflict(&effective(kind, default, Some(held))) {
					return Err(format!("{} keeps parameters of its own, and with these {why}", named.name()));
				}
			}
		}
		Ok(record)
	}

	// THE WRITE OF THE EDIT AT THE HEAD ENDED: what is stored now, as far as anybody knows.
	fn wrote(&mut self, outcome: Outcome) {
		let Some(edit) = self.edits.front_mut() else { return };
		let Some((target, record)) = edit.writing.take() else { return };
		let removes = record.is_none();
		let ended = match outcome {
			Outcome::Answered(Answer::Done) => Ok(()),
			// THERE WAS NOTHING TO REMOVE, which is what was asked for.
			Outcome::Answered(Answer::Refused(Error::NotFound)) if removes => Ok(()),
			Outcome::Answered(Answer::Refused(Error::CommitUncertain)) | Outcome::Unanswered | Outcome::Answered(Answer::Value(_) | Answer::Entries(_)) => Err((RestartOutcome::Uncertain, String::from("whether it was stored is not known - it is read again"))),
			Outcome::Answered(Answer::Refused(Error::Again)) => Err((RestartOutcome::Again, String::from("the configuration service could not store it now"))),
			Outcome::Answered(Answer::Refused(error)) => Err((RestartOutcome::Refused, format!("the configuration service refused it: {error:?}"))),
			Outcome::Unsent => Err((RestartOutcome::Again, String::from("the configuration service took no request in time"))),
		};
		match ended {
			Ok(()) => {
				// A SERVICE'S RUNS FROM NOW ON. A driver's is reported when DeviceManager has said what it runs under.
				edit.changes.push(change(&target, RestartOutcome::Applied, ""));
				if let Some(slot) = self.records.slot(&target) {
					*slot = record;
				}
			}
			Err((outcome, why)) => {
				edit.changes.push(change(&target, outcome, why));
				if outcome == RestartOutcome::Uncertain {
					// THE LAST SETTINGS KNOWN TO BE STORED STAY IN FORCE, nothing more is written before the stored ones have been
					// read again, and this write is not repeated: it may have been made.
					self.current = false;
					self.load = Some(Load::due(clock()));
				}
			}
		}
	}
}

// What the counter's owner said, in the guard's words.
fn guard_answer(outcome: &Outcome) -> reboot_guard::Answer {
	match outcome {
		Outcome::Answered(Answer::Value(text)) => reboot_guard::Answer::Value(text.clone()),
		Outcome::Answered(Answer::Done) => reboot_guard::Answer::Written,
		Outcome::Answered(Answer::Refused(Error::NotFound)) => reboot_guard::Answer::Missing,
		Outcome::Answered(Answer::Refused(Error::CommitUncertain)) | Outcome::Unanswered | Outcome::Answered(Answer::Entries(_)) => reboot_guard::Answer::Uncertain,
		Outcome::Answered(Answer::Refused(_)) | Outcome::Unsent => reboot_guard::Answer::Refused,
	}
}

impl Supervisor {
	// ONE REQUEST from an operator's launch. Answered when it has been carried out, or at once where it cannot be.
	pub(super) fn serve_policy(&mut self, door: u64, request: Vec<u8>) {
		let mut api = Api { asked: None, answer: Err(Error::Again) };
		let again = dispatch(&mut api, &request);
		let Some((target, parameters)) = api.asked else {
			// NOT ONE OF THE TWO: what the dispatcher makes of it, if anything, is the answer.
			if let Some(reply) = again {
				self.reply(door, &reply);
			}
			return;
		};
		if self.shutting_down || self.settings.edits.len() >= EDITS_KEPT {
			self.reply(door, &again.unwrap_or_default());
			return;
		}
		let left: VecDeque<Target> = match (target.as_str(), &parameters) {
			("", None) => VecDeque::from([Target::Services, Target::Drivers]),
			(name, _) => match Target::named(name) {
				Some(target) => VecDeque::from([target]),
				None => {
					let refused = RestartChange { target: String::from(name), outcome: RestartOutcome::Refused, why: String::from("there is no such target; they are services, drivers, service.NAME and driver.NAME") };
					self.answer_edit(door, &request, alloc::vec![refused]);
					return;
				}
			},
		};
		self.settings.edits.push_back(Edit { door, request, deadline: clock().saturating_add(EDIT_TICKS), parameters, left, writing: None, begun: false, changes: Vec::new(), awaits: None });
	}

	fn answer_edit(&mut self, door: u64, request: &[u8], changes: Vec<RestartChange>) {
		if let Some(reply) = dispatch(&mut Api { asked: None, answer: Ok(changes) }, request) {
			self.reply(door, &reply);
		}
	}

	pub(super) fn drive_settings(&mut self, now: u64) -> bool {
		let mut moved = false;
		if let Some(outcome) = self.settings.owner.drive(now) {
			moved = true;
			match self.settings.task.take() {
				Some(Task::Load) => self.loaded_one(outcome, now),
				Some(Task::Guard) => {
					self.settings.guard.answered(guard_answer(&outcome), now);
					self.mark(b"guard", "answered");
				}
				Some(Task::Edit) => {
					self.settings.wrote(outcome);
					self.mark(b"settings", if self.settings.current { "wrote" } else { "uncertain" });
					self.reconsider();
				}
				None => {}
			}
		}
		if self.settings.over {
			return moved;
		}
		moved |= self.drive_delivery(now);
		moved |= self.drive_edits(now);
		if !self.settings.owner.busy() && self.settings.owner.connected() {
			moved |= self.next_request(now);
		}
		moved
	}

	// WHAT IS ASKED OF THE OWNER NEXT.
	fn next_request(&mut self, now: u64) -> bool {
		let deadline = now.saturating_add(OWNER_TICKS);
		let settings = &mut self.settings;
		if let Some(load) = settings.load.as_ref() {
			let Some(key) = key_at(load.at).filter(|_| now >= load.from) else { return false };
			settings.task = Some(Task::Load);
			let first = load.at == 0;
			let begun = settings.owner.begin(Request::Get(key), deadline);
			if first {
				self.mark(b"settings", "reading");
			}
			return begun;
		}
		// ON A DISK AND NOWHERE ELSE: a count written to a volume in memory is gone with the boot it was to count.
		let recordable = settings.current && !self.boot.in_memory && self.is_root_a_disk();
		let healthy = self.is_well(now);
		let settings = &mut self.settings;
		if let Some(ask) = settings.guard.ask(now, recordable, healthy) {
			settings.task = Some(Task::Guard);
			let (request, what) = match ask {
				Ask::Read => (Request::Get(String::from(UNHEALTHY_KEY)), "reading"),
				Ask::Write(0) => (Request::Set(String::from(UNHEALTHY_KEY), String::from("0")), "clearing"),
				Ask::Write(count) => (Request::Set(String::from(UNHEALTHY_KEY), format!("{count}")), "counting"),
			};
			let begun = settings.owner.begin(request, deadline);
			self.mark(b"guard", what);
			return begun;
		}
		if !settings.current {
			return false;
		}
		let Some((target, parameters)) = settings.edits.front().filter(|edit| edit.writing.is_none()).and_then(|edit| Some((edit.left.front()?.clone(), edit.parameters.clone()))) else { return false };
		let planned = settings.planned(&target, parameters.as_deref());
		let Some(edit) = settings.edits.front_mut() else { return false };
		edit.begun = true;
		edit.left.pop_front();
		match planned {
			Err(why) => edit.changes.push(change(&target, RestartOutcome::Refused, why)),
			Ok(record) => {
				let request = match &record {
					Some(record) => Request::Set(target.key(), record.encode()),
					None => Request::Remove(target.key()),
				};
				edit.writing = Some((target, record));
				settings.task = Some(Task::Edit);
				settings.owner.begin(request, deadline);
				self.mark(b"settings", "writing");
			}
		}
		true
	}

	// ONE RECORD OF A COMPLETE READ. Anything but the record or the owner's own "not found" ends the read, and the settings
	// in force stay as they are until one gets to its end.
	fn loaded_one(&mut self, outcome: Outcome, now: u64) {
		let Some(load) = self.settings.load.as_mut() else { return };
		let value = match outcome {
			Outcome::Answered(Answer::Value(text)) => Some(text),
			Outcome::Answered(Answer::Refused(Error::NotFound)) => None,
			_ => {
				self.settings.load = Some(Load::due(now.saturating_add(LOAD_RETRY_TICKS)));
				return;
			}
		};
		match (target_at(load.at), value) {
			(Some(target), Some(text)) => match Record::decode(&text) {
				Some(record) => {
					if let Some(slot) = load.staged.slot(&target) {
						*slot = Some(record);
					}
				}
				// WHAT DOES NOT READ IS USED IN NO PART, and said: the record is left for whoever wrote it to look at.
				None => print(format!("ServiceManager: the stored restart settings of {} do not read, and are not used\n", target.name()).as_bytes()),
			},
			(None, Some(text)) => {
				if let Some(knob) = load.knobs.get_mut(load.at - 2 - N - DRIVER_NAMES.len()) {
					*knob = text.parse().ok();
				}
			}
			(_, None) => {}
		}
		load.at += 1;
		if key_at(load.at).is_some() {
			return;
		}
		let Some(load) = self.settings.load.take() else { return };
		let settings = &mut self.settings;
		settings.records = load.staged;
		settings.watchdog_ticks = load.knobs[0].filter(|ticks| *ticks > 0).unwrap_or(WATCHDOG_TICKS);
		settings.shutdown_notice_ticks = load.knobs[1].unwrap_or(SHUTDOWN_NOTICE_TICKS);
		settings.current = true;
		self.mark(b"settings", "loaded");
		self.supersede_delivery();
		self.reconsider();
	}

	// ---- the edits -------------------------------------------------------------------

	// The edit at the head answered once there is nothing more to come of it, and every one that has waited too long.
	fn drive_edits(&mut self, now: u64) -> bool {
		let mut moved = false;
		while let Some(at) = self.settings.edits.iter().position(|edit| !edit.begun && now >= edit.deadline) {
			let Some(edit) = self.settings.edits.remove(at) else { break };
			let changes = edit.left.iter().map(|target| change(target, RestartOutcome::Again, "the stored settings could not be read or written in time")).collect();
			self.answer_edit(edit.door, &edit.request, changes);
			moved = true;
		}
		let Some(edit) = self.settings.edits.front_mut().filter(|edit| edit.begun && edit.writing.is_none()) else { return moved };
		// THE REST OF AN EDIT WHOSE LAST WRITE NOBODY KNOWS THE FATE OF is not tried.
		if !self.settings.current {
			while let Some(target) = edit.left.pop_front() {
				edit.changes.push(change(&target, RestartOutcome::Again, "it was not tried - what became of the change before it is not known"));
			}
		}
		if !edit.left.is_empty() {
			return moved;
		}
		let is_driver = |change: &RestartChange| change.outcome == RestartOutcome::Applied && Target::named(&change.target).is_some_and(|target| target.kind() == Kind::Driver);
		if edit.changes.iter().any(is_driver) {
			let Some(revision) = edit.awaits else {
				self.supersede_delivery();
				let revision = self.settings.delivery.revision;
				if let Some(edit) = self.settings.edits.front_mut() {
					edit.awaits = Some(revision);
				}
				return true;
			};
			let away = self.set.at(b"device_manager").is_none();
			let delivery = &self.settings.delivery;
			if delivery.confirmed != revision {
				// THE FIRST TRY OF IT IS WAITED FOR, and what comes of the later ones is not: they may go on for as long as
				// DeviceManager is away.
				let tried = delivery.revision != revision || (delivery.reply == 0 && delivery.from != 0) || away || now >= edit.deadline;
				if !tried {
					return moved;
				}
				for change in edit.changes.iter_mut().filter(|change| is_driver(change)) {
					change.outcome = RestartOutcome::Pending;
					change.why = String::from("stored; the device manager has not said that it runs under it yet");
				}
			}
		}
		if let Some(edit) = self.settings.edits.pop_front() {
			self.answer_edit(edit.door, &edit.request, edit.changes);
		}
		true
	}

	// ---- DeviceManager's copy ---------------------------------------------------------

	// A NEW SET TAKES THE PLACE OF WHATEVER WAS ON ITS WAY, under a number no answer to the old one can carry.
	fn supersede_delivery(&mut self) {
		let delivery = &mut self.settings.delivery;
		delivery.close();
		delivery.revision += 1;
		delivery.from = 0;
	}

	fn drive_delivery(&mut self, now: u64) -> bool {
		let manager = self.set.at(b"device_manager").map(|(_, channel)| channel);
		let sleeping = self.sleeper.running();
		if self.settings.delivery.reply == 0 {
			// NOT WHILE A SLEEP'S TRANSACTION HAS THE DRIVERS: its steps are what DeviceManager answers then.
			let delivery = &self.settings.delivery;
			if !delivery.is_wanted() || manager.is_none() || sleeping || now < delivery.from {
				return false;
			}
			let Some((near, far)) = channel() else {
				self.settings.delivery.from = now.saturating_add(DELIVERY_RETRY_TICKS);
				return true;
			};
			let message = self.settings.driver_settings().encode();
			let delivery = &mut self.settings.delivery;
			delivery.message = Some((message, far));
			delivery.reply = near;
			delivery.deadline = now.saturating_add(DELIVERY_TICKS);
		}
		let delivery = &mut self.settings.delivery;
		let mut failed = manager.is_none();
		if let (Some((message, far)), Some(manager)) = (&delivery.message, manager) {
			match try_send_outcome(manager, message, *far) {
				SendOutcome::Delivered => {
					delivery.message = None;
					self.mark(b"drivers", "delivered");
					return true;
				}
				SendOutcome::Stalled => {}
				SendOutcome::Failed => failed = true,
			}
		}
		if delivery.message.is_none() && !failed {
			match take(delivery.reply) {
				Taken::Message { bytes, handles } => {
					io::close_all(&handles);
					failed = applied_revision(&bytes) != Some(delivery.revision);
					if !failed {
						delivery.confirmed = delivery.revision;
						delivery.close();
						self.mark(b"drivers", "confirmed");
						return true;
					}
				}
				Taken::Gone => failed = true,
				Taken::Nothing => {}
			}
		}
		if failed || now >= delivery.deadline {
			delivery.close();
			delivery.from = now.saturating_add(DELIVERY_RETRY_TICKS);
			self.mark(b"drivers", "unconfirmed");
			return true;
		}
		false
	}

	// THE MACHINE IS GOING DOWN: nothing more is stored, nothing more is sent, and whoever waits is told.
	pub(super) fn cancel_settings(&mut self) {
		self.settings.over = true;
		self.settings.owner.cancel();
		self.settings.load = None;
		self.settings.delivery.close();
		for edit in core::mem::take(&mut self.settings.edits) {
			let mut changes = edit.changes;
			// ONE THAT LEFT MAY HAVE BEEN MADE.
			changes.extend(edit.writing.iter().map(|(target, _)| change(target, RestartOutcome::Uncertain, "the machine is going down, and whether it was stored is not known")));
			changes.extend(edit.left.iter().map(|target| change(target, RestartOutcome::Again, "the machine is going down")));
			self.answer_edit(edit.door, &edit.request, changes);
		}
	}

	// ---- whether this boot is a healthy one --------------------------------------------

	// WHEN EVERY SERVICE THE MACHINE IS RESTARTED FOR HAS BEEN UP for as long as its policy asks, or 0 while one of them is
	// not. Where there is none, when the services' default interval has passed since something last went wrong.
	pub(super) fn well_at(&self) -> u64 {
		if !self.brought_up {
			return 0;
		}
		let mut at = 0;
		for idx in 0..N {
			let policy = self.policy_of(idx);
			if policy.then != Then::Reboot {
				continue;
			}
			let Some(healthy) = self.set.rows[idx].streak.healthy_at(&policy).filter(|_| self.set.ready(idx)) else { return 0 };
			at = at.max(healthy);
		}
		if at != 0 { at } else { self.well_since.saturating_add(self.policy_of(PROBE).reset_ticks()) }
	}

	fn is_well(&self, now: u64) -> bool {
		let at = self.well_at();
		at != 0 && now >= at
	}
}
