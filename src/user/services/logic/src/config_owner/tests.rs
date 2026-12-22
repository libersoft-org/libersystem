use super::*;
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::string::ToString;
use alloc::vec;
use base_proto::codec::Handles;
use config_proto::generated::liber::config::v1::{ConfigEntry, config};
use core::cell::RefCell;

// The two directions of one connection, and what the service end is made to do.
#[derive(Default)]
struct Line {
	requests: VecDeque<Vec<u8>>,
	replies: VecDeque<Vec<u8>>,
	full: bool,
	closed: bool,
	dropped: bool,
}

struct Near(Rc<RefCell<Line>>);

impl Connection for Near {
	fn send(&mut self, message: &[u8]) -> Sent {
		let mut line = self.0.borrow_mut();
		if line.closed {
			return Sent::Closed;
		}
		if line.full {
			return Sent::Full;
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

impl Drop for Near {
	fn drop(&mut self) {
		self.0.borrow_mut().dropped = true;
	}
}

// THE GENERATED DISPATCHER OVER A PLAIN TREE, so what this module writes and reads is held to the interface itself.
#[derive(Default)]
struct Tree {
	entries: Vec<ConfigEntry>,
	refuse: Option<Error>,
}

impl config::Service for Tree {
	fn get(&mut self, key: String) -> Result<String, Error> {
		if let Some(error) = self.refuse {
			return Err(error);
		}
		self.entries.iter().find(|entry| entry.key == key).map(|entry| entry.value.clone()).ok_or(Error::NotFound)
	}
	fn list(&mut self) -> Result<Vec<ConfigEntry>, Error> {
		Ok(self.entries.clone())
	}
	fn set(&mut self, entry: ConfigEntry) -> Result<(), Error> {
		if let Some(error) = self.refuse {
			return Err(error);
		}
		self.entries.retain(|held| held.key != entry.key);
		self.entries.push(entry);
		Ok(())
	}
	fn remove(&mut self, key: String) -> Result<(), Error> {
		self.entries.retain(|held| held.key != key);
		Ok(())
	}
	fn seal(&mut self) -> Result<(), Error> {
		Ok(())
	}
}

impl Tree {
	// Serve one request, answering with its reply.
	fn answer(&mut self, request: &[u8]) -> Vec<u8> {
		let mut reply = vec![0u8; REPLY_BYTES];
		let written = config::dispatch(self, request, &mut Handles::new(), &mut reply, &mut Handles::new()).expect("a request the interface knows");
		reply.truncate(written);
		reply
	}
}

fn connected() -> (Owner<Near>, Rc<RefCell<Line>>) {
	let line = Rc::new(RefCell::new(Line::default()));
	let mut owner = Owner::new();
	assert_eq!(owner.replace(Near(line.clone())), None);
	(owner, line)
}

fn serve(line: &Rc<RefCell<Line>>, tree: &mut Tree) {
	let request = line.borrow_mut().requests.pop_front().expect("a request was sent");
	let reply = tree.answer(&request);
	line.borrow_mut().replies.push_back(reply);
}

fn get(key: &str) -> Request {
	Request::Get(key.to_string())
}

#[test]
fn every_operation_speaks_the_interface() {
	let (mut owner, line) = connected();
	let mut tree = Tree::default();
	for (request, answer) in [
		(get("a"), Answer::Refused(Error::NotFound)),
		(Request::Set("a".to_string(), "1".to_string()), Answer::Done),
		(get("a"), Answer::Value("1".to_string())),
		(Request::List, Answer::Entries(vec![("a".to_string(), "1".to_string())])),
		(Request::Remove("a".to_string()), Answer::Done),
		(Request::List, Answer::Entries(Vec::new())),
	] {
		assert!(owner.begin(request.clone(), 100));
		assert_eq!(owner.drive(0), None);
		serve(&line, &mut tree);
		assert_eq!(owner.drive(1), Some(Outcome::Answered(answer)), "{request:?}");
		assert!(!owner.busy());
	}
}

#[test]
fn one_request_at_a_time_and_none_without_a_connection() {
	let mut unconnected: Owner<Near> = Owner::new();
	assert!(!unconnected.begin(get("a"), 100));
	assert_eq!((unconnected.drive(0), unconnected.wake_at(0)), (None, 0));
	let (mut owner, _line) = connected();
	assert!(owner.begin(get("a"), 100));
	assert!(!owner.begin(get("b"), 100));
}

#[test]
fn a_request_that_never_left_is_told_from_one_that_was_not_answered() {
	let (mut owner, line) = connected();
	line.borrow_mut().full = true;
	assert!(owner.begin(get("a"), 100));
	assert_eq!(owner.drive(0), None);
	assert!(owner.wake_at(0) < 100, "a full queue announces nothing, so the send is tried again before the deadline");
	assert_eq!(owner.drive(99), None);
	assert_eq!(owner.drive(100), Some(Outcome::Unsent));
	line.borrow_mut().full = false;
	assert_eq!(owner.drive(101), None);
	assert!(line.borrow().requests.is_empty(), "and it is not sent after it was reported unsent");
	assert!(owner.begin(get("b"), 200));
	assert_eq!(owner.drive(101), None);
	assert_eq!(owner.wake_at(101), 200);
	assert_eq!(owner.drive(200), Some(Outcome::Unanswered));
}

#[test]
fn an_answer_already_there_at_the_deadline_is_taken_however_late_the_pass() {
	let (mut owner, line) = connected();
	let mut tree = Tree::default();
	assert!(owner.begin(get("a"), 100));
	assert_eq!(owner.drive(0), None);
	serve(&line, &mut tree);
	assert_eq!(owner.drive(5000), Some(Outcome::Answered(Answer::Refused(Error::NotFound))));
}

#[test]
fn a_late_answer_is_dropped_and_never_answers_the_next_request() {
	let (mut owner, line) = connected();
	let mut tree = Tree::default();
	tree.entries.push(ConfigEntry { key: "a".to_string(), value: "late".to_string() });
	assert!(owner.begin(get("a"), 100));
	assert_eq!(owner.drive(0), None);
	assert_eq!(owner.drive(100), Some(Outcome::Unanswered));
	// The next one is on its way before the first is answered.
	assert!(owner.begin(get("b"), 200));
	assert_eq!(owner.drive(101), None);
	serve(&line, &mut tree);
	assert_eq!(owner.drive(102), None, "the first answer is not the second's");
	serve(&line, &mut tree);
	assert_eq!(owner.drive(103), Some(Outcome::Answered(Answer::Refused(Error::NotFound))));
	// And one that comes with nothing asked is read off the connection all the same.
	assert!(owner.begin(get("a"), 300));
	assert_eq!(owner.drive(104), None);
	owner.cancel();
	serve(&line, &mut tree);
	assert_eq!(owner.drive(105), None);
	assert!(line.borrow().replies.is_empty());
}

#[test]
fn a_correlation_an_answer_may_still_carry_is_not_used_again() {
	let (mut owner, line) = connected();
	assert!(owner.begin(get("a"), 100));
	assert_eq!(owner.drive(0), None);
	assert_eq!(owner.drive(100), Some(Outcome::Unanswered));
	// Every other correlation has been used since, and the count has come round to the one given up on.
	owner.next = 0;
	assert!(owner.begin(get("b"), 200));
	assert_eq!(owner.drive(101), None);
	let sent: Vec<u32> = line.borrow().requests.iter().map(|request| u32::from_le_bytes(request[2..6].try_into().unwrap())).collect();
	assert_eq!(sent, [0, 1]);
}

#[test]
fn an_answer_of_the_wrong_shape_settles_nothing() {
	for body in [&b""[..], &[2], &[1, 9, 0], &[1, 1, 0, b'x', b'y'], &[0], &[0, 200]] {
		let (mut owner, line) = connected();
		assert!(owner.begin(get("a"), 100));
		assert_eq!(owner.drive(0), None);
		let mut reply = 0u32.to_le_bytes().to_vec();
		reply.extend_from_slice(body);
		line.borrow_mut().replies.push_back(reply);
		assert_eq!(owner.drive(1), Some(Outcome::Unanswered), "{body:?}");
	}
}

#[test]
fn a_closed_peer_ends_the_request_and_the_connection() {
	for (sent, ended) in [(true, Outcome::Unanswered), (false, Outcome::Unsent)] {
		let (mut owner, line) = connected();
		assert!(owner.begin(get("a"), 100));
		if sent {
			assert_eq!(owner.drive(0), None);
		}
		line.borrow_mut().closed = true;
		assert_eq!(owner.drive(1), Some(ended));
		assert!(!owner.connected() && line.borrow().dropped);
	}
}

#[test]
fn a_new_connection_closes_the_old_one_and_starts_its_own_correlations() {
	let (mut owner, old) = connected();
	assert!(owner.begin(get("a"), 100));
	assert_eq!(owner.drive(0), None);
	let line = Rc::new(RefCell::new(Line::default()));
	assert_eq!(owner.replace(Near(line.clone())), Some(Outcome::Unanswered));
	assert!(old.borrow().dropped);
	assert!(owner.begin(get("b"), 200));
	assert_eq!(owner.drive(1), None);
	assert_eq!(line.borrow().requests[0][2..6], 0u32.to_le_bytes());
}
