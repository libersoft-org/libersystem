use super::*;
use alloc::vec;

/// One provider that answers when it is told to.
#[derive(Default)]
struct Provider {
	full: bool,
	gone: bool,
	received: Vec<(Vec<u8>, Vec<u64>)>,
	answers: VecDeque<(Vec<u8>, Vec<u64>)>,
	closed: Vec<u64>,
}

impl Port for Provider {
	fn send(&mut self, _: u64, bytes: &[u8], handles: &[u64]) -> Sent {
		if self.gone {
			return Sent::Closed;
		}
		if self.full {
			return Sent::Full;
		}
		self.received.push((bytes.to_vec(), handles.to_vec()));
		Sent::Delivered
	}

	fn poll(&mut self, _: u64) -> Arrived {
		match self.answers.pop_front() {
			Some((bytes, handles)) => Arrived::Message { bytes, handles },
			None if self.gone => Arrived::Closed,
			None => Arrived::Nothing,
		}
	}

	fn close(&mut self, handle: u64) {
		self.closed.push(handle);
	}
}

const ROOT: u64 = 7;

fn mint(handle: u64) -> Ended {
	Ended::Answered { bytes: vec![], handles: vec![handle] }
}

#[test]
fn requests_on_one_connection_are_asked_one_after_another() {
	let (mut lines, mut port) = (Lines::new(), Provider::default());
	let first = lines.ask(ROOT, vec![1], vec![], 100);
	let second = lines.ask(ROOT, vec![2], vec![], 100);
	assert_eq!(lines.drive(0, &mut port), []);
	assert_eq!(port.received.len(), 1, "the second waits for the first's answer");
	assert_eq!(lines.watched().collect::<Vec<_>>(), [ROOT]);
	port.answers.push_back((vec![], vec![41]));
	assert_eq!(lines.drive(1, &mut port), [(first, mint(41))]);
	assert_eq!(port.received.len(), 2);
	port.answers.push_back((vec![], vec![42]));
	assert_eq!(lines.drive(2, &mut port), [(second, mint(42))]);
	assert_eq!(lines.watched().count(), 0);
	assert_eq!(lines.wake_at(2), 0);
}

#[test]
fn a_late_answer_is_closed_and_the_next_request_gets_its_own() {
	let (mut lines, mut port) = (Lines::new(), Provider::default());
	let late = lines.ask(ROOT, vec![1], vec![], 10);
	let next = lines.ask(ROOT, vec![2], vec![], 100);
	lines.drive(0, &mut port);
	assert_eq!(lines.wake_at(0), 10);
	assert_eq!(lines.drive(10, &mut port), [(late, Ended::Unanswered)]);
	assert_eq!(port.received.len(), 1, "nothing is asked while an answer is owed");
	port.answers.push_back((vec![], vec![41]));
	assert_eq!(lines.drive(20, &mut port), []);
	assert_eq!(port.closed, [41]);
	assert_eq!(port.received.len(), 2);
	port.answers.push_back((vec![], vec![42]));
	assert_eq!(lines.drive(21, &mut port), [(next, mint(42))]);
}

#[test]
fn an_answer_that_was_there_at_the_deadline_is_taken() {
	let (mut lines, mut port) = (Lines::new(), Provider::default());
	let ticket = lines.ask(ROOT, vec![1], vec![], 10);
	lines.drive(0, &mut port);
	port.answers.push_back((vec![], vec![41]));
	assert_eq!(lines.drive(50, &mut port), [(ticket, mint(41))]);
}

#[test]
fn a_cancelled_request_is_answered_to_nobody() {
	let (mut lines, mut port) = (Lines::new(), Provider::default());
	let asked = lines.ask(ROOT, vec![1], vec![], 100);
	let waiting = lines.ask(ROOT, vec![2], vec![9], 100);
	lines.drive(0, &mut port);
	assert!(lines.delivered(asked) && !lines.delivered(waiting));
	lines.cancel(waiting, &mut port);
	assert_eq!(port.closed, [9], "what it carried never left");
	lines.cancel(asked, &mut port);
	assert!(lines.engaged(ROOT));
	port.answers.push_back((vec![], vec![41]));
	assert_eq!(lines.drive(1, &mut port), []);
	assert_eq!(port.closed, [9, 41]);
	assert!(!lines.engaged(ROOT));
}

#[test]
fn a_full_queue_is_tried_again_and_expires_unsent() {
	let (mut lines, mut port) = (Lines::new(), Provider { full: true, ..Provider::default() });
	let ticket = lines.ask(ROOT, vec![1], vec![5], 10);
	assert_eq!(lines.drive(0, &mut port), []);
	assert_eq!(lines.watched().count(), 0, "readiness to read says nothing about room to send");
	assert_eq!(lines.wake_at(0), RESEND_TICKS);
	assert_eq!(lines.drive(10, &mut port), [(ticket, Ended::Unsent)]);
	assert_eq!(port.closed, [5]);
	assert!(port.received.is_empty());
}

#[test]
fn a_peer_that_goes_ends_every_request_and_says_which_was_delivered() {
	let (mut lines, mut port) = (Lines::new(), Provider::default());
	let asked = lines.ask(ROOT, vec![1], vec![3], 100);
	let waiting = lines.ask(ROOT, vec![2], vec![4], 100);
	lines.drive(0, &mut port);
	port.gone = true;
	assert_eq!(lines.drive(1, &mut port), [(asked, Ended::Unanswered), (waiting, Ended::Unsent)]);
	assert_eq!(port.closed, [4], "the delivered one's handle is the peer's");
}

#[test]
fn a_retired_connection_ends_its_requests_and_no_other() {
	let (mut lines, mut port) = (Lines::new(), Provider::default());
	let here = lines.ask(ROOT, vec![1], vec![], 100);
	let there = lines.ask(8, vec![1], vec![], 100);
	lines.drive(0, &mut port);
	assert_eq!(lines.retire(ROOT, &mut port), [(here, Ended::Unanswered)]);
	assert!(lines.delivered(there));
	assert_eq!(lines.retire(ROOT, &mut port), []);
}
