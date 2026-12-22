// THE LIFECYCLE IN THE JOURNAL: one structured record for each time a service started, stopped, failed or came back, the
// way systemd journals a unit's.
//
// BEST EFFORT, AND NEVER WAITED FOR. LogService is a service like the others - it can be starting, slow, or the one that
// failed - and what this program does next does not depend on whether a record of the last thing was kept. So a record
// waits its turn with a deadline of its own, the queue has an end, and what does not fit or does not get there in time is
// dropped; the console line that goes with it was printed already.
//
// ON A CONNECTION OF THIS PROGRAM'S OWN, minted over LogService's bootstrap channel, which nobody else can speak on. The
// root its clients are minted from is theirs: a slow record here must not hold up a mint for one of them.

use super::*;
use alloc::collections::VecDeque;

// How many records may wait at once.
const RECORDS_KEPT: usize = 64;
// How long a record may take from the event to LogService's answer: connection, submission and reply together.
const RECORD_TICKS: u64 = 5 * TICKS_PER_SECOND;
// How long LogService has to mint a connection, and how long before one it did not mint is asked for again.
const MINT_TICKS: u64 = 5 * TICKS_PER_SECOND;
const MINT_RETRY_TICKS: u64 = TICKS_PER_SECOND;

// The request for a connection. Its answer comes on LogService's control channel, which `read_control` alone reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mint {
	Idle { from: u64 },
	Asked { until: u64 },
	// GIVEN UP ON AND STILL OWED: the answer says nothing of which request it is for, so another is not made before this
	// one has come and been closed.
	Owed,
}

struct Record {
	bytes: Vec<u8>,
	deadline: u64,
}

pub(super) struct Journal {
	connection: u64,
	mint: Mint,
	records: VecDeque<Record>,
	writing: Option<Ticket>,
}

impl Journal {
	pub(super) const fn new() -> Journal {
		Journal { connection: 0, mint: Mint::Idle { from: 0 }, records: VecDeque::new(), writing: None }
	}

	pub(super) fn owns(&self, ticket: Ticket) -> bool {
		self.writing == Some(ticket)
	}

	// LOGSERVICE'S INSTANCE HAS GONE, and everything that was its. The connection, for the caller to close.
	pub(super) fn lost(&mut self) -> u64 {
		self.mint = Mint::Idle { from: 0 };
		self.writing = None;
		core::mem::take(&mut self.connection)
	}

	// The answer to the mint, whichever one it is for.
	pub(super) fn minted(&mut self, handles: Vec<u64>) {
		let connection = io::connection_in(handles);
		match core::mem::replace(&mut self.mint, Mint::Idle { from: 0 }) {
			Mint::Asked { .. } if self.connection == 0 => match connection {
				Some(connection) => self.connection = connection,
				None => self.mint = Mint::Idle { from: clock().saturating_add(MINT_RETRY_TICKS) },
			},
			_ => io::close_all(&[connection.unwrap_or(0)]),
		}
	}

	pub(super) fn wake_at(&self, now: u64) -> u64 {
		let mint = match self.mint {
			Mint::Asked { until } => until,
			// ONE THAT IS DUE AND WAS NOT MADE WAITS FOR LOGSERVICE, and its start is what wakes this.
			Mint::Idle { from } if self.connection == 0 && from > now => from,
			_ => 0,
		};
		sooner(mint, self.records.front().map_or(0, |record| record.deadline))
	}
}

impl Supervisor {
	// Write down that `event` happened to `source`.
	pub(super) fn record_event(&mut self, source: &[u8], event: &[u8]) {
		if self.journal.records.len() >= RECORDS_KEPT {
			return;
		}
		let entry = Entry { timestamp: clock(), severity: Severity::Info, source: String::from_utf8_lossy(source).into_owned(), fields: alloc::vec![Field { key: String::from("event"), value: String::from_utf8_lossy(event).into_owned() }] };
		let (bytes, _) = io::request_of(|script| log::Client::new(script).emit(&entry));
		self.journal.records.push_back(Record { bytes, deadline: clock().saturating_add(RECORD_TICKS) });
	}

	pub(super) fn drive_journal(&mut self, now: u64) -> bool {
		while self.journal.records.front().is_some_and(|record| now >= record.deadline) {
			self.journal.records.pop_front();
		}
		if self.journal.connection == 0 {
			let service = self.set.at(b"log_service").map_or(0, |(_, channel)| channel);
			match self.journal.mint {
				Mint::Asked { until } if now >= until => self.journal.mint = Mint::Owed,
				Mint::Idle { from } if service != 0 && now >= from => {
					self.journal.mint = match try_send_outcome(service, &CONNECT_OP.to_le_bytes(), 0) {
						SendOutcome::Delivered => {
							self.mark(b"journal", "minting");
							Mint::Asked { until: now.saturating_add(MINT_TICKS) }
						}
						SendOutcome::Stalled => Mint::Idle { from: now.saturating_add(io::RESEND_TICKS) },
						SendOutcome::Failed => Mint::Idle { from: now.saturating_add(MINT_RETRY_TICKS) },
					};
				}
				_ => {}
			}
			return false;
		}
		// ONE WRITE AT A TIME.
		if self.journal.writing.is_some() {
			return false;
		}
		let Some(record) = self.journal.records.pop_front() else { return false };
		self.journal.writing = Some(self.lines.ask(self.journal.connection, record.bytes, Vec::new(), record.deadline));
		self.mark(b"journal", "writing");
		true
	}

	// A WRITE NOBODY ANSWERED TAKES ITS CONNECTION WITH IT, so an answer that comes after all is not taken for the next
	// one's. And it is not made again: it may well have been kept.
	pub(super) fn journal_answered(&mut self, ended: Ended) {
		self.journal.writing = None;
		match ended {
			Ended::Answered { handles, .. } => io::close_all(&handles),
			Ended::Unsent | Ended::Unanswered => {
				let connection = core::mem::take(&mut self.journal.connection);
				self.retire(connection);
				self.mark(b"journal", "lost");
			}
		}
	}

	// THE SAME RECORD, WAITED FOR NO LONGER THAN `ticks` - for the orderly shutdown, which nothing else runs beside.
	// LogService outlives services it may itself be waiting on there: an unbounded round trip once held the whole sequence
	// for half a minute after `process_service` was killed, past the forced power-off deadline.
	pub(super) fn record_within(&mut self, source: &[u8], event: &[u8], ticks: u64) {
		self.record_event(source, event);
		let until = clock().saturating_add(ticks);
		while self.journal.connection != 0 && (self.journal.writing.is_some() || !self.journal.records.is_empty()) {
			let now = clock();
			if now >= until {
				let connection = self.journal.lost();
				self.retire(connection);
				break;
			}
			for (ticket, ended) in self.lines.drive(now, &mut io::Wire) {
				self.answered(ticket, ended);
			}
			if !self.drive_journal(now) && self.journal.connection != 0 {
				wait(self.journal.connection, until.min(now.saturating_add(io::RESEND_TICKS)));
			}
		}
	}
}
