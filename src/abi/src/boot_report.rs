//! How a service says that its bootstrap failed: the one message, written by the runtime a service links and read by the
//! supervisor that started it.
//!
//! THE CLASS IS THE FAILING PROGRAM'S TO SAY, because it alone knows what went wrong: a role that never came is wrong
//! however often it is started again, and an allocation that found no memory may find some in a second. The supervisor
//! would otherwise have to guess it from the words.

/// The tag that opens the message, in place of the "online" one.
pub const BOOTSTRAP_FAILURE: &[u8] = b"BOOTFAIL";

/// The longest message this writes.
pub const FAILURE_BYTES: usize = 160;

/// Whether starting the same program again can end differently.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FailureClass {
	/// It cannot: something it needs is not there or not as it must be.
	Permanent,
	/// It can: what it ran out of, or whoever it was waiting on, may be there next time.
	Transient,
}

const PERMANENT: &[u8] = b"permanent";
const TRANSIENT: &[u8] = b"transient";

/// Write `BOOTFAIL class step: reason` into `into`, cut to what fits. The length written.
pub fn write_failure(into: &mut [u8], class: FailureClass, step: &[u8], reason: &[u8]) -> usize {
	let class = match class {
		FailureClass::Permanent => PERMANENT,
		FailureClass::Transient => TRANSIENT,
	};
	let mut length = 0;
	for part in [BOOTSTRAP_FAILURE, b" ", class, b" ", step, b": ", reason] {
		let copied = part.len().min(into.len() - length);
		into[length..length + copied].copy_from_slice(&part[..copied]);
		length += copied;
	}
	length
}

/// Read a failure back: its class and its `step: reason`. `None` when `message` is not one, which includes a message that
/// opens like one and names no class.
pub fn read_failure(message: &[u8]) -> Option<(FailureClass, &[u8])> {
	let rest = message.strip_prefix(BOOTSTRAP_FAILURE)?.strip_prefix(b" ")?;
	for (word, class) in [(PERMANENT, FailureClass::Permanent), (TRANSIENT, FailureClass::Transient)] {
		if let Some(why) = rest.strip_prefix(word).and_then(|rest| rest.strip_prefix(b" ")) {
			return Some((class, why));
		}
	}
	None
}

#[cfg(test)]
mod tests;
