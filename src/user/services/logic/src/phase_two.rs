//! What DeviceManager answers once it has started the drivers on the system volume, and the disks the media volumes
//! are given afterwards.
//!
//! THE SET IS STAGED AND TAKEN WHOLE. One of its answers says which of the boot's disks are on a controller an
//! operator disabled, and a supervisor that acted on the others while that one was missing would have to guess it -
//! and the only guess available is that nothing is excluded, which is the one answer that opens a disk somebody
//! turned off. So nothing here is usable until every answer has arrived, and anything that ends the exchange early is
//! a failure with no media disk in it.

use alloc::vec::Vec;

/// Where each answer is in `TAGS`: the ones that carry a fact or a channel, which are read back by name.
const NET: usize = 0;
const GPU: usize = 1;
const SND: usize = 2;
const INPUT: usize = 3;
const USB: usize = 4;
const INPUT2: usize = 5;
const KEYS: usize = 6;
const TRUSTEDKEYS: usize = 7;
const ANSWERS: usize = 10;

/// What each answer's tag is, and what follows it.
const TAGS: [(&[u8], Body); ANSWERS] = [
	(b"NET", Body::Fact),
	(b"GPU", Body::Fact),
	(b"SND", Body::Fact),
	(b"INPUT", Body::Fact),
	(b"USB", Body::Fact),
	(b"INPUT2", Body::Fact),
	(b"KEYS", Body::Channel),
	(b"TRUSTEDKEYS", Body::Channel),
	(b"USBBUS", Body::Nothing),
	(EXCLUDE_TAG, Body::Probes),
];

/// The tag of the exclusions, one byte per probe behind it.
pub const EXCLUDE_TAG: &[u8] = b"EXCLUDE";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Body {
	// One byte: whether this machine has such a driver bound.
	Fact,
	// The tag alone.
	Nothing,
	// The tag alone, with a channel or with none.
	Channel,
	// One byte for each probe the supervisor handed over.
	Probes,
}

/// Why the exchange has no answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Failed {
	/// The request did not reach DeviceManager.
	NotAsked,
	/// An answer nothing asked for: a tag that is not one of these, or one of these with the wrong body.
	Malformed,
	/// The same answer twice.
	Repeated,
	/// DeviceManager closed the channel.
	Closed,
	/// The set was not complete by its deadline.
	Expired,
}

impl Failed {
	pub fn reason(self) -> &'static [u8] {
		match self {
			Failed::NotAsked => b"the request for them did not reach DeviceManager",
			Failed::Malformed => b"an answer was malformed",
			Failed::Repeated => b"an answer came twice",
			Failed::Closed => b"DeviceManager closed the exchange",
			Failed::Expired => b"the answers were not complete in time",
		}
	}
}

/// The complete set.
#[derive(Debug, PartialEq, Eq)]
pub struct Answers {
	pub net: bool,
	pub gpu: bool,
	pub snd: bool,
	pub input: bool,
	pub usb: bool,
	pub usb_pointer: bool,
	pub keys: u64,
	pub trusted_keys: u64,
	/// One flag per probe, in the order the probes were handed over: whether its controller is excluded.
	pub excluded: Vec<bool>,
}

/// The answers as they arrive.
pub struct Staged {
	seen: [bool; ANSWERS],
	facts: [bool; ANSWERS],
	channels: [u64; ANSWERS],
	excluded: Vec<bool>,
	probes: usize,
}

impl Staged {
	/// Room for the answers about `probes` disks, or `None` when they do not fit in memory.
	pub fn new(probes: usize) -> Option<Staged> {
		let mut excluded = Vec::new();
		excluded.try_reserve_exact(probes).ok()?;
		Some(Staged { seen: [false; ANSWERS], facts: [false; ANSWERS], channels: [0; ANSWERS], excluded, probes })
	}

	/// The longest answer there is, or `None` when it would not fit a message of `limit` bytes.
	///
	/// ONE BYTE MORE THAN THE LONGEST, so an answer that is too long is seen as too long instead of being cut to
	/// the length that would have been right.
	pub fn message_bytes(probes: usize, limit: usize) -> Option<usize> {
		let longest = TAGS.iter().map(|(tag, _)| tag.len() + 1).max().unwrap_or(0).max(EXCLUDE_TAG.len().checked_add(probes)?);
		if longest > limit { None } else { Some(longest + 1) }
	}

	/// Take one answer and the handle that came with it. A refusal leaves the handle with the caller to close.
	pub fn take(&mut self, message: &[u8], handle: u64) -> Result<(), Failed> {
		// THE TAG AND THE LENGTH NAME THE ANSWER TOGETHER: `INPUT2` opens with `INPUT` and `USBBUS` with `USB`, and only
		// one of each pair has a body of the length that follows.
		let named = TAGS.iter().position(|(tag, body)| {
			let rest = match body {
				Body::Fact => 1,
				Body::Nothing | Body::Channel => 0,
				Body::Probes => self.probes,
			};
			message.starts_with(tag) && message.len() - tag.len() == rest
		});
		let Some(at) = named else { return Err(Failed::Malformed) };
		let (tag, body) = TAGS[at];
		if self.seen[at] {
			return Err(Failed::Repeated);
		}
		if handle != 0 && body != Body::Channel {
			return Err(Failed::Malformed);
		}
		let rest = &message[tag.len()..];
		// A FLAG IS NOUGHT OR ONE. Anything else is not an answer to the question, and reading it as `yes` or `no`
		// would be this side deciding which.
		if rest.iter().any(|flag| *flag > 1) {
			return Err(Failed::Malformed);
		}
		match body {
			Body::Fact => self.facts[at] = rest[0] == 1,
			Body::Nothing => {}
			Body::Channel => self.channels[at] = handle,
			Body::Probes => self.excluded.extend(rest.iter().map(|flag| *flag == 1)),
		}
		self.seen[at] = true;
		Ok(())
	}

	/// Whether every answer is in.
	pub fn complete(&self) -> bool {
		self.seen.iter().all(|seen| *seen)
	}

	/// The set, once it is whole. An incomplete one gives back the channels it held, for the caller to close.
	pub fn finish(self) -> Result<Answers, [u64; 2]> {
		let channels = [self.channels[KEYS], self.channels[TRUSTEDKEYS]];
		if !self.complete() {
			return Err(channels);
		}
		Ok(Answers { net: self.facts[NET], gpu: self.facts[GPU], snd: self.facts[SND], input: self.facts[INPUT], usb: self.facts[USB], usb_pointer: self.facts[INPUT2], keys: channels[0], trusted_keys: channels[1], excluded: self.excluded })
	}
}

/// The disk each media volume is given: a handle, or 0 where the machine has none for it.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct MediaRoles {
	pub fat: u64,
	pub iso: u64,
	pub udf: u64,
}

/// The formats a media role is filled from, as the system storage instance names them.
#[derive(Clone, Copy)]
pub struct MediaFormats {
	pub fat: u8,
	pub iso: u8,
	pub udf: u8,
}

/// GIVE EACH MEDIA ROLE THE FIRST DISK OF ITS FORMAT THAT IS STILL ELIGIBLE, in the order the disks were handed over,
/// and close every other handle once.
///
/// `handles`, `formats` and `excluded` are read by position. `handles` is emptied: what this answers with and what it
/// closed are all of them, so nothing is left that a later start could mistake for a disk.
///
/// AFTER THE EXCLUSIONS, NOT BEFORE. Picking the first FAT disk and then finding its controller disabled leaves the
/// role empty on a machine whose second FAT disk is fine.
pub fn choose(handles: &mut Vec<u64>, formats: &[u8], excluded: &[bool], wanted: MediaFormats, mut close: impl FnMut(u64)) -> MediaRoles {
	let mut roles = MediaRoles::default();
	for (at, handle) in core::mem::take(handles).into_iter().enumerate() {
		if handle == 0 {
			continue;
		}
		// A POSITION WITH NO ANSWER ABOUT IT IS NOT ELIGIBLE. The exchange is refused before this is reached when the
		// flags do not cover the probes, and a disk past the end of either table is one nothing vouched for.
		let eligible = excluded.get(at) == Some(&false);
		let role = match formats.get(at) {
			Some(format) if *format == wanted.fat => Some(&mut roles.fat),
			Some(format) if *format == wanted.iso => Some(&mut roles.iso),
			Some(format) if *format == wanted.udf => Some(&mut roles.udf),
			_ => None,
		};
		match role {
			Some(role) if eligible && *role == 0 => *role = handle,
			_ => close(handle),
		}
	}
	roles
}

#[cfg(test)]
mod tests;
