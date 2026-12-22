//! Whether a policy may restart the machine, decided from how many boots in a row were not healthy.
//!
//! A REBOOT THAT MENDS NOTHING IS A MACHINE THAT RESTARTS FOR EVER, so each boot is written down before a policy may
//! end it: the count of boots since the last healthy one, one more at each, and set to zero once this one has been well
//! for long enough. A policy reboots only while the count this boot recorded is three or less.
//!
//! ONLY AN ACKNOWLEDGED WRITE COUNTS. A count that may not be on the disk is a guard that the next boot does not have, so
//! an increment whose outcome is not known leaves the reboot off for the whole of this boot - not even a later read can
//! turn it on, because the volume shows a generation it may not have kept.
//!
//! AND NOTHING IS WRITTEN TWICE. The increment is this boot's and not this connection's: a configuration service that was
//! replaced finds it made. A clear that was sent and not acknowledged keeps the count it would have cleared.

use alloc::string::String;

/// The largest recorded count at which a policy still reboots.
pub const MOST: u32 = 3;

/// What to ask of the counter's owner next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ask {
	Read,
	Write(u32),
}

/// What became of it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Answer {
	/// The stored text.
	Value(String),
	/// There is no such key, said by a tree that was read whole.
	Missing,
	/// The write was acknowledged.
	Written,
	/// It was refused, or never sent: nothing was read and nothing was written.
	Refused,
	/// It was sent, and what became of it is not known.
	Uncertain,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
	/// The count has not been read. A read may be asked for from this tick on.
	Unread {
		from: u64,
	},
	Reading,
	/// Read, and one more is to be written.
	Unwritten {
		next: u32,
		from: u64,
	},
	Writing {
		next: u32,
	},
	/// Written down: this boot is number `count` in a row.
	Recorded {
		count: u32,
		from: u64,
	},
	Clearing {
		count: u32,
	},
	/// Settled for the rest of this boot: healthy, or a clear whose outcome is not known.
	Kept {
		count: u32,
	},
	/// No policy restarts this boot, and why.
	Never(&'static str),
}

/// This boot's record.
pub struct Guard {
	state: State,
}

/// How long after a refusal it is asked again, in ticks.
const RETRY_TICKS: u64 = 500;

impl Guard {
	pub const fn new() -> Guard {
		Guard { state: State::Unread { from: 0 } }
	}

	/// The next question for the owner, and that it is being asked. `recordable` is whether what is written now is on a
	/// disk; `healthy` whether this boot has been well for long enough.
	pub fn ask(&mut self, now: u64, recordable: bool, healthy: bool) -> Option<Ask> {
		if !recordable {
			return None;
		}
		match self.state {
			State::Unread { from } if now >= from => {
				self.state = State::Reading;
				Some(Ask::Read)
			}
			State::Unwritten { next, from } if now >= from => {
				self.state = State::Writing { next };
				Some(Ask::Write(next))
			}
			State::Recorded { count, from } if healthy && now >= from => {
				self.state = State::Clearing { count };
				Some(Ask::Write(0))
			}
			_ => None,
		}
	}

	/// How the question ended.
	pub fn answered(&mut self, answer: Answer, now: u64) {
		let from = now.saturating_add(RETRY_TICKS);
		self.state = match (self.state, answer) {
			(State::Reading, Answer::Missing) => State::Unwritten { next: 1, from: 0 },
			(State::Reading, Answer::Value(text)) => match text.parse::<u32>() {
				Ok(count) => State::Unwritten { next: count.saturating_add(1), from: 0 },
				Err(_) => State::Never("the stored count of unhealthy boots is not a number, and it is left as it is"),
			},
			(State::Reading, _) => State::Unread { from },
			(State::Writing { next }, Answer::Written) => State::Recorded { count: next, from: 0 },
			// NOTHING WAS WRITTEN, so writing it later is still once.
			(State::Writing { next }, Answer::Refused) => State::Unwritten { next, from },
			(State::Writing { .. }, _) => State::Never("whether this boot was recorded is not known"),
			(State::Clearing { .. }, Answer::Written) => State::Kept { count: 0 },
			(State::Clearing { count }, Answer::Refused) => State::Recorded { count, from },
			(State::Clearing { count }, _) => State::Kept { count },
			(state, _) => state,
		};
	}

	/// Whether a healthy boot is all that is still waited for.
	pub fn awaits_health(&self) -> bool {
		matches!(self.state, State::Recorded { .. })
	}

	/// When there is something to ask again, or 0.
	pub fn wake_at(&self) -> u64 {
		match self.state {
			State::Unread { from } | State::Unwritten { from, .. } | State::Recorded { from, .. } => from,
			_ => 0,
		}
	}

	/// The count this boot recorded, once it is known to be written down.
	pub fn recorded(&self) -> Option<u32> {
		match self.state {
			State::Recorded { count, .. } | State::Clearing { count } | State::Kept { count } => Some(count),
			_ => None,
		}
	}

	/// Whether a policy may restart the machine now, or why it may not.
	pub fn permits(&self) -> Result<(), &'static str> {
		match (self.state, self.recorded()) {
			(State::Never(why), _) => Err(why),
			(_, Some(count)) if count <= MOST => Ok(()),
			(_, Some(_)) => Err("the last boots were not healthy either, and restarting has not mended it"),
			(_, None) => Err("this boot is not recorded on a disk"),
		}
	}
}

impl Default for Guard {
	fn default() -> Guard {
		Guard::new()
	}
}

#[cfg(test)]
mod tests;
