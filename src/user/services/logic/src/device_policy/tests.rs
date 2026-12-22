use super::*;
use crate::config_owner::{Arrived, REPLY_BYTES, Sent};
use alloc::rc::Rc;
use alloc::string::ToString;
use alloc::{format, vec};
use base_proto::codec::Handles;
use config_proto::generated::liber::config::v1::{ConfigEntry, config};
use core::cell::RefCell;

fn text(value: &str) -> String {
	value.to_string()
}

fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
	entries.iter().map(|(key, value)| (text(key), text(value))).collect()
}

// ---- the records and the boot's snapshot

#[test]
fn a_devices_records_are_named_after_its_identity() {
	assert_eq!(disable_key("0.5.0"), "device.policy.0.5.0");
	assert_eq!(select_key("platform.dt:/soc/tpm@0"), "device.policy.platform.dt:/soc/tpm@0.select");
	assert_eq!(incident_key("0.5.0"), "device.policy.incident.0.5.0");
}

#[test]
fn a_snapshot_keeps_the_device_records_and_nothing_else() {
	let snapshot = Snapshot::of(&pairs(&[
		("system.name", "LiberSystem"),
		("device.policy.0.5.0", "disabled"),
		("device.policy.0.5.0.select", "select=e1000"),
		("device.policy.0.6.0.select", "select=virtio_net"),
		("device.policy.0.7.0", "something else"),
		("device.policy.0.8.0.select", "virtio_net"),
		("device.policy.platform.dt:/soc/tpm@0", "disabled"),
		("device.policy.incident.0.9.0", "disabled"),
		("device.policy.incident-at.3", "disabled"),
	]));
	assert_eq!(snapshot.policy("0.5.0"), Policy { disabled: true, selected: Some(text("e1000")) });
	assert_eq!(snapshot.policy("0.6.0"), Policy { disabled: false, selected: Some(text("virtio_net")) });
	assert_eq!(snapshot.policy("platform.dt:/soc/tpm@0"), Policy { disabled: true, selected: None });
	for nothing in ["0.7.0", "0.8.0", "0.9.0", "incident.0.9.0", "0.5.0.select", "never seen"] {
		assert_eq!(snapshot.policy(nothing), Policy::default(), "{nothing}");
	}
}

#[test]
fn an_incident_is_stale_when_its_device_is_not_here() {
	let present = |device: &str| device == "0.5.0";
	assert!(!is_stale_incident("device.policy.incident.0.5.0", present));
	assert!(is_stale_incident("device.policy.incident.0.6.0", present));
	assert!(is_stale_incident("device.policy.incident-at.5", present));
	assert!(!is_stale_incident("device.policy.0.6.0", present), "a preference for a device that is away is kept");
	assert!(!is_stale_incident("system.name", present));
}

// ---- the store, against the interface's own dispatcher

#[derive(Default)]
struct Line {
	requests: VecDeque<Vec<u8>>,
	replies: VecDeque<Vec<u8>>,
	closed: bool,
}

struct Near(Rc<RefCell<Line>>);

impl Connection for Near {
	fn send(&mut self, message: &[u8]) -> Sent {
		let mut line = self.0.borrow_mut();
		if line.closed {
			return Sent::Closed;
		}
		line.requests.push_back(message.to_vec());
		Sent::Delivered
	}
	fn poll(&mut self) -> Arrived {
		let mut line = self.0.borrow_mut();
		match line.replies.pop_front() {
			Some(reply) => Arrived::Message(reply),
			None if line.closed => Arrived::Closed,
			None => Arrived::Nothing,
		}
	}
}

struct Tree {
	entries: Vec<(String, String)>,
	refuse: Option<Error>,
}

impl config::Service for Tree {
	fn get(&mut self, key: String) -> Result<String, Error> {
		if let Some(error) = self.refuse {
			return Err(error);
		}
		self.entries.iter().find(|(held, _)| *held == key).map(|(_, value)| value.clone()).ok_or(Error::NotFound)
	}
	fn list(&mut self) -> Result<Vec<ConfigEntry>, Error> {
		Ok(self.entries.iter().map(|(key, value)| ConfigEntry { key: key.clone(), value: value.clone() }).collect())
	}
	fn set(&mut self, entry: ConfigEntry) -> Result<(), Error> {
		if let Some(error) = self.refuse {
			return Err(error);
		}
		self.entries.retain(|(held, _)| *held != entry.key);
		self.entries.push((entry.key, entry.value));
		Ok(())
	}
	fn remove(&mut self, key: String) -> Result<(), Error> {
		if let Some(error) = self.refuse {
			return Err(error);
		}
		self.entries.retain(|(held, _)| *held != key);
		Ok(())
	}
	fn seal(&mut self) -> Result<(), Error> {
		Ok(())
	}
}

// THE CALLER'S SIDE: the devices in its rows, and what each piece of finished work did to them. A device is bound only
// when both of its records are in and neither disables it.
struct World {
	store: Store<Near, (u64, Write)>,
	line: Rc<RefCell<Line>>,
	tree: Tree,
	rows: Vec<Option<Row>>,
	arrivals: u64,
	acknowledged: Vec<(Caller, Edited)>,
	queried: Vec<(Caller, Result<Policy, Error>)>,
	incidents: Vec<(Device, u64, bool)>,
	keys: Vec<Option<Vec<String>>>,
	waiting: Vec<Device>,
	now: u64,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct Row {
	arrival: u64,
	name: String,
	decided: Option<Policy>,
	binds: u32,
}

impl World {
	fn new(entries: &[(&str, &str)]) -> World {
		let line = Rc::new(RefCell::new(Line::default()));
		let mut store = Store::new(REQUEST_TICKS);
		assert!(!store.taken_over());
		assert_eq!(store.replace(Near(line.clone()), 0), None);
		assert!(store.taken_over());
		World { store, line, tree: Tree { entries: pairs(entries), refuse: None }, rows: vec![None; 4], arrivals: 0, acknowledged: Vec::new(), queried: Vec::new(), incidents: Vec::new(), keys: Vec::new(), waiting: Vec::new(), now: 0 }
	}

	fn arrive(&mut self, index: u64, name: &str) -> Device {
		self.arrivals += 1;
		let device = Device { index, arrival: self.arrivals };
		self.rows[index as usize] = Some(Row { arrival: device.arrival, name: text(name), decided: None, binds: 0 });
		self.store.look_up(device, text(name));
		self.pass();
		device
	}

	fn depart(&mut self, device: Device) {
		self.rows[device.index as usize] = None;
		self.store.forget_device(device);
		self.pass();
	}

	fn write(&mut self, caller: Caller, row: u64, key: &str, value: Option<&str>) {
		self.store.edit(caller, (row, Write { key: text(key), value: value.map(text) }));
		self.pass();
	}

	// One pass of the supervisor's loop.
	fn pass(&mut self) {
		while let Some(done) = self.store.drive(self.now, |(_, write)| Some(write.clone())) {
			match done {
				Done::Decided { device, name, policy } => {
					let row = self.rows[device.index as usize].as_mut().filter(|row| row.arrival == device.arrival && row.name == name).expect("a decision names the device that is there");
					row.binds += u32::from(!policy.disabled);
					row.decided = Some(policy);
				}
				Done::Edited { caller, ended, .. } => self.acknowledged.push((caller, ended)),
				Done::Queried { caller, stored } => self.queried.push((caller, stored)),
				Done::Incident { device, serial, stored } => self.incidents.push((device, serial, stored)),
				Done::Keys(keys) => self.keys.push(keys),
				Done::Waiting { device } => self.waiting.push(device),
			}
		}
	}

	fn after(&mut self, ticks: u64) {
		self.now += ticks;
		self.pass();
	}

	// The service takes its next request; the reply is held.
	fn take(&mut self) -> Vec<u8> {
		let request = self.line.borrow_mut().requests.pop_front().expect("a request was sent");
		let mut reply = vec![0u8; REPLY_BYTES];
		let written = config::dispatch(&mut self.tree, &request, &mut Handles::new(), &mut reply, &mut Handles::new()).expect("a request the interface knows");
		reply.truncate(written);
		reply
	}

	fn deliver(&mut self, reply: Vec<u8>) {
		self.line.borrow_mut().replies.push_back(reply);
		self.pass();
	}

	fn serve(&mut self) {
		let reply = self.take();
		self.deliver(reply);
	}

	fn serve_all(&mut self) {
		while !self.line.borrow().requests.is_empty() {
			self.serve();
		}
	}

	fn reconnect(&mut self) {
		self.line = Rc::new(RefCell::new(Line::default()));
		if let Some(Done::Edited { caller, ended, .. }) = self.store.replace(Near(self.line.clone()), self.now) {
			self.acknowledged.push((caller, ended));
		}
		self.pass();
	}

	fn row(&self, index: u64) -> &Row {
		self.rows[index as usize].as_ref().expect("a device is there")
	}
}

const REQUEST_TICKS: u64 = 500;
const OPERATOR: Caller = Caller { channel: 40, correlation: 7 };
const OTHER: Caller = Caller { channel: 41, correlation: 7 };

#[test]
fn an_arrival_is_decided_by_both_of_its_records() {
	for (entries, decided) in [
		(&[][..], Policy::default()),
		(&[("device.policy.0.5.0", "disabled")], Policy { disabled: true, selected: None }),
		(&[("device.policy.0.5.0.select", "select=e1000")], Policy { disabled: false, selected: Some(text("e1000")) }),
		(&[("device.policy.0.5.0", "disabled"), ("device.policy.0.5.0.select", "select=e1000")], Policy { disabled: true, selected: Some(text("e1000")) }),
	] {
		let mut world = World::new(entries);
		world.arrive(1, "0.5.0");
		world.serve();
		assert_eq!(world.row(1).decided, None, "half an answer decides nothing");
		world.serve();
		assert_eq!(world.row(1).decided.as_ref(), Some(&decided));
		assert_eq!(world.row(1).binds, u32::from(!decided.disabled));
	}
}

#[test]
fn a_reply_for_the_device_that_left_decides_nothing_for_the_one_in_its_place() {
	// A's reply is held where the reply is for its disable, and where it is for its selection.
	for held_read in 0..2 {
		let mut world = World::new(&[("device.policy.0.6.0", "disabled"), ("device.policy.0.5.0.select", "select=stale")]);
		let departed = world.arrive(1, "0.5.0");
		for _ in 0..held_read {
			world.serve();
		}
		let held = world.take();
		world.depart(departed);
		world.arrive(1, "0.6.0");
		world.write(OPERATOR, 2, "device.policy.0.7.0", Some("disabled"));
		// A's late answer, while B waits for its disable: `not found` would be B's permission to bind.
		world.deliver(held);
		assert_eq!((world.row(1).decided.clone(), world.row(1).binds), (None, 0), "held at read {held_read}");
		assert!(world.acknowledged.is_empty());
		world.serve();
		world.serve();
		assert_eq!(world.row(1).decided, Some(Policy { disabled: true, selected: None }));
		assert_eq!(world.row(1).binds, 0);
		assert!(world.acknowledged.is_empty(), "the write is not answered by a lookup's reply");
		world.serve();
		assert_eq!(world.acknowledged, [(OPERATOR, Edited::Stored)]);
	}
}

#[test]
fn a_lookup_that_timed_out_is_made_again_whole_and_its_late_reply_is_dropped() {
	let mut world = World::new(&[("device.policy.0.6.0", "disabled")]);
	world.arrive(1, "0.6.0");
	world.serve();
	let late = world.take();
	world.after(REQUEST_TICKS);
	assert_eq!(world.row(1).decided, None);
	world.write(OPERATOR, 1, "device.policy.0.6.0.select", Some("select=e1000"));
	world.deliver(late);
	assert!(world.acknowledged.is_empty() && world.row(1).decided.is_none());
	world.serve();
	assert_eq!(world.acknowledged, [(OPERATOR, Edited::Stored)]);
	assert!(world.line.borrow().requests.is_empty(), "the lookup waits its delay");
	assert_eq!(world.store.wake_at(world.now), world.now + RETRY_FIRST);
	world.after(RETRY_FIRST);
	world.serve_all();
	assert_eq!(world.row(1).decided, Some(Policy { disabled: true, selected: Some(text("e1000")) }), "both records as they are now");
}

#[test]
fn an_unresolved_owner_keeps_the_device_unbound_until_it_can_answer() {
	for error in [Error::Again, Error::Io] {
		let mut world = World::new(&[("device.policy.0.6.0", "disabled")]);
		world.tree.refuse = Some(error);
		let device = world.arrive(1, "0.6.0");
		let mut waited = Vec::new();
		for _ in 0..6 {
			world.serve_all();
			let due = world.store.wake_at(world.now);
			waited.push(due - world.now);
			world.after(due - world.now);
		}
		assert_eq!(waited, [50, 100, 200, 400, 800, 800]);
		assert_eq!(world.waiting, [device], "said once, however many times it is asked for again");
		assert_eq!((world.row(1).decided.clone(), world.row(1).binds), (None, 0));
		world.tree.refuse = None;
		world.serve_all();
		world.after(RETRY_LONGEST);
		world.serve_all();
		assert_eq!(world.row(1).decided, Some(Policy { disabled: true, selected: None }));
		assert_eq!(world.row(1).binds, 0);
	}
}

#[test]
fn a_new_owner_is_asked_at_once_and_from_the_first_record() {
	let mut world = World::new(&[("device.policy.0.6.0", "disabled")]);
	world.arrive(1, "0.6.0");
	world.serve();
	world.line.borrow_mut().closed = true;
	world.pass();
	assert!(world.store.connection().is_none());
	assert_eq!(world.store.wake_at(world.now), 0, "nothing to ask it on, so nothing to wake for");
	world.arrive(2, "0.7.0");
	world.after(10_000);
	assert_eq!((world.row(1).binds, world.row(2).binds), (0, 0));
	world.reconnect();
	world.serve_all();
	assert_eq!(world.row(1).decided, Some(Policy { disabled: true, selected: None }));
	assert_eq!((world.row(1).binds, world.row(2).binds), (0, 1));
}

#[test]
fn an_owner_replaced_in_the_middle_of_a_lookup_leaves_no_half_of_it() {
	let mut world = World::new(&[]);
	world.arrive(1, "0.6.0");
	world.serve();
	world.tree.entries = pairs(&[("device.policy.0.6.0", "disabled")]);
	world.reconnect();
	world.serve_all();
	assert_eq!(world.row(1).decided, Some(Policy { disabled: true, selected: None }), "the first read of the old connection said there was no disable");
}

#[test]
fn a_lost_acknowledgement_is_uncertain_and_cannot_complete_the_next_edit() {
	let mut world = World::new(&[]);
	world.write(OPERATOR, 1, "device.policy.0.5.0", Some("disabled"));
	let late = world.take();
	world.after(REQUEST_TICKS);
	assert_eq!(world.acknowledged, [(OPERATOR, Edited::Uncertain)]);
	world.tree.refuse = Some(Error::Io);
	world.write(OTHER, 2, "device.policy.0.6.0", Some("disabled"));
	world.deliver(late);
	assert_eq!(world.acknowledged.len(), 1, "the late success is not the second edit's");
	world.serve();
	assert_eq!(world.acknowledged, [(OPERATOR, Edited::Uncertain), (OTHER, Edited::Refused)]);
}

#[test]
fn how_an_edit_ends_says_what_is_known_about_it() {
	// The service's refusal, and its word that it does not know.
	for (error, ended) in [(Error::Denied, Edited::Refused), (Error::Io, Edited::Refused), (Error::Again, Edited::Refused), (Error::CommitUncertain, Edited::Uncertain)] {
		let mut world = World::new(&[]);
		world.tree.refuse = Some(error);
		world.write(OPERATOR, 1, "device.policy.0.5.0", None);
		world.serve();
		assert_eq!(world.acknowledged, [(OPERATOR, ended)], "{error:?}");
	}
	// A connection that closed after it was delivered, and one that was already gone.
	let mut world = World::new(&[]);
	world.write(OPERATOR, 1, "device.policy.0.5.0", Some("disabled"));
	world.line.borrow_mut().closed = true;
	world.pass();
	world.write(OTHER, 1, "device.policy.0.5.0", Some("disabled"));
	assert_eq!(world.acknowledged, [(OPERATOR, Edited::Uncertain), (OTHER, Edited::Refused)]);
	// And one a replacement found delivered: it is not made again.
	let mut world = World::new(&[]);
	world.write(OPERATOR, 1, "device.policy.0.5.0", Some("disabled"));
	world.reconnect();
	assert_eq!(world.acknowledged, [(OPERATOR, Edited::Uncertain)]);
	assert!(world.line.borrow().requests.is_empty());
}

#[test]
fn an_edit_is_decided_when_its_turn_comes() {
	let mut world = World::new(&[]);
	world.store.edit(OPERATOR, (1, Write { key: text("a"), value: None }));
	world.store.edit(OTHER, (2, Write { key: text("b"), value: None }));
	let mut decided = Vec::new();
	let mut decide = |edit: &(u64, Write)| {
		decided.push(edit.0);
		if edit.0 == 1 { Some(edit.1.clone()) } else { None }
	};
	assert_eq!(world.store.drive(0, &mut decide), None);
	let reply = world.take();
	world.line.borrow_mut().replies.push_back(reply);
	assert!(matches!(world.store.drive(1, &mut decide), Some(Done::Edited { caller: OPERATOR, ended: Edited::Stored, .. })));
	assert!(matches!(world.store.drive(1, &mut decide), Some(Done::Edited { caller: OTHER, ended: Edited::NothingToWrite, .. })));
	assert_eq!(decided, [1, 2]);
	assert!(world.line.borrow().requests.is_empty(), "an edit with nothing to write sends nothing");
}

#[test]
fn an_incident_and_a_query_between_a_lookup_and_an_edit_each_get_their_own_answer() {
	let mut world = World::new(&[("device.policy.0.5.0", "disabled"), ("device.policy.0.6.0.select", "select=e1000")]);
	let device = world.arrive(1, "0.6.0");
	world.store.incident(device, 9, Write { key: incident_key("0.6.0"), value: Some(text("cause=hung")) });
	world.store.query(OPERATOR, text("0.5.0"));
	world.store.edit(OTHER, (1, Write { key: text("device.policy.0.6.0"), value: Some(text("disabled")) }));
	assert!(world.store.owes(40) && world.store.owes(41) && !world.store.owes(42));
	for (step, (binds, incidents, queries, edits)) in [(0, 0, 0, 0), (1, 0, 0, 0), (1, 1, 0, 0), (1, 1, 0, 0), (1, 1, 1, 0), (1, 1, 1, 1)].into_iter().enumerate() {
		world.serve();
		assert_eq!((world.row(1).binds, world.incidents.len(), world.queried.len(), world.acknowledged.len()), (binds, incidents, queries, edits), "after reply {step}");
	}
	assert_eq!(world.incidents, [(device, 9, true)]);
	assert_eq!(world.queried, [(OPERATOR, Ok(Policy { disabled: true, selected: None }))]);
	assert_eq!(world.acknowledged, [(OTHER, Edited::Stored)]);
	assert!(!world.store.owes(40) && !world.store.owes(41));
}

#[test]
fn a_query_is_not_answered_from_half_of_what_is_stored() {
	for failed_read in 0..2 {
		let mut world = World::new(&[("device.policy.0.5.0", "disabled")]);
		world.store.query(OPERATOR, text("0.5.0"));
		world.pass();
		for _ in 0..failed_read {
			world.serve();
		}
		world.tree.refuse = Some(Error::Io);
		world.serve();
		assert_eq!(world.queried, [(OPERATOR, Err(Error::Io))]);
	}
}

#[test]
fn an_incident_that_was_not_stored_is_offered_again() {
	let mut world = World::new(&[]);
	let device = Device { index: 1, arrival: 1 };
	world.tree.refuse = Some(Error::Again);
	world.store.incident(device, 3, Write { key: incident_key("0.5.0"), value: Some(text("cause=hung")) });
	world.pass();
	world.serve();
	world.store.incident(device, 3, Write { key: incident_key("0.5.0"), value: Some(text("cause=hung")) });
	world.pass();
	world.after(REQUEST_TICKS);
	assert_eq!(world.incidents, [(device, 3, false), (device, 3, false)], "refused, and not answered");
}

#[test]
fn the_owners_keys_are_listed_and_a_stale_one_removed() {
	let mut world = World::new(&[("device.policy.incident.0.5.0", "x"), ("system.name", "LiberSystem")]);
	world.store.keys();
	world.store.forget(text("device.policy.incident.0.5.0"));
	world.pass();
	world.serve_all();
	assert_eq!(world.keys, [Some(vec![text("device.policy.incident.0.5.0"), text("system.name")])]);
	assert_eq!(world.tree.entries, pairs(&[("system.name", "LiberSystem")]));
}

#[test]
fn time_the_caller_did_not_drive_the_queue_is_not_time_the_owner_was_silent() {
	let mut world = World::new(&[]);
	world.write(OPERATOR, 1, "device.policy.0.5.0", Some("disabled"));
	let reply = world.take();
	// The machine slept: the pass after it finds the deadline long gone and the reply not in yet.
	world.now += 100_000;
	world.store.resume(world.now);
	world.pass();
	assert!(world.acknowledged.is_empty());
	world.deliver(reply);
	assert_eq!(world.acknowledged, [(OPERATOR, Edited::Stored)]);
}

#[test]
fn many_arrivals_are_each_decided_by_their_own_records() {
	let entries: Vec<(String, String)> = (0..4).filter(|n| n % 2 == 0).map(|n| (format!("device.policy.0.{n}.0"), text("disabled"))).collect();
	let mut world = World::new(&[]);
	world.tree.entries = entries;
	for n in 0..4u64 {
		world.arrive(n, &format!("0.{n}.0"));
	}
	world.serve_all();
	assert_eq!((0..4).map(|n| world.row(n).binds).collect::<Vec<_>>(), [0, 1, 0, 1]);
}
