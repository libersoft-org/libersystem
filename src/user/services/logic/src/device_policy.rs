//! A device's stored policy: how its records are named, what they decide, and the one queue every use of the owner's
//! ConfigService connection goes through.
//!
//! TWO RECORDS A DEVICE CAN HAVE, AND THEY ARE INDEPENDENT. `device.policy.<device>` says it is disabled and
//! `device.policy.<device>.select` says which driver to try first. A device can carry both, and a decision read from
//! one of them alone is half a decision - so nothing here answers for a device until both are known.
//!
//! ONE QUEUE, BECAUSE THERE IS ONE CONNECTION. An arrival's lookup, an operator's edit, a query for what is stored and
//! a persisted incident all speak on it. Taken one at a time, in order, each has the answer that belongs to it and a
//! lookup's two reads have no edit between them.

use crate::config_owner::{Answer, Connection, Outcome, Owner, Request};
use crate::config_tree::DEVICE_POLICY_PREFIX;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use base_proto::generated::liber::base::v1::Error;

const SELECT_SUFFIX: &str = ".select";
const INCIDENT_PREFIX: &str = "device.policy.incident.";
const INCIDENT_ROW_PREFIX: &str = "device.policy.incident-at.";
/// What a stored disable says.
pub const DISABLED: &str = "disabled";
/// What a stored selection opens with, ahead of the driver's name.
pub const SELECT_VALUE: &str = "select=";

/// The key `device`'s disable is under.
pub fn disable_key(device: &str) -> String {
	joined(&[DEVICE_POLICY_PREFIX, device])
}

/// The key `device`'s selection is under.
pub fn select_key(device: &str) -> String {
	joined(&[DEVICE_POLICY_PREFIX, device, SELECT_SUFFIX])
}

/// The key `device`'s last incident is under.
pub fn incident_key(device: &str) -> String {
	joined(&[INCIDENT_PREFIX, device])
}

/// Whether `key` is an incident record that describes nothing any more: one for a device `present` does not know, or a
/// row map, which nothing writes now and whose row numbers belong to the boot that wrote them.
pub fn is_stale_incident(key: &str, present: impl Fn(&str) -> bool) -> bool {
	key.starts_with(INCIDENT_ROW_PREFIX) || key.strip_prefix(INCIDENT_PREFIX).is_some_and(|device| !present(device))
}

fn joined(parts: &[&str]) -> String {
	let mut whole = String::new();
	for part in parts {
		whole.push_str(part);
	}
	whole
}

/// What is stored for one device.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Policy {
	pub disabled: bool,
	/// The driver an operator chose, by name.
	pub selected: Option<String>,
}

/// EVERY DEVICE RECORD THE BOOT'S ONE READ FOUND, those of devices this machine does not have now among them: one of
/// them may be plugged in before ConfigService is up to be asked.
#[derive(Default)]
pub struct Snapshot {
	devices: Vec<(String, Policy)>,
}

impl Snapshot {
	/// The device records among a stored tree's entries.
	pub fn of(entries: &[(String, String)]) -> Snapshot {
		let mut snapshot = Snapshot::default();
		for (key, value) in entries {
			let Some(name) = key.strip_prefix(DEVICE_POLICY_PREFIX) else { continue };
			if key.starts_with(INCIDENT_PREFIX) || key.starts_with(INCIDENT_ROW_PREFIX) {
				continue;
			}
			if let Some(device) = name.strip_suffix(SELECT_SUFFIX) {
				if let Some(driver) = value.strip_prefix(SELECT_VALUE) {
					snapshot.entry(device).selected = Some(String::from(driver));
				}
			} else if value == DISABLED {
				snapshot.entry(name).disabled = true;
			}
		}
		snapshot
	}

	/// What is stored for `device`.
	pub fn policy(&self, device: &str) -> Policy {
		self.devices.iter().find(|(name, _)| name == device).map(|(_, policy)| policy.clone()).unwrap_or_default()
	}

	fn entry(&mut self, device: &str) -> &mut Policy {
		let at = match self.devices.iter().position(|(name, _)| name == device) {
			Some(at) => at,
			None => {
				self.devices.push((String::from(device), Policy::default()));
				self.devices.len() - 1
			}
		};
		&mut self.devices[at].1
	}
}

/// WHICH DEVICE A QUESTION IS ABOUT: the row it is in, and which arrival in that row it is. A row is refilled by
/// whatever is plugged in next, so the row alone would hand one device's answer to its successor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Device {
	pub index: u64,
	pub arrival: u64,
}

/// Who asked, for an answer that is given later: the connection and the correlation the reply must carry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Caller {
	pub channel: u64,
	pub correlation: u32,
}

/// What an operator's edit writes: a value under a key, or the key's removal.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Write {
	pub key: String,
	pub value: Option<String>,
}

/// How an edit ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Edited {
	/// It had nothing to write, so whoever asked is answered from the decision alone.
	NothingToWrite,
	/// The owner's own acknowledgement says it is stored.
	Stored,
	/// It is not stored.
	Refused,
	/// It was delivered and nothing says whether it is stored.
	Uncertain,
}

/// What a finished piece of work comes back as.
#[derive(PartialEq, Eq, Debug)]
pub enum Done<E> {
	/// Both of a device's records are known.
	Decided {
		device: Device,
		name: String,
		policy: Policy,
	},
	/// `device`'s records could not be read, for the first time since it was asked about. They are asked for again until
	/// they can be, and nobody is told a second time.
	Waiting {
		device: Device,
	},
	Edited {
		caller: Caller,
		edit: E,
		ended: Edited,
	},
	Queried {
		caller: Caller,
		stored: Result<Policy, Error>,
	},
	/// The incident numbered `serial` on `device`: stored, or to be offered again.
	Incident {
		device: Device,
		serial: u64,
		stored: bool,
	},
	/// The keys the owner holds, for the caller to say which are stale.
	Keys(Option<Vec<String>>),
}

enum Task<E> {
	Lookup { device: Device, name: String, disabled: Option<bool> },
	Edit { caller: Caller, edit: E },
	Query { caller: Caller, name: String, disabled: Option<bool> },
	Incident { device: Device, serial: u64, write: Write },
	Keys,
	Forget { key: String },
}

// A lookup that did not get both its answers, and when it is asked again.
struct Again {
	device: Device,
	name: String,
	due: u64,
	delay: u64,
}

/// How long before a lookup that failed is made again, in ticks of a hundredth of a second. The delay doubles to its cap:
/// a ConfigService that cannot read its tree says so for as long as it cannot.
pub const RETRY_FIRST: u64 = 50;
pub const RETRY_LONGEST: u64 = 800;

/// The queue and the connection it speaks on.
pub struct Store<C, E> {
	owner: Owner<C>,
	queue: VecDeque<Task<E>>,
	running: Option<Task<E>>,
	again: Vec<Again>,
	// The delay each waiting lookup has reached, so one that keeps failing keeps slowing down.
	delays: Vec<(Device, u64)>,
	// WHETHER A LIVE OWNER HAS EVER ANSWERED FOR THIS PROGRAM. From then on what is stored is what it says, and a
	// device it cannot be asked about waits.
	taken_over: bool,
	// How long one request may take, in the same ticks.
	allowance: u64,
}

impl<C: Connection, E> Store<C, E> {
	/// A store with no owner yet, whose requests may each take `allowance` ticks - the caller's to say, because a write
	/// goes to a disk and how long that takes is a fact about the machine.
	pub const fn new(allowance: u64) -> Store<C, E> {
		Store { owner: Owner::new(), queue: VecDeque::new(), running: None, again: Vec::new(), delays: Vec::new(), taken_over: false, allowance }
	}

	/// Whether the live owner is where a device's policy comes from. Before that it is the boot's snapshot.
	pub fn taken_over(&self) -> bool {
		self.taken_over
	}

	pub fn connection(&self) -> Option<&C> {
		self.owner.connection()
	}

	/// TAKE A NEW OWNER'S CONNECTION. What the old one was asked and did not answer is asked again from its beginning,
	/// except an edit: one that had left may have been carried out, and making it twice is not this program's to choose.
	pub fn replace(&mut self, connection: C, now: u64) -> Option<Done<E>> {
		self.taken_over = true;
		let ended = self.owner.replace(connection);
		// WAITING LOOKUPS ARE MADE AT ONCE: they were waiting for exactly this.
		for lookup in self.again.iter_mut() {
			lookup.due = now;
		}
		self.delays.clear();
		let task = self.running.take()?;
		match task {
			Task::Edit { caller, edit } if ended == Some(Outcome::Unanswered) => Some(Done::Edited { caller, edit, ended: Edited::Uncertain }),
			Task::Lookup { device, name, .. } => {
				self.queue.push_front(Task::Lookup { device, name, disabled: None });
				None
			}
			Task::Query { caller, name, .. } => {
				self.queue.push_front(Task::Query { caller, name, disabled: None });
				None
			}
			task => {
				self.queue.push_front(task);
				None
			}
		}
	}

	/// Ask for both of `device`'s records.
	pub fn look_up(&mut self, device: Device, name: String) {
		self.queue.push_back(Task::Lookup { device, name, disabled: None });
	}

	/// `device` has gone: nothing is asked about it any more, and an answer still on its way is nobody's.
	pub fn forget_device(&mut self, device: Device) {
		self.queue.retain(|task| !matches!(task, Task::Lookup { device: held, .. } if *held == device));
		self.again.retain(|lookup| lookup.device != device);
		self.delays.retain(|(held, _)| *held != device);
		if matches!(&self.running, Some(Task::Lookup { device: held, .. }) if *held == device) {
			self.owner.cancel();
			self.running = None;
		}
	}

	pub fn edit(&mut self, caller: Caller, edit: E) {
		self.queue.push_back(Task::Edit { caller, edit });
	}

	pub fn query(&mut self, caller: Caller, name: String) {
		self.queue.push_back(Task::Query { caller, name, disabled: None });
	}

	pub fn incident(&mut self, device: Device, serial: u64, write: Write) {
		self.queue.push_back(Task::Incident { device, serial, write });
	}

	pub fn keys(&mut self) {
		self.queue.push_back(Task::Keys);
	}

	pub fn forget(&mut self, key: String) {
		self.queue.push_back(Task::Forget { key });
	}

	/// Whether `channel` has asked for something it has not been answered.
	pub fn owes(&self, channel: u64) -> bool {
		self.queue.iter().chain(self.running.as_ref()).any(|task| matches!(task, Task::Edit { caller, .. } | Task::Query { caller, .. } if caller.channel == channel))
	}

	/// CARRY ON AS FAR AS WHAT HAS ARRIVED ALLOWS, and answer with one finished piece of work, or `None` when there is
	/// nothing more to do until something arrives or `wake_at` comes.
	///
	/// ONE AT A TIME, so the caller acts on each before the next is even begun: `decide` is asked what an edit writes
	/// when its turn comes, and by then the edit before it has taken effect on the device they may share.
	pub fn drive(&mut self, now: u64, mut decide: impl FnMut(&E) -> Option<Write>) -> Option<Done<E>> {
		// WHAT ARRIVED WITH NOTHING ASKED IS READ TOO: a late answer left on the channel would keep it ready for ever.
		loop {
			let outcome = self.owner.drive(now);
			if let Some(outcome) = outcome {
				let task = self.running.take()?;
				if let Some(done) = self.settle(task, outcome, now) {
					return Some(done);
				}
				continue;
			}
			if self.running.is_some() {
				return None;
			}
			let due = self.again.iter().position(|lookup| lookup.due <= now).filter(|_| self.owner.connected());
			if let Some(at) = due {
				let lookup = self.again.swap_remove(at);
				self.delays.push((lookup.device, lookup.delay));
				self.queue.push_front(Task::Lookup { device: lookup.device, name: lookup.name, disabled: None });
			}
			let task = self.next_task()?;
			let request = match &task {
				Task::Lookup { name, .. } | Task::Query { name, .. } => Request::Get(disable_key(name)),
				Task::Edit { edit, .. } => match decide(edit) {
					Some(Write { key, value: Some(value) }) => Request::Set(key, value),
					Some(Write { key, value: None }) => Request::Remove(key),
					None => {
						let Task::Edit { caller, edit } = task else { return None };
						return Some(Done::Edited { caller, edit, ended: Edited::NothingToWrite });
					}
				},
				Task::Incident { write, .. } => match &write.value {
					Some(value) => Request::Set(write.key.clone(), value.clone()),
					None => Request::Remove(write.key.clone()),
				},
				Task::Keys => Request::List,
				Task::Forget { key } => Request::Remove(key.clone()),
			};
			if self.owner.begin(request, now.saturating_add(self.allowance)) {
				self.running = Some(task);
			} else if let Some(done) = self.settle(task, Outcome::Unsent, now) {
				return Some(done);
			}
		}
	}

	// The next piece of work that may begin. A lookup waits for an owner to ask; everything else is answered without
	// one, because somebody is waiting for the answer.
	fn next_task(&mut self) -> Option<Task<E>> {
		if self.owner.connected() {
			return self.queue.pop_front();
		}
		let at = self.queue.iter().position(|task| !matches!(task, Task::Lookup { .. }))?;
		self.queue.remove(at)
	}

	/// When to come back if nothing arrives, or 0 for never.
	pub fn wake_at(&self, now: u64) -> u64 {
		let lookups = self.again.iter().map(|lookup| lookup.due).filter(|_| self.owner.connected()).min();
		let request = Some(self.owner.wake_at(now)).filter(|at| *at != 0);
		lookups.into_iter().chain(request).min().unwrap_or(0)
	}

	/// This program did not drive the queue for a while, so the request in flight is given its time again.
	pub fn resume(&mut self, now: u64) {
		self.owner.extend(now.saturating_add(self.allowance));
	}

	// What `outcome` means for `task`: finished, or on to its second read.
	fn settle(&mut self, task: Task<E>, outcome: Outcome, now: u64) -> Option<Done<E>> {
		match task {
			Task::Lookup { device, name, disabled } => {
				let Ok(value) = record(outcome) else {
					return self.look_up_later(device, name, now);
				};
				let Some(disabled) = disabled else {
					let disabled = Some(is_disable(value));
					let begun = self.owner.begin(Request::Get(select_key(&name)), now.saturating_add(self.allowance));
					if !begun {
						return self.look_up_later(device, name, now);
					}
					self.running = Some(Task::Lookup { device, name, disabled });
					return None;
				};
				self.delays.retain(|(held, _)| *held != device);
				Some(Done::Decided { device, name, policy: Policy { disabled, selected: selection(value) } })
			}
			Task::Query { caller, name, disabled } => {
				let value = match record(outcome) {
					Ok(value) => value,
					Err(error) => return Some(Done::Queried { caller, stored: Err(error) }),
				};
				let Some(disabled) = disabled else {
					let disabled = Some(is_disable(value));
					if !self.owner.begin(Request::Get(select_key(&name)), now.saturating_add(self.allowance)) {
						return Some(Done::Queried { caller, stored: Err(Error::Again) });
					}
					self.running = Some(Task::Query { caller, name, disabled });
					return None;
				};
				Some(Done::Queried { caller, stored: Ok(Policy { disabled, selected: selection(value) }) })
			}
			Task::Edit { caller, edit } => Some(Done::Edited {
				caller,
				edit,
				ended: match outcome {
					Outcome::Answered(Answer::Done) => Edited::Stored,
					// THE SERVICE'S OWN WORD THAT IT DOES NOT KNOW is not a refusal.
					Outcome::Answered(Answer::Refused(Error::CommitUncertain)) => Edited::Uncertain,
					Outcome::Answered(Answer::Refused(_)) | Outcome::Unsent => Edited::Refused,
					Outcome::Answered(_) | Outcome::Unanswered => Edited::Uncertain,
				},
			}),
			Task::Incident { device, serial, .. } => Some(Done::Incident { device, serial, stored: outcome == Outcome::Answered(Answer::Done) }),
			Task::Keys => Some(Done::Keys(match outcome {
				Outcome::Answered(Answer::Entries(entries)) => Some(entries.into_iter().map(|(key, _)| key).collect()),
				_ => None,
			})),
			// A LEFTOVER THAT COULD NOT BE REMOVED is found again by the next owner's list.
			Task::Forget { .. } => None,
		}
	}

	// BOTH ANSWERS OR NEITHER: a lookup that failed on its second read has not half succeeded, because an edit may be
	// stored before the pair is asked for again.
	fn look_up_later(&mut self, device: Device, name: String, now: u64) -> Option<Done<E>> {
		let reached = self.delays.iter().position(|(held, _)| *held == device).map(|at| self.delays.swap_remove(at).1);
		let delay = reached.map_or(RETRY_FIRST, |delay| (delay * 2).min(RETRY_LONGEST));
		self.again.push(Again { device, name, due: now.saturating_add(delay), delay });
		if reached.is_some() { None } else { Some(Done::Waiting { device }) }
	}
}

// One record: its value, `None` where the owner says there is none, or why that is not known.
fn record(outcome: Outcome) -> Result<Option<String>, Error> {
	match outcome {
		Outcome::Answered(Answer::Value(value)) => Ok(Some(value)),
		Outcome::Answered(Answer::Refused(Error::NotFound)) => Ok(None),
		Outcome::Answered(Answer::Refused(error)) => Err(error),
		Outcome::Answered(_) | Outcome::Unsent | Outcome::Unanswered => Err(Error::Again),
	}
}

fn is_disable(value: Option<String>) -> bool {
	value.is_some_and(|value| value == DISABLED)
}

fn selection(value: Option<String>) -> Option<String> {
	value.and_then(|value| value.strip_prefix(SELECT_VALUE).map(String::from))
}

#[cfg(test)]
mod tests;
