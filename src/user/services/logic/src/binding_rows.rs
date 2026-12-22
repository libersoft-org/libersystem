//! How large the binding snapshot can get: a row for every device, each with its driver's restart policy or the reason it
//! has none.
//!
//! A REPLY BUFFER THE ROWS OUTGROW answers nothing at all, so the program that builds it takes its bound from here, and does
//! not compile where the whole table would not fit what the one that forwards it holds.

use crate::restart_policy::RECORD_BYTES;

/// Why no setting reaches a device, where none does.
pub const MAY_HOLD_THE_VOLUME: &str = "the system volume may be on it";
pub const HOLDS_THE_VOLUME: &str = "the system volume is on it";

/// The most `rows` rows take as DeviceManager answers them, where no driver's name is longer than `longest_name`: the
/// correlation, the count, and every row with each of its texts and options at its longest.
pub const fn reply_bytes(rows: usize, longest_name: usize) -> usize {
	let exemption = if MAY_HOLD_THE_VOLUME.len() > HOLDS_THE_VOLUME.len() { MAY_HOLD_THE_VOLUME.len() } else { HOLDS_THE_VOLUME.len() };
	const COUNTS: usize = 9 * 4 + 4 * 8 + 2;
	const OPTIONS: usize = 1 + 4 + 1 + 8;
	const LENGTHS: usize = 3 * 2;
	4 + 2 + rows * (COUNTS + OPTIONS + LENGTHS + longest_name + RECORD_BYTES + exemption)
}

#[cfg(test)]
#[path = "binding_rows/tests.rs"]
mod tests;
