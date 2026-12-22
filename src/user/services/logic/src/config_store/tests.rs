use super::*;
use crate::config_tree::{RELOAD_FIRST, decode, encode};
use alloc::rc::Rc;
use alloc::string::ToString;
use alloc::vec;
use base_proto::codec::Handles;
use config_proto::generated::liber::config::v1::{ConfigEntry, config};
use core::cell::RefCell;

const OWNER: Caller = Caller { connection: 7, owns: Some(Namespace::DevicePolicy) };
const ORDINARY: Caller = Caller { connection: 8, owns: None };
const DEVICE: &str = "device.policy.pci-1af4-1000-0-3-0";
const SELECT: &str = "device.policy.pci-1af4-1000-0-3-0.select";

// What the volume holds, and what it is made to answer with.
struct Disk {
	file: Option<Vec<u8>>,
	unreadable: bool,
	next_write: Written,
	// Whether an uncertain write reached the disk after all.
	lands: bool,
	reads: usize,
	writes: usize,
}

#[derive(Clone)]
struct Shared(Rc<RefCell<Disk>>);

impl Shared {
	fn holding(entries: &[(&str, &str)]) -> Shared {
		Shared::with(Some(encode(entries.iter().copied())))
	}
	fn with(file: Option<Vec<u8>>) -> Shared {
		Shared(Rc::new(RefCell::new(Disk { file, unreadable: false, next_write: Written::Stored, lands: false, reads: 0, writes: 0 })))
	}
	fn stored(&self, key: &str) -> Option<String> {
		let disk = self.0.borrow();
		decode(disk.file.as_ref()?).entries.into_iter().find(|(held, _)| held == key).map(|(_, value)| value)
	}
}

impl Volume for Shared {
	fn read(&mut self) -> Read {
		let mut disk = self.0.borrow_mut();
		disk.reads += 1;
		if disk.unreadable {
			return Read::Unreadable;
		}
		disk.file.as_ref().map_or(Read::Absent, |bytes| Read::Tree(decode(bytes)))
	}
	fn write(&mut self, bytes: &[u8]) -> Written {
		let mut disk = self.0.borrow_mut();
		disk.writes += 1;
		let ended = core::mem::replace(&mut disk.next_write, Written::Stored);
		if ended == Written::Stored || (ended == Written::Uncertain && disk.lands) {
			disk.file = Some(bytes.to_vec());
		}
		ended
	}
}

fn defaults() -> Vec<(String, String)> {
	vec![("system.name".to_string(), "LiberSystem".to_string()), ("log.boots".to_string(), "8".to_string())]
}

fn text(value: &str) -> String {
	value.to_string()
}

#[test]
fn a_stored_tree_lies_over_the_defaults() {
	let disk = Shared::holding(&[("log.boots", "3"), ("mine", "kept"), (DEVICE, "disabled")]);
	let store = Store::load(defaults(), Some(disk), 0);
	assert!(store.is_settled());
	assert_eq!(store.get("log.boots"), Ok("3"));
	assert_eq!(store.get("system.name"), Ok("LiberSystem"));
	assert_eq!(store.get("mine"), Ok("kept"));
	assert_eq!(store.get(DEVICE), Ok("disabled"));
	assert_eq!(store.get(SELECT), Err(Error::NotFound));
}

#[test]
fn a_confirmed_absence_is_the_first_use() {
	let disk = Shared::with(None);
	let mut store = Store::load(defaults(), Some(disk.clone()), 0);
	assert_eq!(store.get(DEVICE), Err(Error::NotFound));
	assert_eq!(store.set(ORDINARY, text("log.boots"), text("4"), 1), Ok(()));
	assert_eq!(disk.stored("log.boots").as_deref(), Some("4"));
	assert_eq!(disk.stored("system.name").as_deref(), Some("LiberSystem"));
}

#[test]
fn an_unreadable_tree_answers_no_policy_question_and_takes_no_edit() {
	let disk = Shared::holding(&[(DEVICE, "disabled"), (SELECT, "select=virtio_net"), ("log.boots", "3")]);
	disk.0.borrow_mut().unreadable = true;
	let mut store = Store::load(defaults(), Some(disk.clone()), 0);
	assert_eq!(store.get(DEVICE), Err(Error::Again));
	assert_eq!(store.get("service.restart.log_service"), Err(Error::Again));
	assert_eq!(store.list().err(), Some(Error::Again));
	// The fallback still serves a reader that only wants a value.
	assert_eq!(store.get("log.boots"), Ok("8"));
	// And nothing is written over the tree nobody has read, whoever asks.
	assert_eq!(store.set(ORDINARY, text("system.name"), text("x"), 1), Err(Error::Again));
	assert_eq!(store.set(OWNER, text(DEVICE), text("disabled"), 1), Err(Error::Again));
	assert_eq!(store.remove(OWNER, DEVICE, 1), Err(Error::Again));
	assert_eq!(disk.0.borrow().writes, 0);
	// Having no right to a key is said before anything about the tree is.
	assert_eq!(store.set(ORDINARY, text(DEVICE), text("disabled"), 1), Err(Error::Denied));
	assert_eq!(store.remove(ORDINARY, DEVICE, 1), Err(Error::Denied));
}

#[test]
fn a_recovered_tree_is_installed_whole_and_leaves_the_connections_as_they_were() {
	let disk = Shared::holding(&[(DEVICE, "disabled"), (SELECT, "select=virtio_net"), ("log.boots", "3")]);
	disk.0.borrow_mut().unreadable = true;
	let mut store = Store::load(defaults(), Some(disk.clone()), 100);
	assert_eq!(store.seal(ORDINARY.connection), Ok(()));
	disk.0.borrow_mut().unreadable = false;
	// Not before the delay, however often it is asked.
	assert!(!store.refresh(100 + RELOAD_FIRST - 1));
	assert_eq!(disk.0.borrow().reads, 1);
	assert!(store.refresh(100 + RELOAD_FIRST));
	assert_eq!(store.get(DEVICE), Ok("disabled"));
	assert_eq!(store.get(SELECT), Ok("select=virtio_net"));
	assert_eq!(store.get("log.boots"), Ok("3"));
	assert_eq!(store.set(ORDINARY, text("system.name"), text("x"), 200), Err(Error::Denied));
	assert_eq!(store.remove(OWNER, DEVICE, 200), Ok(()));
	assert_eq!(disk.stored(DEVICE), None);
	assert_eq!(disk.stored(SELECT).as_deref(), Some("select=virtio_net"));
	// A settled tree is not read again.
	assert!(!store.refresh(10_000));
	assert_eq!(disk.0.borrow().reads, 2);
}

#[test]
fn a_torn_tree_keeps_its_records_for_ordinary_reads_and_is_not_written_over() {
	let mut bytes = encode([("log.boots", "3"), (DEVICE, "disabled")].into_iter());
	bytes.truncate(bytes.len() - 4);
	let disk = Shared::with(Some(bytes.clone()));
	let mut store = Store::load(defaults(), Some(disk.clone()), 0);
	assert_eq!(store.get("log.boots"), Ok("3"));
	assert_eq!(store.get(DEVICE), Err(Error::Io));
	assert_eq!(store.list().err(), Some(Error::Io));
	assert_eq!(store.set(ORDINARY, text("system.name"), text("x"), 1), Err(Error::Io));
	assert_eq!(disk.0.borrow().file.as_ref(), Some(&bytes));
}

#[test]
fn a_tree_kept_in_memory_by_design_takes_edits() {
	let mut store = Store::<Shared>::load(defaults(), None, 0);
	assert!(store.is_settled());
	assert_eq!(store.set(ORDINARY, text("mine"), text("1"), 0), Ok(()));
	assert_eq!(store.get("mine"), Ok("1"));
	assert_eq!(store.set(OWNER, text(DEVICE), text("disabled"), 0), Ok(()));
	assert_eq!(store.remove(OWNER, DEVICE, 0), Ok(()));
	assert_eq!(store.get(DEVICE), Err(Error::NotFound));
}

#[test]
fn a_refused_write_leaves_the_tree_as_it_was() {
	let disk = Shared::holding(&[(DEVICE, "disabled")]);
	let mut store = Store::load(defaults(), Some(disk.clone()), 0);
	disk.0.borrow_mut().next_write = Written::Refused;
	assert_eq!(store.remove(OWNER, DEVICE, 1), Err(Error::Io));
	assert_eq!(store.get(DEVICE), Ok("disabled"));
	disk.0.borrow_mut().next_write = Written::Refused;
	assert_eq!(store.set(OWNER, text(SELECT), text("select=x"), 1), Err(Error::Io));
	assert_eq!(store.get(SELECT), Err(Error::NotFound));
	// A definite refusal is not a reason to doubt the tree held.
	assert!(store.is_settled());
	assert_eq!(store.set(OWNER, text(SELECT), text("select=x"), 1), Ok(()));
}

#[test]
fn an_uncertain_write_is_settled_by_reading_the_volume_again() {
	for lands in [false, true] {
		let disk = Shared::holding(&[("log.boots", "3")]);
		let mut store = Store::load(defaults(), Some(disk.clone()), 0);
		{
			let mut disk = disk.0.borrow_mut();
			disk.next_write = Written::Uncertain;
			disk.lands = lands;
		}
		assert_eq!(store.set(OWNER, text(DEVICE), text("disabled"), 10), Err(Error::CommitUncertain));
		assert_eq!(store.get(DEVICE), Err(Error::Again));
		assert_eq!(store.set(ORDINARY, text("system.name"), text("x"), 11), Err(Error::Again));
		assert_eq!(disk.0.borrow().writes, 1);
		assert!(store.refresh(10 + RELOAD_FIRST));
		assert_eq!(store.get(DEVICE), if lands { Ok("disabled") } else { Err(Error::NotFound) });
		assert_eq!(store.get("log.boots"), Ok("3"));
	}
}

#[test]
fn nothing_outside_an_owned_namespace_is_removed() {
	let mut store = Store::load(defaults(), Some(Shared::with(None)), 0);
	assert_eq!(store.remove(OWNER, "system.name", 0), Err(Error::Denied));
	assert_eq!(store.remove(OWNER, DEVICE, 0), Ok(()));
	assert_eq!(store.seal(OWNER.connection), Ok(()));
	assert_eq!(store.remove(OWNER, DEVICE, 0), Err(Error::Denied));
	assert_eq!(store.set(OWNER, text(DEVICE), text("disabled"), 0), Err(Error::Denied));
	assert_eq!(store.seal(0), Err(Error::Denied));
}

// Two owners, and neither is the other: DeviceManager writes no restart policy and ServiceManager no device's.
#[test]
fn each_reserved_namespace_answers_its_own_owner_alone() {
	let restarts = Caller { connection: 9, owns: Some(Namespace::ServiceRestart) };
	for (key, value, owner, other) in [(DEVICE, "disabled", OWNER, restarts), ("service.restart.services", "attempts=3", restarts, OWNER), ("service.restart.unhealthy", "1", restarts, OWNER)] {
		let disk = Shared::with(None);
		let mut store = Store::load(defaults(), Some(disk.clone()), 0);
		for caller in [ORDINARY, other] {
			assert_eq!(store.set(caller, text(key), text(value), 0), Err(Error::Denied));
			assert_eq!(store.remove(caller, key, 0), Err(Error::Denied));
		}
		assert_eq!(disk.0.borrow().writes, 0);
		assert_eq!(store.set(owner, text(key), text(value), 0), Ok(()));
		assert_eq!(store.get(key), Ok(value));
		for caller in [ORDINARY, other] {
			assert_eq!(store.remove(caller, key, 0), Err(Error::Denied));
		}
		assert_eq!(disk.stored(key).as_deref(), Some(value));
		assert_eq!(store.remove(owner, key, 0), Ok(()));
		assert_eq!(disk.stored(key), None);
	}
}

// THE SERVICE'S OWN HALF, AS IT IS WRITTEN ROUND THE STORE: the wire the owner reads its error off.
struct Served {
	store: Store<Shared>,
	caller: Caller,
	now: u64,
}

impl config::Service for Served {
	fn get(&mut self, key: String) -> Result<String, Error> {
		self.store.get(&key).map(String::from)
	}
	fn list(&mut self) -> Result<Vec<ConfigEntry>, Error> {
		Ok(self.store.list()?.map(|(key, value)| ConfigEntry { key: String::from(key), value: String::from(value) }).collect())
	}
	fn set(&mut self, entry: ConfigEntry) -> Result<(), Error> {
		self.store.set(self.caller, entry.key, entry.value, self.now)
	}
	fn remove(&mut self, key: String) -> Result<(), Error> {
		self.store.remove(self.caller, &key, self.now)
	}
	fn seal(&mut self) -> Result<(), Error> {
		self.store.seal(self.caller.connection)
	}
}

struct Line {
	served: Rc<RefCell<Served>>,
	caller: Caller,
	reply: Option<Vec<u8>>,
}

impl crate::config_owner::Connection for Line {
	fn send(&mut self, message: &[u8]) -> crate::config_owner::Sent {
		let mut served = self.served.borrow_mut();
		served.caller = self.caller;
		let mut out = [0u8; 4096];
		let mut replies = Handles::new();
		let length = config::dispatch(&mut *served, message, &mut Handles::new(), &mut out, &mut replies).expect("an answer");
		self.reply = Some(out[..length].to_vec());
		crate::config_owner::Sent::Delivered
	}
	fn poll(&mut self) -> crate::config_owner::Arrived {
		self.reply.take().map_or(crate::config_owner::Arrived::Nothing, crate::config_owner::Arrived::Message)
	}
}

#[test]
fn the_owner_hears_why_its_policy_is_not_known_and_then_what_it_is() {
	use crate::config_owner::{Answer, Outcome, Owner, Request};
	let disk = Shared::holding(&[(DEVICE, "disabled"), (SELECT, "select=virtio_net")]);
	disk.0.borrow_mut().unreadable = true;
	let served = Rc::new(RefCell::new(Served { store: Store::load(defaults(), Some(disk.clone()), 0), caller: ORDINARY, now: 0 }));
	let mut owner = Owner::new();
	owner.replace(Line { served: served.clone(), caller: OWNER, reply: None });
	let mut ask = |request: Request| {
		assert!(owner.begin(request, 1_000_000));
		owner.drive(0).expect("answered at once")
	};
	assert_eq!(ask(Request::Get(text(DEVICE))), Outcome::Answered(Answer::Refused(Error::Again)));
	assert_eq!(ask(Request::List), Outcome::Answered(Answer::Refused(Error::Again)));
	assert_eq!(ask(Request::Remove(text(DEVICE))), Outcome::Answered(Answer::Refused(Error::Again)));
	disk.0.borrow_mut().unreadable = false;
	assert!(served.borrow_mut().store.refresh(RELOAD_FIRST));
	assert_eq!(ask(Request::Get(text(DEVICE))), Outcome::Answered(Answer::Value(text("disabled"))));
	assert_eq!(ask(Request::Get(text(SELECT))), Outcome::Answered(Answer::Value(text("select=virtio_net"))));
	assert_eq!(ask(Request::Remove(text(DEVICE))), Outcome::Answered(Answer::Done));
	assert_eq!(ask(Request::Get(text(DEVICE))), Outcome::Answered(Answer::Refused(Error::NotFound)));
}
