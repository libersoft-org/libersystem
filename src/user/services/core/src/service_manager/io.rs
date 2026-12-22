// WHAT THIS SUPERVISOR DOES WITH A CHANNEL, none of it waiting: a message is taken if one is there, a send that finds the
// queue full is tried again from the standing loop, and a typed request is written out and read back through its
// interface's generated client without that client ever holding the channel.

use super::*;
use alloc::collections::VecDeque;
use proto::codec::{Handles, Transport, TransportError};
use service_logic::request_line::{Arrived, Port, Sent};

// What was there to take.
pub(super) enum Taken {
	Message { bytes: Vec<u8>, handles: Vec<u64> },
	Nothing,
	Gone,
}

// The next message, whole. ONE THAT CANNOT BE HELD IS THE CHANNEL'S END: it would stay in the queue and keep the channel
// ready, and a loop that stands on it would do nothing else.
pub(super) fn take(channel: u64) -> Taken {
	let length = match channel_peek(channel) {
		ERR_WOULD_BLOCK => return Taken::Nothing,
		length if length < 0 => return Taken::Gone,
		length => (length as usize).max(16),
	};
	let mut bytes: Vec<u8> = Vec::new();
	if bytes.try_reserve_exact(length).is_err() {
		return Taken::Gone;
	}
	bytes.resize(length, 0);
	match try_recv_caps(channel, &mut bytes) {
		PolledCaps::Message { len, handles } => {
			bytes.truncate(len);
			Taken::Message { bytes, handles: handles.as_slice().to_vec() }
		}
		PolledCaps::Empty => Taken::Nothing,
		PolledCaps::Closed => Taken::Gone,
	}
}

pub(super) fn close_all(handles: &[u64]) {
	handles.iter().filter(|&&handle| handle != 0).for_each(|&handle| close(handle));
}

// A copy of `handle` with `rights` and no others. None where the kernel had no room for it.
pub(super) fn copy_of(handle: u64, rights: u32) -> Option<u64> {
	let copy: i64 = duplicate(handle, rights);
	(copy > 0).then_some(copy as u64)
}

// `handle` WITH NO MORE THAN `rights`. A minted connection carries every right its pair was made with, and a receiver that
// checks its roles refuses the excess. Given up either way.
pub(super) fn narrowed(handle: u64, rights: u32) -> Option<u64> {
	let copy = copy_of(handle, rights);
	close(handle);
	copy
}

// The kernel's channels, as the shared connections' lines use them.
pub(super) struct Wire;

impl Port for Wire {
	fn send(&mut self, channel: u64, bytes: &[u8], handles: &[u64]) -> Sent {
		match try_send_caps_outcome(channel, bytes, handles) {
			SendOutcome::Delivered => Sent::Delivered,
			SendOutcome::Stalled => Sent::Full,
			SendOutcome::Failed => Sent::Closed,
		}
	}

	fn poll(&mut self, channel: u64) -> Arrived {
		match take(channel) {
			Taken::Message { bytes, handles } => Arrived::Message { bytes, handles },
			Taken::Nothing => Arrived::Nothing,
			Taken::Gone => Arrived::Closed,
		}
	}

	fn close(&mut self, handle: u64) {
		close(handle);
	}
}

// ---- a typed request, apart from the channel it travels on -------------------------

// ONE CALL OF A GENERATED CLIENT, RUN TWICE: once to write the request out, and once, when the answer has come, to read
// it. The same closure does both, so what is read is always the answer to what was asked.
pub(super) enum Script {
	Asking(Vec<u8>, Vec<u64>),
	Reading(Option<(Vec<u8>, Vec<u64>)>),
}

impl Transport for &mut Script {
	fn call(&mut self, request: &[u8], request_handles: &[u64], reply_handles: &mut Handles, _deadline: u64) -> Result<Vec<u8>, TransportError> {
		match self {
			Script::Asking(bytes, handles) => {
				*bytes = request.to_vec();
				*handles = request_handles.to_vec();
				Err(TransportError::SendRefused)
			}
			Script::Reading(reply) => {
				let (bytes, handles) = reply.take().ok_or(TransportError::ReceiveFailed)?;
				let mut raw = [0u64; MAX_MESSAGE_CAPS];
				let count = handles.len().min(raw.len());
				raw[..count].copy_from_slice(&handles[..count]);
				*reply_handles = Handles::try_from_array(&raw, count).ok_or(TransportError::ReceiveFailed)?;
				Ok(bytes)
			}
		}
	}

	fn discard_handles(&mut self, handles: &[u64]) {
		if matches!(self, Script::Reading(_)) {
			close_all(handles);
		}
	}
}

// The bytes and handles `call` sends.
pub(super) fn request_of<T>(call: impl FnOnce(&mut Script) -> T) -> (Vec<u8>, Vec<u64>) {
	let mut script = Script::Asking(Vec::new(), Vec::new());
	call(&mut script);
	match script {
		Script::Asking(bytes, handles) => (bytes, handles),
		Script::Reading(_) => (Vec::new(), Vec::new()),
	}
}

// What `call` makes of an answer.
pub(super) fn answer_of<T>(bytes: Vec<u8>, handles: Vec<u64>, call: impl FnOnce(&mut Script) -> T) -> T {
	call(&mut Script::Reading(Some((bytes, handles))))
}

// THE RESERVED REQUEST every root answers with a fresh connection.
pub(super) fn connect_request() -> (Vec<u8>, Vec<u64>) {
	(CONNECT_OP.to_le_bytes().to_vec(), Vec::new())
}

// The connection in such an answer: one handle, or a mint that failed.
pub(super) fn connection_in(handles: Vec<u64>) -> Option<u64> {
	match *handles.as_slice() {
		[connection] if connection != 0 => Some(connection),
		_ => {
			close_all(&handles);
			None
		}
	}
}

// ---- one question on a control channel ---------------------------------------------

// A REQUEST WHOSE ANSWER COMES BACK AMONG OTHER MESSAGES, told from them by its correlation: a control channel carries a
// service's own requests and its answers to several askers here.
pub(super) struct Exchange {
	channel: u64,
	bytes: Vec<u8>,
	correlation: u32,
	// The correlation the generated client wrote, which is the one it will look for in what it reads.
	written: [u8; 4],
	deadline: u64,
	sent: bool,
}

impl Exchange {
	pub(super) fn new(channel: u64, mut bytes: Vec<u8>, correlation: u32, deadline: u64) -> Exchange {
		let mut written = [0u8; 4];
		if let Some(room) = bytes.get_mut(2..6) {
			written.copy_from_slice(room);
			room.copy_from_slice(&correlation.to_le_bytes());
		}
		Exchange { channel, bytes, correlation, written, deadline, sent: false }
	}

	pub(super) fn channel(&self) -> u64 {
		self.channel
	}

	// Whether `answer` is this one's: what follows its correlation is the caller's to read.
	pub(super) fn is_answered_by(&self, answer: &[u8]) -> bool {
		self.sent && answer.get(..4) == Some(&self.correlation.to_le_bytes())
	}

	// What `call` makes of `answer`, which is this one's.
	pub(super) fn read<T>(&self, answer: &[u8], call: impl FnOnce(&mut Script) -> T) -> T {
		let mut bytes = answer.to_vec();
		if let Some(room) = bytes.get_mut(..4) {
			room.copy_from_slice(&self.written);
		}
		answer_of(bytes, Vec::new(), call)
	}

	// Send it if it has not gone. False once it is over without an answer: its time ran out or its peer is gone.
	pub(super) fn drive(&mut self, now: u64) -> bool {
		if !self.sent && now < self.deadline {
			match try_send_outcome(self.channel, &self.bytes, 0) {
				SendOutcome::Delivered => self.sent = true,
				SendOutcome::Stalled => {}
				SendOutcome::Failed => return false,
			}
		}
		now < self.deadline
	}

	pub(super) fn wake_at(&self, now: u64) -> u64 {
		if self.sent { self.deadline } else { self.deadline.min(now.saturating_add(RESEND_TICKS)) }
	}
}

// ---- messages owed to a peer that is not reading yet -------------------------------

struct Letter {
	bytes: Vec<u8>,
	handle: u64,
	deadline: u64,
}

struct Post {
	channel: u64,
	letters: VecDeque<Letter>,
}

// WHAT IS SENT WITHOUT ANYBODY WAITING FOR IT TO BE TAKEN: replies, hand-offs and the reports this program relays up. In
// order on each channel; a letter whose peer went, or which nobody took by its deadline, is dropped and what it carried
// closed.
pub(super) struct Outbox {
	posts: Vec<Post>,
}

// How many letters one peer may leave unread. A peer that does not read its answers is given no more of them.
const LETTERS_KEPT: usize = 256;

// How long before a full queue is tried again, in ticks: nothing says when the peer has read.
pub(super) const RESEND_TICKS: u64 = 2;

impl Outbox {
	pub(super) const fn new() -> Outbox {
		Outbox { posts: Vec::new() }
	}

	// Send on `channel`, now if nothing is ahead of it. `deadline` 0 waits for as long as the peer is there.
	pub(super) fn post(&mut self, channel: u64, bytes: &[u8], handle: u64, deadline: u64) {
		if channel == 0 {
			close_all(&[handle]);
			return;
		}
		let at = match self.posts.iter().position(|post| post.channel == channel) {
			Some(at) => at,
			None => {
				self.posts.push(Post { channel, letters: VecDeque::new() });
				self.posts.len() - 1
			}
		};
		if self.posts[at].letters.len() >= LETTERS_KEPT {
			close_all(&[handle]);
			return;
		}
		self.posts[at].letters.push_back(Letter { bytes: bytes.to_vec(), handle, deadline });
		if !deliver(&mut self.posts[at], clock()) {
			self.posts.remove(at);
		}
	}

	pub(super) fn drive(&mut self, now: u64) {
		self.posts.retain_mut(|post| deliver(post, now));
	}

	// The channel is being closed, and what is still owed on it with it.
	pub(super) fn retire(&mut self, channel: u64) {
		self.posts.retain(|post| {
			if post.channel == channel {
				post.letters.iter().for_each(|letter| close_all(&[letter.handle]));
			}
			post.channel != channel
		});
	}

	pub(super) fn wake_at(&self, now: u64) -> u64 {
		if self.posts.is_empty() { 0 } else { now.saturating_add(RESEND_TICKS) }
	}
}

// Whether there is anything left to deliver.
fn deliver(post: &mut Post, now: u64) -> bool {
	while let Some(letter) = post.letters.front() {
		match try_send_outcome(post.channel, &letter.bytes, letter.handle) {
			SendOutcome::Delivered => {
				post.letters.pop_front();
			}
			SendOutcome::Stalled if letter.deadline != 0 && now >= letter.deadline => {
				close_all(&[letter.handle]);
				post.letters.pop_front();
			}
			SendOutcome::Stalled => return true,
			SendOutcome::Failed => {
				post.letters.iter().for_each(|letter| close_all(&[letter.handle]));
				return false;
			}
		}
	}
	false
}
