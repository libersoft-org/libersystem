//! The configuration tree as it is stored, and what a load of it settled.
//!
//! ONE CODEC FOR TWO READERS. ConfigService owns the file and is its only writer; DeviceManager reads it once at
//! boot, before ConfigService runs, for the device records it has to act on before the first driver starts. Two
//! copies of the format would be two answers to one file, so both go through here.
//!
//! AND A LOAD HAS THREE ANSWERS, NOT TWO. A tree that was read whole and one confirmed absent are both the truth about
//! what is stored. A tree that could not be read, or was read and is not whole, is neither: serving the defaults over
//! it is a convenience for the reader who only wants a value, and answering a policy question from it - or writing it
//! back - would be inventing what an operator stored.

use alloc::string::String;
use alloc::vec::Vec;
use base_proto::generated::liber::base::v1::Error;

/// The stored tree's format magic: the magic, a little-endian count, then per entry a length-prefixed UTF-8 key and
/// value.
pub const MAGIC: &[u8; 8] = b"LSCFGTR1";
/// The magic and the count.
const HEADER: usize = 12;

/// The namespaces with an owner. A read under one is a policy question, which a fallback may not answer.
pub const DEVICE_POLICY_PREFIX: &str = "device.policy.";
pub const SERVICE_RESTART_PREFIX: &str = "service.restart.";

/// How whole the bytes were.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
	/// Every record the count promises was read, and nothing follows the last.
	Complete,
	/// The records before the break are good and the rest is missing or malformed.
	Incomplete,
	/// The bytes do not open with this format.
	NotATree,
}

/// The records that could be read, later values over earlier ones, and how whole the bytes were.
pub struct Decoded {
	pub entries: Vec<(String, String)>,
	pub status: Status,
}

/// Read a stored tree back. What was readable is returned whatever the status is, so a caller that only wants a value
/// can still have the records a torn file kept.
pub fn decode(bytes: &[u8]) -> Decoded {
	let mut entries: Vec<(String, String)> = Vec::new();
	if bytes.len() < HEADER || &bytes[..MAGIC.len()] != MAGIC {
		return Decoded { entries, status: Status::NotATree };
	}
	let count = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
	let mut at: usize = HEADER;
	for _ in 0..count {
		let Some((key, next)) = read_lp(bytes, at) else { return Decoded { entries, status: Status::Incomplete } };
		let Some((value, next)) = read_lp(bytes, next) else { return Decoded { entries, status: Status::Incomplete } };
		at = next;
		install(&mut entries, key, value);
	}
	// BYTES PAST THE LAST RECORD are a count that does not describe the file, so this is not what the writer wrote.
	let status = if at == bytes.len() { Status::Complete } else { Status::Incomplete };
	Decoded { entries, status }
}

/// The stored form of `entries`.
pub fn encode<'a>(entries: impl ExactSizeIterator<Item = (&'a str, &'a str)>) -> Vec<u8> {
	let mut bytes: Vec<u8> = Vec::new();
	bytes.extend_from_slice(MAGIC);
	bytes.extend_from_slice(&(entries.len() as u32).to_le_bytes());
	for (key, value) in entries {
		for text in [key, value] {
			bytes.extend_from_slice(&(text.len() as u16).to_le_bytes());
			bytes.extend_from_slice(text.as_bytes());
		}
	}
	bytes
}

/// Lay `key = value` over `entries`: over the entry already there, or after the rest.
pub fn install(entries: &mut Vec<(String, String)>, key: String, value: String) {
	match entries.iter_mut().find(|(held, _)| *held == key) {
		Some((_, held)) => *held = value,
		None => entries.push((key, value)),
	}
}

// One length-prefixed UTF-8 string at `at`, and the offset past it.
fn read_lp(bytes: &[u8], at: usize) -> Option<(String, usize)> {
	let length = bytes.get(at..at.checked_add(2)?)?;
	let from = at + 2;
	let end = from + u16::from_le_bytes([length[0], length[1]]) as usize;
	Some((String::from(core::str::from_utf8(bytes.get(from..end)?).ok()?), end))
}

/// What reading the stored tree came to, said by whoever did the reading.
pub enum Read {
	/// The bytes were read, and this is what they held.
	Tree(Decoded),
	/// The volume said there is no such file. The only answer that means nothing was ever stored.
	Absent,
	/// Anything else: the transport failed, the open was refused, no file handle came back, it would not map.
	Unreadable,
}

/// What a load settled about the stored tree.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Load {
	/// The tree held is the stored one - read whole, or confirmed absent - or there is no store by design.
	Settled,
	/// What is stored is not known, and this is how a policy question is answered until it is: `Again` where asking the
	/// volume once more may help, `Io` where the bytes themselves are not a whole tree.
	Unresolved(Error),
}

impl Load {
	/// What `read` settled.
	pub fn of(read: &Read) -> Load {
		match read {
			Read::Tree(tree) if tree.status == Status::Complete => Load::Settled,
			Read::Tree(_) => Load::Unresolved(Error::Io),
			Read::Absent => Load::Settled,
			Read::Unreadable => Load::Unresolved(Error::Again),
		}
	}

	/// Whether a read of `key` may be answered from the tree held.
	///
	/// ONLY A POLICY QUESTION IS REFUSED. `system.name` answered from the defaults is what a service that wants a
	/// name has always been given on a machine whose tree could not be read; a device's stored disable answered `not
	/// found` from the same defaults would bind the device.
	pub fn admits_read(self, key: &str) -> Result<(), Error> {
		if key.starts_with(DEVICE_POLICY_PREFIX) || key.starts_with(SERVICE_RESTART_PREFIX) { self.admits_whole() } else { Ok(()) }
	}

	/// Whether the tree may be answered for, or written back, as a whole. Every edit writes the entire tree, so an
	/// edit of any key while the stored one is unknown would replace records nobody has read.
	pub fn admits_whole(self) -> Result<(), Error> {
		match self {
			Load::Settled => Ok(()),
			Load::Unresolved(error) => Err(error),
		}
	}
}

/// WHEN AN UNRESOLVED LOAD IS TRIED AGAIN: at the first request after a delay that doubles to a cap, so a volume that
/// stays unreadable costs its callers one read of it now and then rather than one each.
pub struct Reload {
	due: u64,
	delay: u64,
}

/// The first delay before a load is tried again, and the longest, in ticks of a hundredth of a second.
pub const RELOAD_FIRST: u64 = 50;
pub const RELOAD_LONGEST: u64 = 800;

impl Reload {
	pub const fn new() -> Reload {
		Reload { due: 0, delay: RELOAD_FIRST }
	}

	/// A load at `now` did not settle.
	pub fn failed(&mut self, now: u64) {
		self.due = now.saturating_add(self.delay);
		self.delay = (self.delay * 2).min(RELOAD_LONGEST);
	}

	/// Whether the next load may be tried at `now`.
	pub fn is_due(&self, now: u64) -> bool {
		now >= self.due
	}

	/// The load settled: the next failure starts at the first delay again.
	pub fn settled(&mut self) {
		*self = Reload::new();
	}
}

impl Default for Reload {
	fn default() -> Reload {
		Reload::new()
	}
}

#[cfg(test)]
mod tests;
