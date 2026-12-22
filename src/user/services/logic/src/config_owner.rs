//! An owner's connection to ConfigService, driven from a wait set rather than waited on.
//!
//! A SUPERVISOR THAT CALLS CONFIGSERVICE AND PARKS stops supervising for as long as the answer takes, and the answer
//! can be waiting on the disk the supervisor's own driver serves. So a request here is begun, and what became of it is
//! read off a later pass.
//!
//! ONE REQUEST AT A TIME, AND EVERY ANSWER IS MATCHED TO THE ONE IT ANSWERS. A request whose answer did not come in
//! time is finished as far as its caller is concerned and may still be answered: that answer names a correlation no
//! later request carries, so it is read and dropped, and cannot be taken for the answer to whatever was asked next.
//!
//! AND "NOTHING HAPPENED" IS KEPT APART FROM "NOBODY KNOWS". A request that never left changed nothing. One that left
//! and was not answered may have been carried out, and calling that a refusal tells an operator that a record is not
//! there when it is.

use alloc::string::String;
use alloc::vec::Vec;
use base_proto::codec::{Reader, Sink, VecWriter};
use base_proto::generated::liber::base::v1::Error;

/// The interface's operations, as `config.lsidl` numbers them. The host tests hold them to the generated dispatcher.
const OP_GET: u16 = 1;
const OP_LIST: u16 = 2;
const OP_SET: u16 = 3;
const OP_REMOVE: u16 = 4;

/// The longest reply the service writes.
pub const REPLY_BYTES: usize = 4096;

/// What a send came to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sent {
	Delivered,
	/// The peer's queue is full. Nothing was sent.
	Full,
	/// The peer is gone. Nothing was sent.
	Closed,
}

/// What a poll came to.
pub enum Arrived {
	Message(Vec<u8>),
	Nothing,
	Closed,
}

/// The connection itself. Neither operation waits. Dropping it closes it.
pub trait Connection {
	fn send(&mut self, message: &[u8]) -> Sent;
	fn poll(&mut self) -> Arrived;
}

/// One operation.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Request {
	Get(String),
	Set(String, String),
	Remove(String),
	List,
}

/// What the service answered.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Answer {
	Value(String),
	Entries(Vec<(String, String)>),
	Done,
	Refused(Error),
}

/// How a request ended.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Outcome {
	Answered(Answer),
	/// It was never delivered, so nothing happened.
	Unsent,
	/// It was delivered and what became of it is not known.
	Unanswered,
}

impl Request {
	fn encode(&self, correlation: u32) -> Option<Vec<u8>> {
		let mut writer = VecWriter::new();
		let (op, texts): (u16, [Option<&String>; 2]) = match self {
			Request::Get(key) => (OP_GET, [Some(key), None]),
			Request::Set(key, value) => (OP_SET, [Some(key), Some(value)]),
			Request::Remove(key) => (OP_REMOVE, [Some(key), None]),
			Request::List => (OP_LIST, [None, None]),
		};
		writer.u16(op)?;
		writer.u32(correlation)?;
		for text in texts.into_iter().flatten() {
			writer.bytes_lp(text.as_bytes())?;
		}
		writer.into_inner()
	}

	// The answer in `body`, or `None` when it is not one this request can have.
	fn decode(&self, body: &mut Reader) -> Option<Answer> {
		let answer = match body.u8()? {
			0 => Answer::Refused(Error::read(body)?),
			1 => match self {
				Request::Get(_) => Answer::Value(body.string_lp()?),
				Request::Set(..) | Request::Remove(_) => Answer::Done,
				Request::List => {
					let mut entries = Vec::new();
					for _ in 0..body.u16()? {
						entries.push((body.string_lp()?, body.string_lp()?));
					}
					Answer::Entries(entries)
				}
			},
			_ => return None,
		};
		body.finish()?;
		Some(answer)
	}
}

struct Pending {
	request: Request,
	correlation: u32,
	message: Vec<u8>,
	sent: bool,
	deadline: u64,
}

/// The connection, the request on it, and the answers that may still come for requests given up on.
pub struct Owner<C> {
	connection: Option<C>,
	pending: Option<Pending>,
	next: u32,
	abandoned: Vec<u32>,
}

/// How long before a send that found the queue full is tried again, in ticks: nothing says when the peer has read.
const RESEND_TICKS: u64 = 2;

impl<C: Connection> Owner<C> {
	pub const fn new() -> Owner<C> {
		Owner { connection: None, pending: None, next: 0, abandoned: Vec::new() }
	}

	pub fn connected(&self) -> bool {
		self.connection.is_some()
	}

	/// The connection, for the caller's wait set.
	pub fn connection(&self) -> Option<&C> {
		self.connection.as_ref()
	}

	/// Take a new connection, closing the one held. The request that was on the old one ends with it, and correlations
	/// start again: no answer of the old connection can arrive on this one.
	pub fn replace(&mut self, connection: C) -> Option<Outcome> {
		self.connection = Some(connection);
		self.next = 0;
		self.abandoned.clear();
		self.end_unanswered()
	}

	/// Whether a request is on its way.
	pub fn busy(&self) -> bool {
		self.pending.is_some()
	}

	/// Begin `request`, to end by `deadline`. False when there is nothing to send it on, one is already on its way, or
	/// it cannot be written.
	pub fn begin(&mut self, request: Request, deadline: u64) -> bool {
		if self.connection.is_none() || self.pending.is_some() {
			return false;
		}
		// NOT ONE A GIVEN-UP REQUEST STILL OWNS, however many have been made since.
		while self.abandoned.contains(&self.next) {
			self.next = self.next.wrapping_add(1);
		}
		let correlation = self.next;
		let Some(message) = request.encode(correlation) else { return false };
		self.next = self.next.wrapping_add(1);
		self.pending = Some(Pending { request, correlation, message, sent: false, deadline });
		true
	}

	/// Send what is waiting, read what has come, and answer with how the request ended if it has.
	///
	/// `now` IS READ BEFORE THIS POLLS, so an empty poll at or past the deadline is evidence that nothing was there at
	/// the deadline, and an answer that was is taken however late this pass came round.
	pub fn drive(&mut self, now: u64) -> Option<Outcome> {
		if let (Some(connection), Some(pending)) = (self.connection.as_mut(), self.pending.as_mut())
			&& !pending.sent
			&& now < pending.deadline
		{
			match connection.send(&pending.message) {
				Sent::Delivered => pending.sent = true,
				Sent::Full => {}
				Sent::Closed => return self.lost(),
			}
		}
		while let Some(connection) = self.connection.as_mut() {
			match connection.poll() {
				Arrived::Nothing => break,
				Arrived::Closed => return self.lost(),
				Arrived::Message(message) => {
					if let Some(outcome) = self.take(&message) {
						return Some(outcome);
					}
				}
			}
		}
		if self.pending.as_ref().is_some_and(|pending| now >= pending.deadline) {
			self.abandon();
			return self.end_unanswered();
		}
		None
	}

	/// Give up on the request in flight without an answer to report. One that was delivered may still be answered.
	pub fn cancel(&mut self) {
		self.abandon();
		self.pending = None;
	}

	/// When to come back if nothing arrives, or 0 for never.
	pub fn wake_at(&self, now: u64) -> u64 {
		self.pending.as_ref().map_or(0, |pending| if pending.sent { pending.deadline } else { pending.deadline.min(now.saturating_add(RESEND_TICKS)) })
	}

	/// Time this program was kept from driving the request is not time the peer was silent.
	pub fn extend(&mut self, deadline: u64) {
		if let Some(pending) = self.pending.as_mut() {
			pending.deadline = pending.deadline.max(deadline);
		}
	}

	fn abandon(&mut self) {
		if let Some(pending) = &self.pending
			&& pending.sent
		{
			self.abandoned.push(pending.correlation);
		}
	}

	fn end_unanswered(&mut self) -> Option<Outcome> {
		self.pending.take().map(|pending| if pending.sent { Outcome::Unanswered } else { Outcome::Unsent })
	}

	// The peer has gone: the connection is closed here, and nothing more can arrive on it.
	fn lost(&mut self) -> Option<Outcome> {
		self.connection = None;
		self.abandoned.clear();
		self.end_unanswered()
	}

	// One message. An answer to the request in flight ends it; anything else is a late answer and is dropped.
	fn take(&mut self, message: &[u8]) -> Option<Outcome> {
		let mut body = Reader::new(message);
		let correlation = body.u32()?;
		if self.pending.as_ref().is_none_or(|pending| !pending.sent || pending.correlation != correlation) {
			self.abandoned.retain(|held| *held != correlation);
			return None;
		}
		let pending = self.pending.take()?;
		// ANSWERED, AND NOT IN ANY WAY THIS REQUEST CAN BE. It was carried out or it was not, and this does not say.
		Some(pending.request.decode(&mut body).map_or(Outcome::Unanswered, Outcome::Answered))
	}
}

impl<C: Connection> Default for Owner<C> {
	fn default() -> Owner<C> {
		Owner::new()
	}
}

#[cfg(test)]
mod tests;
