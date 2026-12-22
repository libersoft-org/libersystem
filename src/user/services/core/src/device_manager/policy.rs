// WHAT AN OPERATOR STORED ABOUT EACH DEVICE, and the one place this program learns it from and writes it through.
//
// TWO SOURCES, ONE AFTER THE OTHER. ConfigService owns the records and is a program on the volume: it starts long after
// the drivers do, and until a hibernation image's verdict it may not start at all. So the boot's own devices are decided
// from ONE read of its stored tree, made before the first driver on the volume is started, through a directory client
// that can read and nothing else. From the moment this program is handed the owner's connection the read is history:
// what is stored is what ConfigService says, and a device that arrives while it cannot say WAITS.
//
// NOTHING HERE PARKS. Every request on that connection goes through one queue, one request at a time, and its answer is
// read on whichever pass of the standing loop it arrives - see `service_logic::device_policy`, which is where the rules
// of that conversation are and where a test can drive them. What is here is what each finished piece of work does to a
// node, and whom it is answered to.

use super::*;
use alloc::string::String;
use proto::system::{Error, PolicyOutcome, PolicyVerb, device_policy_admin};
use service_logic::config_owner::{Arrived, Connection, REPLY_BYTES, Sent};
use service_logic::config_tree::{self, Read, Status};
use service_logic::device_policy::{Caller, DISABLED, Device, Done, Edited, Policy, SELECT_VALUE, Snapshot, Store, Write, disable_key, incident_key, is_stale_incident, select_key};
use service_logic::phase_two::EXCLUDE_TAG;
use wire::{Sink, VecWriter};

include!(concat!(env!("OUT_DIR"), "/runtime_path.rs"));

// How long the boot's read may take, and how long one request to the owner may, on the machine the deadlines were
// written for - see `machine_scale`. An edit is a write of the whole tree to a disk.
const ALLOWANCE_TICKS: u64 = 5 * TICKS_PER_SECOND;

// How long an incident the owner did not store waits before it is offered again.
const INCIDENT_RETRY_TICKS: u64 = 5 * TICKS_PER_SECOND;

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
		let mut bytes = [0u8; REPLY_BYTES];
		match try_recv(self.0, &mut bytes) {
			Polled::Message { len, handle } => {
				if handle != 0 {
					close(handle);
				}
				Arrived::Message(bytes[..len].to_vec())
			}
			Polled::Empty => Arrived::Nothing,
			Polled::Closed => Arrived::Closed,
		}
	}
}

// What an operator asked for, until it is written and done.
pub(super) struct Edit {
	device: Device,
	verb: PolicyVerb,
	artifact: String,
}

pub(super) struct StoredPolicy {
	// The client the stored tree is read through, until it has been. Zero when the supervisor had none to give.
	directory: u64,
	// What the boot's one read found, once it was made.
	snapshot: Option<Snapshot>,
	// WHAT THE BUS SAID BEFORE THAT READ about rows no node was made for yet: which devices arrived and which reported a
	// fatal error. Both are acted on once phase two has gone over the whole table.
	arrived: Vec<u64>,
	faulted: Vec<u64>,
	store: Store<Link, Edit>,
	// How many devices have arrived. The boot's own are the zeroth in their rows.
	arrivals: u64,
	// ONE INCIDENT IS OFFERED TO THE OWNER AT A TIME, and when the next may be after one it did not store.
	offered: bool,
	offer_at: u64,
}

impl StoredPolicy {
	pub(super) fn new() -> StoredPolicy {
		StoredPolicy { directory: 0, snapshot: None, arrived: Vec::new(), faulted: Vec::new(), store: Store::new(ALLOWANCE_TICKS * machine_scale()), arrivals: 0, offered: false, offer_at: 0 }
	}

	// ------------------------------------------------------- the boot's read

	pub(super) fn hold_directory(&mut self, directory: u64) {
		if self.directory != 0 {
			close(self.directory);
		}
		self.directory = directory;
	}

	// READ THE STORED TREE, ONCE. A tree that is not there, cannot be read or is not a tree leaves nothing stored for this
	// boot, and that is said once: a boot without its drivers would be a worse answer than one without a preference.
	pub(super) fn read(&mut self) {
		let directory = core::mem::take(&mut self.directory);
		let read = read_tree(directory);
		if directory != 0 {
			close(directory);
		}
		let (entries, said): (_, Option<&[u8]>) = match read {
			Read::Tree(tree) => (
				tree.entries,
				match tree.status {
					Status::Complete => None,
					Status::Incomplete => Some(b"the stored device policy breaks off; the whole records before the break are used"),
					Status::NotATree => Some(b"the stored device policy is not a configuration tree; every device is started as if nothing were stored"),
				},
			),
			Read::Absent => (Vec::new(), Some(b"no device policy is stored on this volume; every device is started")),
			Read::Unreadable => (Vec::new(), Some(b"the stored device policy could not be read; every device is started as if nothing were stored")),
		};
		if let Some(said) = said {
			say_line(&[said]);
		}
		self.snapshot = Some(Snapshot::of(&entries));
	}

	fn found(&self, node: &Node) -> Policy {
		self.snapshot.as_ref().map(|snapshot| snapshot.policy(&device_name(node))).unwrap_or_default()
	}

	// WHAT IS STORED ABOUT THE DEVICES THAT ARE ALREADY BOUND - the disks, which had to be before there was a volume to
	// read. A disabled one is taken down by the same path the operator's own disable takes, with nothing written; a chosen
	// driver is where its next bind starts. The device the volume is on, or may be on, is left as it is: see
	// `SystemRoot::protects`.
	pub(super) fn decide_bound(&self, nodes: &mut [Node], catalogue: &mut Catalogue, root: driver_binding::SystemRoot) {
		for at in 0..nodes.len() {
			if nodes[at].protected(root) {
				continue;
			}
			let policy = self.found(&nodes[at]);
			if let Some(driver) = &policy.selected {
				apply_stored_selection(&mut nodes[at], driver);
			}
			if policy.disabled {
				say_line(&[&driver_text(nodes[at].driver_name()), b" is disabled in stored policy; it is taken down before the drivers on the volume are started"]);
				apply_policy(nodes, at, PolicyVerb::Disable, "", catalogue);
			}
		}
	}

	// And about the ones nothing is bound to yet, all of them before the first is started.
	pub(super) fn decide_unbound(&self, nodes: &mut [Node]) {
		for node in nodes {
			let policy = self.found(node);
			settle_unbound(node, &policy);
		}
	}

	// The faults the bus reported before there was a node to give them to.
	pub(super) fn take_faults(&mut self) -> Vec<u64> {
		core::mem::take(&mut self.faulted)
	}

	// The arrivals held back until the table had been gone over.
	pub(super) fn take_arrivals(&mut self) -> Vec<u64> {
		core::mem::take(&mut self.arrived)
	}

	// ------------------------------------------------------- the bus

	// Whether an arrival in row `index` is to be bound now. BEFORE THE BOOT'S READ IT IS NOT: nothing is known yet about
	// what is stored for it, and phase two is about to go over the table it is in.
	pub(super) fn admits_arrival(&mut self, index: u64) -> bool {
		if self.snapshot.is_some() {
			return true;
		}
		if !self.arrived.contains(&index) {
			self.arrived.push(index);
		}
		false
	}

	// A fault in a row that has no node. Kept until phase two has made it one.
	pub(super) fn note_fault(&mut self, index: u64) {
		if self.snapshot.is_none() && !self.faulted.contains(&index) {
			self.faulted.push(index);
		}
	}

	// Row `index` was emptied: what was held about the device that was in it is about nothing now.
	pub(super) fn row_emptied(&mut self, index: u64) {
		self.arrived.retain(|held| *held != index);
		self.faulted.retain(|held| *held != index);
	}

	// `node`'S DEVICE HAS GONE: nothing more is asked about it, and an answer still on its way is nobody's.
	pub(super) fn departed(&mut self, node: &mut Node) {
		node.departed = true;
		self.store.forget_device(device_of(node));
	}

	// GIVE A NODE JUST MADE FOR AN ARRIVAL ITS POLICY, and answer whether its first bind may start. Before the live owner
	// has taken over it is the boot's snapshot that answers, at once; after, the owner is asked, and until it has answered
	// for both records the node is left alone - see `Node::policy_pending`.
	pub(super) fn admits_bind(&mut self, node: &mut Node) -> bool {
		self.arrivals += 1;
		node.arrival = self.arrivals;
		if self.store.taken_over() {
			node.policy_pending = true;
			self.store.look_up(device_of(node), device_name(node));
			return false;
		}
		let policy = self.found(node);
		settle_unbound(node, &policy);
		!policy.disabled
	}

	// ------------------------------------------------------- the owner

	// TAKE THE OWNER'S CONNECTION, and close the one before it. What the old one had not answered is asked again of this
	// one, but no decision already made is made twice: what is running stays running, and what an operator changed since
	// stays changed.
	pub(super) fn take_owner(&mut self, connection: u64, nodes: &mut [Node], catalogue: &mut Catalogue, root: driver_binding::SystemRoot, clients: &mut CatalogueClients) {
		self.offer_at = 0;
		if let Some(done) = self.store.replace(Link(connection), clock()) {
			self.finish(done, nodes, catalogue, root, clients);
		}
		// AND THE RECORDS THAT NO LONGER DESCRIBE ANYTHING ARE LOOKED FOR, once for each owner: this is the one moment this
		// program has both the inventory and somewhere to write.
		self.store.keys();
	}

	// The owner's connection, for the one wait. Zero when there is none.
	pub(super) fn connection(&self) -> u64 {
		self.store.connection().map_or(0, |link| link.0)
	}

	// Whether `client` is waiting for an answer that is not known yet. It is not listened to until it has it: it asks one
	// thing at a time, and a closed connection is found out by the answer that cannot be sent.
	pub(super) fn owes(&self, client: u64) -> bool {
		self.store.owes(client)
	}

	// When the loop has to come back for this if nothing arrives, or 0 for never.
	pub(super) fn wake_at(&self, nodes: &[Node]) -> u64 {
		let request = self.store.wake_at(clock());
		let offer = if self.connection() != 0 && !self.offered && nodes.iter().any(owes_an_incident) { self.offer_at.max(1) } else { 0 };
		[request, offer].into_iter().filter(|at| *at != 0).min().unwrap_or(0)
	}

	// The sleep's step held this program's requests back. That time was not the owner's.
	pub(super) fn resume(&mut self) {
		self.store.resume(clock());
	}

	// CARRY EVERY REQUEST AS FAR AS THE ANSWERS ALREADY IN ALLOW, and act on each that is over before the next is begun.
	pub(super) fn drive(&mut self, nodes: &mut [Node], catalogue: &mut Catalogue, root: driver_binding::SystemRoot, clients: &mut CatalogueClients) {
		self.offer_incident(nodes);
		loop {
			let now = clock();
			let Some(done) = self.store.drive(now, |edit| writes(nodes, edit, root)) else { return };
			self.finish(done, nodes, catalogue, root, clients);
		}
	}

	fn finish(&mut self, done: Done<Edit>, nodes: &mut [Node], catalogue: &mut Catalogue, root: driver_binding::SystemRoot, clients: &mut CatalogueClients) {
		match done {
			Done::Decided { device, name, policy } => {
				let Some(node) = nodes.iter_mut().find(|node| device_of(node) == device) else { return };
				// THE ROW IS READ AGAIN BEFORE ITS ANSWER IS USED. The arrival is still the one that was asked about; whether
				// the device in the row is, is the kernel's to say, and news of its departure may be waiting on a channel
				// this pass has not reached.
				let mut info = DeviceInfo::default();
				if !device_info(node.index, &mut info) || info.on_bus == 0 || !same_device(&info, &node.info) || device_name(node) != name {
					return;
				}
				node.policy_pending = false;
				settle_unbound(node, &policy);
				if !policy.disabled {
					// THE STANDING LOOP PERFORMS THE BIND, as it does for every other request to start one.
					node.restart_requested = true;
				}
			}
			Done::Waiting { device } => {
				if let Some(node) = nodes.iter().find(|node| device_of(node) == device) {
					say_line(&[&driver_text(node.driver_name()), b" is not started yet: what is stored about its device cannot be read, and it is asked for again until it can be"]);
				}
			}
			Done::Edited { caller, edit, ended } => {
				let answer = match ended {
					Edited::NothingToWrite | Edited::Stored => Ok(perform(nodes, &edit, ended, root, catalogue)),
					Edited::Refused => Ok(PolicyOutcome::NotStored),
					Edited::Uncertain => Err(Error::CommitUncertain),
				};
				reply(clients, caller, answer, |outcome, out| outcome.write(out));
			}
			Done::Queried { caller, stored } => reply(clients, caller, stored.map(rendered), |stored, out| out.bytes_lp(stored.as_bytes())),
			Done::Incident { device, serial, stored } => {
				self.offered = false;
				if !stored {
					self.offer_at = clock().saturating_add(INCIDENT_RETRY_TICKS);
				} else if let Some(node) = nodes.iter_mut().find(|node| device_of(node) == device && node.incident_serial == serial) {
					node.incident_stored = true;
				}
			}
			// EVERY STORED INCIDENT FOR A DEVICE THIS MACHINE NO LONGER HAS, REMOVED.
			//
			// The records outlive this program deliberately, and nothing ever took one away - so a machine that lost a card
			// kept its last incident for ever, and `lsdev`'s fallback listed it beside the live ones with nothing to say which
			// was which. THE POLICY RECORDS ARE NOT SWEPT: a disable stored for a device that is unplugged today is a
			// preference for when it comes back, which is exactly what persisting it is for.
			Done::Keys(keys) => {
				let present: Vec<String> = nodes.iter().map(device_name).collect();
				for key in keys.into_iter().flatten().filter(|key| is_stale_incident(key, |device| present.iter().any(|held| held == device))) {
					say_line(&[b"a stored incident names a device this machine no longer has; it is removed rather than listed beside the live ones"]);
					self.store.forget(key);
				}
			}
		}
	}

	// WRITE EVERY NEW INCIDENT SOMEWHERE THAT OUTLIVES THIS PROGRAM, one at a time.
	//
	// The report lived only in `Node::incident_report`, and the endpoint that serves it is this program's - so when
	// DeviceManager died, the endpoint and the sole copy went together and the last thing that went wrong before it died
	// was exactly what nobody could read. ConfigService is where it goes, because it is the one component that already
	// outlives this one and already holds this program's per-device records.
	//
	// ONLY THE OWNER'S OWN ACKNOWLEDGEMENT MARKS ONE STORED, and only the report it was offered as: a second failure while
	// the first is on its way is another report, with its own number.
	fn offer_incident(&mut self, nodes: &[Node]) {
		if self.offered || self.connection() == 0 || clock() < self.offer_at {
			return;
		}
		let Some(node) = nodes.iter().find(|node| owes_an_incident(node)) else { return };
		let Some(report) = &node.incident_report else { return };
		self.store.incident(device_of(node), node.incident_serial, Write { key: incident_key(&device_name(node)), value: Some(incident_text(node, report)) });
		self.offered = true;
	}

	// ONE REQUEST OF THE OPERATOR'S THAT CANNOT BE ANSWERED YET, kept with who asked it.
	pub(super) fn ask(&mut self, caller: Caller, asked: Asked) {
		match asked {
			Asked::Apply(edit) => self.store.edit(caller, edit),
			Asked::Stored(name) => self.store.query(caller, name),
		}
	}
}

fn device_of(node: &Node) -> Device {
	Device { index: node.index, arrival: node.arrival }
}

// Whether two readings of one row are of one device: its address and its part, or its firmware name.
pub(super) fn same_device(a: &DeviceInfo, b: &DeviceInfo) -> bool {
	(a.bus, a.dev, a.func, a.vendor, a.product) == (b.bus, b.dev, b.func, b.vendor, b.product) && a.platform.kind == b.platform.kind && a.platform.identity() == b.platform.identity()
}

fn owes_an_incident(node: &Node) -> bool {
	node.incident_report.is_some() && !node.incident_stored
}

fn read_tree(directory: u64) -> Read {
	if directory == 0 {
		return Read::Unreadable;
	}
	let Some(path) = runtime_path("config-tree") else { return Read::Unreadable };
	let mut client = volume::Client::with_deadline(ChannelTransport { chan: directory }, clock().saturating_add(ALLOWANCE_TICKS * machine_scale()));
	let result = match client.open(&OpenOpts { path: String::from(path), write: false, create: false }) {
		Some(Ok(result)) if result.file != 0 => result,
		// ONLY THE VOLUME'S OWN "not found" says nothing was ever stored.
		Some(Err(Error::NotFound)) => return Read::Absent,
		_ => return Read::Unreadable,
	};
	let read = match unsafe { map_object(result.file) } {
		Some(base) => {
			let read = Read::Tree(config_tree::decode(unsafe { core::slice::from_raw_parts(base as *const u8, result.size as usize) }));
			unmap_object(result.file);
			read
		}
		None => Read::Unreadable,
	};
	close(result.file);
	read
}

// WHAT IS STORED, APPLIED TO A DEVICE NOTHING IS BOUND TO. A disabled one is parked with no driver, no provider and no
// attempt spent. A chosen driver is kept beside a disable: it is where the bind starts once the disable is lifted.
fn settle_unbound(node: &mut Node, policy: &Policy) {
	if let Some(driver) = &policy.selected {
		apply_stored_selection(node, driver);
	}
	if policy.disabled && !node.disabled_by_policy {
		node.disabled_by_policy = true;
		if node.record.move_to(BindingState::Disabled, None) {
			say_line(&[&driver_text(node.driver_name()), b" stays unbound - an operator disabled it and that is stored"]);
		}
	}
}

// RESTORE ONE STORED SELECTION, which is the same operation the live verb performs.
//
// Its own function because the two paths must not be able to drift: `apply_policy`'s `Select` and this set the same three
// fields, and the one that was missing here - `selection_pending` - is the one that decides whether the cursor survives
// the end of whatever is running.
fn apply_stored_selection(node: &mut Node, driver: &str) {
	match candidate_position(node, driver.as_bytes()) {
		Some(at) => {
			node.candidate = at;
			// AND IT SURVIVES A REWIND. `Retry` after exhaustion resets the cursor, and without the preference recorded
			// beside it that reset handed the operator the registry order instead of their stored choice.
			node.preferred = Some(at);
			// AND IT IS FLAGGED AS DELIBERATE, exactly as the live verb flags it: `spend_candidate` advances the cursor past
			// the entry that just ended, and a disk's stored choice arrives while its driver is running.
			node.selection_pending = true;
			say_line(&[&driver_text(driver.as_bytes()), b" is the stored choice for this device and is tried first"]);
		}
		// A STALE CHOICE IS SAID, NOT SILENTLY DROPPED. An artifact this image no longer declares for this device cannot be
		// honoured - policy narrows and never widens - and an operator whose stored preference has stopped applying is
		// exactly who needs to be told.
		None => say_line(&[
			b"the stored choice ",
			&driver_text(driver.as_bytes()),
			b" is not a candidate this image declares for that device any more; it is STALE and the registry order applies",
		]),
	}
}

// THE `EXCLUDE` ANSWER: one byte for each disk of the hand-off, in its order, 1 where the operator turned its controller
// off. From the moment of the decision and whatever becomes of the stop, because what the supervisor is told is what an
// operator asked for and not how far this program has got with it.
pub(super) fn exclusions(nodes: &[Node], probes: &[driver_binding::BindingId]) -> Vec<u8> {
	let mut answer = EXCLUDE_TAG.to_vec();
	answer.extend(probes.iter().map(|device| u8::from(nodes.iter().any(|node| node.disabled_by_policy && node.id.same_function(*device)))));
	answer
}

// What `edit` writes, or None when it writes nothing - it is refused, it is an action and not a preference, or its device
// has gone. Asked when its turn comes, so the edit before it has already taken effect.
fn writes(nodes: &[Node], edit: &Edit, root: driver_binding::SystemRoot) -> Option<Write> {
	let node = nodes.iter().find(|node| device_of(node) == edit.device)?;
	let decision = decide_policy(node, edit.verb, &edit.artifact, node.protected(root));
	if decision.outcome != PolicyOutcome::Accepted || (decision.store.is_none() && !decision.remove) {
		return None;
	}
	let device = device_name(node);
	let key = match decision.slot {
		PolicySlot::Disable => disable_key(&device),
		PolicySlot::Select => select_key(&device),
	};
	Some(Write { key, value: decision.store })
}

// THE EFFECT, ONCE THE WRITE IS ACKNOWLEDGED OR THERE WAS NONE TO MAKE, and what the operator is told.
//
// THE WRITE IS PART OF ACCEPTING A VERB. One that persists and could not be written down has not been applied, and
// reporting otherwise would be a preference an operator believes is stored and is not.
fn perform(nodes: &mut [Node], edit: &Edit, ended: Edited, root: driver_binding::SystemRoot, catalogue: &mut Catalogue) -> PolicyOutcome {
	let at = nodes.iter().position(|node| device_of(node) == edit.device);
	if ended == Edited::NothingToWrite {
		let Some(node) = at.map(|at| &nodes[at]) else { return PolicyOutcome::NoSuchDevice };
		let decision = decide_policy(node, edit.verb, &edit.artifact, node.protected(root));
		if decision.outcome != PolicyOutcome::Accepted {
			return decision.outcome;
		}
	}
	// A DEVICE THAT LEFT WHILE ITS PREFERENCE WAS BEING WRITTEN has it stored for when it comes back, and there is nothing
	// here to apply it to.
	if let Some(at) = at {
		apply_policy(nodes, at, edit.verb, &edit.artifact, catalogue);
	}
	PolicyOutcome::Accepted
}

// TWO RECORDS ARE REPORTED AS THE TWO VALUES THEY ARE, separated by a space and in the order they are applied in - the
// disable first, because it decides whether the selection is reached at all. One record answers as itself, so an operator
// reading a single preference sees exactly what was written, and a device with neither answers empty: "nothing is stored"
// is a fact somebody asked for and not an error.
fn rendered(policy: Policy) -> String {
	let mut text = String::new();
	if policy.disabled {
		text.push_str(DISABLED);
	}
	if let Some(driver) = &policy.selected {
		if policy.disabled {
			text.push(' ');
		}
		text.push_str(SELECT_VALUE);
		text.push_str(driver);
	}
	text
}

// ANSWER A REQUEST THAT WAS KEPT, as the interface's own dispatcher would have written the answer: the correlation it was
// asked with, whether it is a value or an error, and the one or the other. A caller that cannot be answered is one that
// has gone, or has stopped reading, and its slot is given back - unless it is the endpoint's root, which is no client's.
fn reply<T>(clients: &mut CatalogueClients, caller: Caller, answer: Result<T, Error>, value: impl FnOnce(&T, &mut VecWriter) -> Option<()>) {
	let mut out = VecWriter::new();
	let written = out.u32(caller.correlation).and_then(|()| match &answer {
		Ok(answer) => out.u8(1).and_then(|()| value(answer, &mut out)),
		Err(error) => out.u8(0).and_then(|()| error.write(&mut out)),
	});
	let sent = written.and_then(|()| out.into_inner()).is_some_and(|bytes| reply_or_retire(caller.channel, &bytes, 0));
	if !sent && let Some(at) = clients.live().iter().position(|client| *client == caller.channel) {
		say_line(&[b"a device-policy client closed its connection before it was answered; the slot is given back"]);
		clients.retire(at);
	}
}

// A request that has to wait for the owner.
pub(super) enum Asked {
	Apply(Edit),
	Stored(String),
}

// The operator's endpoint, served by this program and reached only through the one connection PermissionManager mints for
// the operator path.
//
// WHAT NEEDS THE OWNER IS NOT ANSWERED HERE. `apply` and `stored` say what was asked in `asked`, and the caller keeps it
// with who asked; the error they return is never sent.
pub(super) struct PolicyView<'a> {
	pub(super) nodes: &'a [Node],
	pub(super) asked: Option<Asked>,
}

impl device_policy_admin::Service for PolicyView<'_> {
	fn apply(&mut self, index: u32, verb: PolicyVerb, artifact: String) -> Result<PolicyOutcome, Error> {
		let Some(node) = self.nodes.iter().find(|node| node.index == index as u64) else {
			return Ok(PolicyOutcome::NoSuchDevice);
		};
		self.asked = Some(Asked::Apply(Edit { device: device_of(node), verb, artifact }));
		Err(Error::Again)
	}

	fn incident(&mut self, index: u32) -> Result<proto::system::IncidentReport, Error> {
		let Some(node) = self.nodes.iter().find(|node| node.index == index as u64) else {
			return Err(Error::NotFound);
		};
		// A BINDING THAT HAS NEVER FAILED ANSWERS `present: false`, not an error. "Nothing has gone
		// wrong here" is a fact an operator asked for; an error would read as "the question could
		// not be answered", which is a different thing.
		let Some(report) = node.incident_report else {
			return Ok(proto::system::IncidentReport { present: false, bus: 0, dev: 0, func: 0, generation: 0, state: proto::system::BindingState::Unbound, cause: proto::system::FailureCause::None, last_opcode: 0, silent_for: 0, attempts: 0, domain_known: false, memory_used: 0, memory_peak: 0, handles_used: 0, threads_used: 0, dma_used: 0, platform: None });
		};
		let domain = report.domain.unwrap_or_default();
		Ok(proto::system::IncidentReport { present: true, bus: report.binding.bus as u32, dev: report.binding.dev as u32, func: report.binding.func as u32, generation: report.binding.generation, state: binding_state_wire(report.state), cause: failure_cause_wire(Some(report.cause)), last_opcode: report.last_opcode as u32, silent_for: report.silent_for, attempts: report.attempts, domain_known: report.domain.is_some(), memory_used: domain.memory_used, memory_peak: domain.memory_peak, handles_used: domain.handles_used, threads_used: domain.threads_used, dma_used: domain.dma_used, platform: report.binding.platform })
	}

	fn stored(&mut self, index: u32) -> Result<String, Error> {
		let Some(node) = self.nodes.iter().find(|node| node.index == index as u64) else {
			return Err(Error::NotFound);
		};
		self.asked = Some(Asked::Stored(device_name(node)));
		Err(Error::Again)
	}
}

// ONE INCIDENT AS IT IS STORED. A compact text row rather than the wire struct: whoever reads it after this program is gone
// is reading it through an ordinary configuration `get`, not through a typed endpoint that no longer exists.
fn incident_text(node: &Node, report: &Diagnostic) -> String {
	let mut value = String::new();
	let mut number = [0u8; 20];
	let mut push_number = |value: &mut String, n: u64| {
		let written = decimal(n, &mut number);
		value.push_str(core::str::from_utf8(&number[..written]).unwrap_or("0"));
	};
	value.push_str("cause=");
	value.push_str(core::str::from_utf8(report.cause.name()).unwrap_or("?"));
	value.push_str(" state=");
	value.push_str(core::str::from_utf8(report.state.name()).unwrap_or("?"));
	value.push_str(" gen=");
	push_number(&mut value, report.binding.generation);
	value.push_str(" attempts=");
	push_number(&mut value, report.attempts as u64);
	value.push_str(" last-opcode=");
	push_number(&mut value, report.last_opcode as u64);
	value.push_str(" silent-for=");
	push_number(&mut value, report.silent_for);
	// AND THE WHOLE TYPED RECORD, not the half of it that fitted a summary line.
	//
	// This wrote cause, state, generation, attempts, opcode and silence and dropped the
	// device's address and every Domain counter - so the persisted copy could not answer
	// what the live endpoint answers, and "the snapshot outlives the manager" was true of a
	// summary rather than of the report. A reader that finds fewer fields than the schema
	// has cannot tell a record written before this from one whose driver had no Domain.
	// THE ROW NUMBER IS NOT RECORDED, AND WAS (corrected 2026-08-30).
	//
	// It was added so `lsdev --incident N` could find one record rather than list them all,
	// and it made the record wrong in a way listing never was. The key is the device's
	// ADDRESS because that is what identifies it across boots; `node.index` is this boot's
	// position in an inventory whose order and membership can change. A record written when
	// device 3 was the NIC, read in a boot where row 3 is the audio controller, matched -
	// and several old records could match one row. A field that is only correct until the
	// next boot is worse in a record whose whole purpose is to outlive the manager.
	//
	// The address below is what a reader matches on now, and `lsdev` asks by address on the
	// path where the manager is gone. Where the manager is alive it answers by index itself,
	// from the live inventory that gives the number meaning.
	value.push_str(" at=");
	if report.binding.platform.is_some() {
		value.push_str(&String::from_utf8_lossy(node.info.platform.identity()));
	} else {
		push_number(&mut value, report.binding.bus as u64);
		value.push(':');
		push_number(&mut value, report.binding.dev as u64);
		value.push('.');
		push_number(&mut value, report.binding.func as u64);
	}
	// `domain=` is absent when the Domain was already gone or never made, which is itself
	// worth recording rather than reporting zeros - the same distinction the live report
	// carries as `domain_known`.
	if let Some(domain) = report.domain {
		value.push_str(" domain=1 memory=");
		push_number(&mut value, domain.memory_used);
		value.push_str(" peak=");
		push_number(&mut value, domain.memory_peak);
		value.push_str(" handles=");
		push_number(&mut value, domain.handles_used);
		value.push_str(" threads=");
		push_number(&mut value, domain.threads_used);
		value.push_str(" dma=");
		push_number(&mut value, domain.dma_used);
	} else {
		value.push_str(" domain=0");
	}
	value
}
