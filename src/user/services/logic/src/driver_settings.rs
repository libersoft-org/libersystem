//! The restart policies of the drivers, as ServiceManager hands them to DeviceManager: the default and every override,
//! each a whole policy, under one revision.
//!
//! WHOLE, NOT A CHANGE. DeviceManager installs a set or keeps the one it has, so it never holds half of an edit, and a set
//! that arrives after a newer one is recognised by its number and left alone.
//!
//! WHAT IT ANSWERS IS THE REVISION IT RUNS UNDER, on a channel that came with the set. The control channel the set
//! travels on carries other answers too, and one of those must not be taken for this.

use alloc::string::String;
use alloc::vec::Vec;

use crate::restart_policy::{Kind, Policy, RECORD_BYTES, Record, Target, conflict, refusal};

/// What the message to DeviceManager opens with, and what its answer does.
pub const TAG: &[u8] = b"RESTARTCFG";
pub const APPLIED: &[u8] = b"APPLIED";

/// One complete set.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DriverSettings {
	/// 0 for the ones this system ships with, which nobody sent.
	pub revision: u64,
	pub default: Policy,
	/// By driver, without the `driver.` its target is written with.
	pub named: Vec<(String, Policy)>,
}

impl DriverSettings {
	/// The settings in force until the first set arrives.
	pub const fn shipped() -> DriverSettings {
		DriverSettings { revision: 0, default: Kind::Driver.shipped(), named: Vec::new() }
	}

	/// The policy a device bound to `driver` is started again under.
	pub fn policy_of(&self, driver: &str) -> Policy {
		self.named.iter().find(|(name, _)| name == driver).map_or(self.default, |(_, policy)| *policy)
	}

	/// The message: the tag, the revision, how many overrides there are, and one line for each policy.
	pub fn encode(&self) -> Vec<u8> {
		let mut out = TAG.to_vec();
		out.extend_from_slice(&self.revision.to_le_bytes());
		out.extend_from_slice(&(self.named.len() as u32).to_le_bytes());
		line(&mut out, &Target::Drivers, &self.default);
		for (name, policy) in &self.named {
			line(&mut out, &Target::Driver(name.clone()), policy);
		}
		out
	}

	/// The set in `message`, or `None` for anything but a whole one: a line cut short, a policy with a parameter missing,
	/// one no driver may have, or the same driver twice.
	pub fn decode(message: &[u8]) -> Option<DriverSettings> {
		let body = message.strip_prefix(TAG)?;
		let (revision, body) = body.split_first_chunk::<8>()?;
		let (count, text) = body.split_first_chunk::<4>()?;
		let mut lines = core::str::from_utf8(text).ok()?.strip_suffix('\n')?.split('\n').map(read);
		let (Target::Drivers, default) = lines.next()?? else { return None };
		let mut named: Vec<(String, Policy)> = Vec::new();
		for read in lines {
			let (Target::Driver(name), policy) = read? else { return None };
			if named.iter().any(|(held, _)| *held == name) {
				return None;
			}
			named.push((name, policy));
		}
		// THE COUNT IS WHAT A MESSAGE CUT AT THE END OF A LINE FAILS BY.
		(named.len() == u32::from_le_bytes(*count) as usize).then_some(DriverSettings { revision: u64::from_le_bytes(*revision), default, named })
	}
}

/// The longest message there is over `names`, each as the registry writes it: every driver overridden, and every policy at
/// its longest. What DeviceManager's receive buffer is made for, since a message cut by a shorter one is refused whole.
pub const fn longest_message(names: &[&[u8]]) -> usize {
	let mut bytes = TAG.len() + 8 + 4 + LINE_BYTES;
	let mut at = 0;
	while at < names.len() {
		bytes += LINE_BYTES + names[at].len();
		at += 1;
	}
	bytes
}

/// One line beside the driver's name: `drivers` or `driver.`, the space, the policy and the newline.
const LINE_BYTES: usize = "drivers".len() + 1 + RECORD_BYTES + 1;

fn line(out: &mut Vec<u8>, target: &Target, policy: &Policy) {
	out.extend_from_slice(target.name().as_bytes());
	out.push(b' ');
	out.extend_from_slice(policy.text().as_bytes());
	out.push(b'\n');
}

fn read(line: &str) -> Option<(Target, Policy)> {
	let (name, policy) = line.split_once(' ')?;
	let target = Target::named(name)?;
	let record = Record::decode(policy)?;
	let whole = Policy { attempts: record.attempts?, delay: record.delay?, backoff: record.backoff?, max_delay: record.max_delay?, reset_after: record.reset_after?, then: record.then? };
	(target.kind() == Kind::Driver && refusal(&target, &record, None).is_none() && conflict(&whole).is_none()).then_some((target, whole))
}

/// The answer that `revision` is what runs.
pub fn applied(revision: u64) -> Vec<u8> {
	let mut out = APPLIED.to_vec();
	out.extend_from_slice(&revision.to_le_bytes());
	out
}

/// The revision such an answer names.
pub fn applied_revision(message: &[u8]) -> Option<u64> {
	Some(u64::from_le_bytes(message.strip_prefix(APPLIED)?.try_into().ok()?))
}

#[cfg(test)]
mod tests;
