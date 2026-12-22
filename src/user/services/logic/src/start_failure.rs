//! Why a start failed, and whether starting again can end differently.
//!
//! THE CAUSE IS DECIDED WHERE IT IS KNOWN and carried from there. A failure turned into `-1` on its way up can be
//! retried or not retried, and either is a guess: retrying a program that is not on the volume spends the whole budget
//! on it, and not retrying one that found no memory for a moment leaves a service down that the next second would have
//! brought up.

use abi::boot_report::read_failure;
use alloc::string::String;
use base_proto::generated::liber::base::v1::Error;

pub use abi::boot_report::FailureClass as Class;

/// One failed start: its class and what an operator is told.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StartFailure {
	pub class: Class,
	pub why: String,
}

impl StartFailure {
	pub fn permanent(why: impl Into<String>) -> StartFailure {
		StartFailure { class: Class::Permanent, why: why.into() }
	}

	pub fn transient(why: impl Into<String>) -> StartFailure {
		StartFailure { class: Class::Transient, why: why.into() }
	}
}

/// The class of a typed refusal. What says the request itself is wrong stays wrong; what says "not now" - the peer gone
/// and an answer that never came among them - may be right the next time.
pub fn class_of(error: Error) -> Class {
	match error {
		Error::Denied | Error::NotFound | Error::Invalid | Error::Unsupported | Error::Corrupt => Class::Permanent,
		_ => Class::Transient,
	}
}

/// What a refusal of the kernel's means to whoever asked for a program: what it has no room for now is `Again`, and an
/// image it will not take is `Invalid`.
pub fn refusal_of(code: i64) -> Error {
	match code {
		abi::ERR_NO_MEMORY | abi::ERR_RESOURCE_EXHAUSTED | abi::ERR_WOULD_BLOCK | abi::ERR_TIMED_OUT | abi::ERR_INTERRUPTED => Error::Again,
		abi::ERR_PEER_CLOSED => Error::Closed,
		abi::ERR_ACCESS_DENIED => Error::Denied,
		_ => Error::Invalid,
	}
}

/// The refusal that speaks for two tries at the same thing. One that can pass outweighs one that cannot, because the
/// next try may end there; and between two that cannot, something found and refused says more than nothing found.
pub fn weightier(earlier: Error, later: Error) -> Error {
	match (class_of(earlier), class_of(later)) {
		(Class::Transient, _) => earlier,
		(_, Class::Transient) => later,
		_ if earlier == Error::NotFound => later,
		_ => earlier,
	}
}

/// What the first message a started program sends came to.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Report<'a> {
	/// It is up. `text` is the report, and `rest` whatever it put behind the NUL that ends it.
	Online { text: &'a [u8], rest: &'a [u8] },
	/// It could not be started and says why.
	Failed(StartFailure),
	/// It is neither, so nothing is known about the program that sent it.
	Unexpected,
}

/// Read the message a program answers its bootstrap with. `program` is the manifest's name for it: a report counts as
/// that program's only when it names it.
///
/// THE FAILURE IS LOOKED FOR FIRST. A supervisor that takes whatever arrives for "online" publishes the roots of a
/// program that has just said it is exiting.
pub fn read_report<'a>(message: &'a [u8], program: &[u8]) -> Report<'a> {
	if let Some((class, why)) = read_failure(message) {
		return Report::Failed(StartFailure { class, why: String::from_utf8_lossy(why).into_owned() });
	}
	let end = message.iter().position(|byte| *byte == 0).unwrap_or(message.len());
	let text = &message[..end];
	if !names(text, program) {
		return Report::Unexpected;
	}
	Report::Online { text, rest: message.get(end + 1..).unwrap_or_default() }
}

// `ConfigService: online`, with anything after a space behind it: a volume's service says which volume. The report spells
// the program's name its own way, and the letters are the same.
fn names(text: &[u8], program: &[u8]) -> bool {
	let Some(colon) = text.iter().position(|byte| *byte == b':') else { return false };
	let Some(rest) = text[colon..].strip_prefix(b": online") else { return false };
	let letters = |name: &[u8]| -> String { name.iter().filter(|byte| byte.is_ascii_alphanumeric()).map(|byte| byte.to_ascii_lowercase() as char).collect() };
	(rest.is_empty() || rest[0] == b' ') && letters(&text[..colon]) == letters(program)
}

#[cfg(test)]
mod tests;
