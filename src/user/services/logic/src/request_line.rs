//! Requests on connections that several askers share, one outstanding on each.
//!
//! A MINT'S ANSWER DOES NOT SAY WHICH MINT IT ANSWERS: it is a channel and nothing else. So two asked for at once on one
//! connection can be given to each other's askers, and one given up on is answered all the same - to whoever asks next.
//! Here a connection carries one request at a time, in the order they were made, and an answer still owed to a request
//! that was given up on is read and closed before anything else is sent.
//!
//! NOTHING HERE WAITS. The caller's wait set holds [`Lines::watched`], and [`Lines::drive`] takes what has come. A request
//! ends exactly once, and one that ended without being sent gives back what it would have carried by closing it.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// What a send came to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sent {
	Delivered,
	Full,
	Closed,
}

/// What a poll came to.
pub enum Arrived {
	Message { bytes: Vec<u8>, handles: Vec<u64> },
	Nothing,
	Closed,
}

/// The kernel's channels. No operation waits.
pub trait Port {
	/// Sends all of it or none; `handles` are the peer's once it is delivered.
	fn send(&mut self, channel: u64, bytes: &[u8], handles: &[u64]) -> Sent;
	fn poll(&mut self, channel: u64) -> Arrived;
	fn close(&mut self, handle: u64);
}

/// One request, by which its end is known.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ticket(u32);

/// How a request ended.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Ended {
	Answered {
		bytes: Vec<u8>,
		handles: Vec<u64>,
	},
	/// It never left: nothing was asked.
	Unsent,
	/// It was delivered and not answered, in time or before the peer went.
	Unanswered,
}

struct Call {
	ticket: Ticket,
	bytes: Vec<u8>,
	handles: Vec<u64>,
	deadline: u64,
}

struct Line {
	channel: u64,
	waiting: VecDeque<Call>,
	/// The one delivered and not answered.
	asked: Option<Call>,
	/// Answers owed to requests given up on after they were delivered: one, at most.
	owed: bool,
}

/// Every shared connection with something on it.
pub struct Lines {
	lines: Vec<Line>,
	next: u32,
}

/// How long before a send that found the queue full is tried again, in ticks.
const RESEND_TICKS: u64 = 2;

impl Lines {
	pub const fn new() -> Lines {
		Lines { lines: Vec::new(), next: 1 }
	}

	/// Ask on `channel`, by `deadline`. `handles` travel with it, and are closed here if it never leaves.
	pub fn ask(&mut self, channel: u64, bytes: Vec<u8>, handles: Vec<u64>, deadline: u64) -> Ticket {
		let ticket = Ticket(self.next);
		self.next = self.next.wrapping_add(1).max(1);
		let call = Call { ticket, bytes, handles, deadline };
		match self.lines.iter_mut().find(|line| line.channel == channel) {
			Some(line) => line.waiting.push_back(call),
			None => self.lines.push(Line { channel, waiting: VecDeque::from([call]), asked: None, owed: false }),
		}
		ticket
	}

	/// Give up on a request. Its answer, if one is owed, is nobody's.
	pub fn cancel(&mut self, ticket: Ticket, port: &mut impl Port) {
		for line in &mut self.lines {
			if line.asked.as_ref().is_some_and(|call| call.ticket == ticket) {
				line.asked = None;
				line.owed = true;
			}
			if let Some(at) = line.waiting.iter().position(|call| call.ticket == ticket)
				&& let Some(call) = line.waiting.remove(at)
			{
				release(&call.handles, port);
			}
		}
	}

	/// Whether `channel` has an answer owed on it or a request asked. The holder closes it only through
	/// [`Lines::retire`].
	pub fn engaged(&self, channel: u64) -> bool {
		self.lines.iter().any(|line| line.channel == channel && (line.owed || line.asked.is_some()))
	}

	/// Whether `ticket`'s request has been delivered.
	pub fn delivered(&self, ticket: Ticket) -> bool {
		self.lines.iter().any(|line| line.asked.as_ref().is_some_and(|call| call.ticket == ticket))
	}

	/// The connection is being closed by its holder: every request on it ends now, and nothing more is read from it.
	pub fn retire(&mut self, channel: u64, port: &mut impl Port) -> Vec<(Ticket, Ended)> {
		let mut ended = Vec::new();
		if let Some(at) = self.lines.iter().position(|line| line.channel == channel) {
			end_all(self.lines.remove(at), port, &mut ended);
		}
		ended
	}

	/// Read what has come, send what can be sent, and end what is over.
	///
	/// `now` IS READ BEFORE THIS POLLS, so an answer that was there at the deadline is taken however late this comes
	/// round.
	pub fn drive(&mut self, now: u64, port: &mut impl Port) -> Vec<(Ticket, Ended)> {
		let mut ended = Vec::new();
		let mut at = 0;
		while at < self.lines.len() {
			if drive_line(&mut self.lines[at], now, port, &mut ended) {
				let line = &self.lines[at];
				if line.asked.is_none() && line.waiting.is_empty() && !line.owed {
					self.lines.remove(at);
				} else {
					at += 1;
				}
			} else {
				end_all(self.lines.remove(at), port, &mut ended);
			}
		}
		ended
	}

	/// The connections whose readiness is worth waking for: an answer is expected on each.
	pub fn watched(&self) -> impl Iterator<Item = u64> + '_ {
		self.lines.iter().filter(|line| line.owed || line.asked.is_some()).map(|line| line.channel)
	}

	/// When to come back if nothing arrives, or 0 for never.
	pub fn wake_at(&self, now: u64) -> u64 {
		let mut wake = 0;
		let mut sooner = |tick: u64| wake = if wake == 0 { tick } else { wake.min(tick) };
		for line in &self.lines {
			line.asked.iter().chain(&line.waiting).for_each(|call| sooner(call.deadline));
			// Nothing says when a full queue has room.
			if line.asked.is_none() && !line.owed && !line.waiting.is_empty() {
				sooner(now.saturating_add(RESEND_TICKS));
			}
		}
		wake
	}
}

impl Default for Lines {
	fn default() -> Lines {
		Lines::new()
	}
}

// False once the peer is gone.
fn drive_line(line: &mut Line, now: u64, port: &mut impl Port, ended: &mut Vec<(Ticket, Ended)>) -> bool {
	loop {
		if line.owed || line.asked.is_some() {
			match port.poll(line.channel) {
				Arrived::Closed => return false,
				Arrived::Message { bytes, handles } => {
					if line.owed {
						line.owed = false;
						release(&handles, port);
					} else if let Some(call) = line.asked.take() {
						ended.push((call.ticket, Ended::Answered { bytes, handles }));
					}
				}
				Arrived::Nothing => {}
			}
		}
		if line.asked.as_ref().is_some_and(|call| now >= call.deadline)
			&& let Some(call) = line.asked.take()
		{
			line.owed = true;
			ended.push((call.ticket, Ended::Unanswered));
		}
		// WHAT EXPIRED WHILE IT WAITED FOR ITS TURN was never asked.
		let mut at = 0;
		while at < line.waiting.len() {
			if now >= line.waiting[at].deadline
				&& let Some(call) = line.waiting.remove(at)
			{
				release(&call.handles, port);
				ended.push((call.ticket, Ended::Unsent));
			} else {
				at += 1;
			}
		}
		if line.owed || line.asked.is_some() {
			return true;
		}
		let Some(call) = line.waiting.pop_front() else { return true };
		match port.send(line.channel, &call.bytes, &call.handles) {
			// AND ROUND AGAIN: the peer may have answered by the time the send returned.
			Sent::Delivered => line.asked = Some(call),
			Sent::Full => {
				line.waiting.push_front(call);
				return true;
			}
			Sent::Closed => {
				line.waiting.push_front(call);
				return false;
			}
		}
	}
}

fn end_all(line: Line, port: &mut impl Port, ended: &mut Vec<(Ticket, Ended)>) {
	if let Some(call) = line.asked {
		ended.push((call.ticket, Ended::Unanswered));
	}
	for call in line.waiting {
		release(&call.handles, port);
		ended.push((call.ticket, Ended::Unsent));
	}
}

fn release(handles: &[u64], port: &mut impl Port) {
	handles.iter().filter(|&&handle| handle != 0).for_each(|&handle| port.close(handle));
}

#[cfg(test)]
mod tests;
