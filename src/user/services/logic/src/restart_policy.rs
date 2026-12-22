//! How often a service or a driver is started again, how fast, and what happens when that is over.
//!
//! ONE SET OF PARAMETERS FOR BOTH, with a default for services, a default for drivers and an override for any one of
//! either by name. What differs between the two is what `attempts` counts - see [`Kind::unit`] - and that a driver
//! never reboots the machine: a device that fails is no reason to.
//!
//! A STORED RECORD KEEPS WHICH PARAMETERS WERE GIVEN, not the policy they came to. An override that names one parameter
//! follows the default in every other, today and after the default changes, and showing it says what an operator set and
//! not what it happened to equal.
//!
//! THE SUPERVISOR WRITES THESE AND `restartctl` READS THEM BACK, through this one format.

use alloc::format;
use alloc::string::String;

/// The part of the configuration tree these records are under. ServiceManager alone writes it.
pub const NAMESPACE: &str = "service.restart.";
/// How many boots in a row were not healthy, kept beside the records and set by none of them.
pub const UNHEALTHY_KEY: &str = "service.restart.unhealthy";

/// The longest encoded record: every parameter at its longest.
pub const RECORD_BYTES: usize = 160;

/// Milliseconds one tick of the monotonic clock is.
const TICK_MS: u64 = 10;

/// The longest any time here may be: thirty days.
const LONGEST_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// The shortest wait between two attempts, and the shortest healthy interval.
const SHORTEST_DELAY_MS: u64 = TICK_MS;
const SHORTEST_RESET_MS: u64 = 1000;
/// The largest multiplier: past it the second wait is already at any cap worth setting.
const LARGEST_BACKOFF: u32 = 100;

/// Whether a policy is a service's or a driver's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
	Service,
	Driver,
}

impl Kind {
	/// What `attempts` counts for this kind.
	pub const fn unit(self) -> &'static str {
		match self {
			Kind::Service => "automatic retries after the first start",
			Kind::Driver => "automatic binds of a device, the first one included",
		}
	}

	/// The defaults this system ships with.
	pub const fn shipped(self) -> Policy {
		match self {
			Kind::Service => Policy { attempts: Attempts::Finite(5), delay: 1000, backoff: 2, max_delay: 60_000, reset_after: 600_000, then: Then::Stop },
			Kind::Driver => Policy { attempts: Attempts::Finite(3), delay: 100, backoff: 2, max_delay: 1000, reset_after: 600_000, then: Then::Stop },
		}
	}
}

/// How many attempts there are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Attempts {
	Finite(u32),
	Unlimited,
}

impl Attempts {
	/// Whether one more is allowed after `spent`.
	pub const fn allows(self, spent: u32) -> bool {
		match self {
			Attempts::Finite(limit) => spent < limit,
			Attempts::Unlimited => true,
		}
	}

	pub fn text(self) -> String {
		match self {
			Attempts::Finite(limit) => format!("{limit}"),
			Attempts::Unlimited => String::from("unlimited"),
		}
	}
}

/// What happens when the attempts are spent, or at once where nothing may be tried again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Then {
	/// It stays failed until an operator starts it or the next boot.
	Stop,
	/// The machine restarts in order. A service's alone.
	Reboot,
}

impl Then {
	pub const fn text(self) -> &'static str {
		match self {
			Then::Stop => "stop",
			Then::Reboot => "reboot",
		}
	}
}

/// A whole policy. Times are milliseconds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Policy {
	pub attempts: Attempts,
	pub delay: u64,
	pub backoff: u32,
	pub max_delay: u64,
	pub reset_after: u64,
	pub then: Then,
}

impl Policy {
	/// The wait before the attempt that follows failure number `failures` of a streak, in ticks. Saturates at the cap,
	/// and is never less than a tick: a wait of nothing is a loop.
	pub fn wait_ticks(&self, failures: u32) -> u64 {
		let mut wait = self.delay;
		// A MULTIPLIER OF ONE NEVER REACHES THE CAP, and there is nothing to walk for.
		if self.backoff > 1 {
			for _ in 1..failures {
				if wait >= self.max_delay {
					break;
				}
				wait = wait.saturating_mul(u64::from(self.backoff));
			}
		}
		ticks(wait.min(self.max_delay)).max(1)
	}

	/// How long without a fault clears the count, in ticks.
	pub fn reset_ticks(&self) -> u64 {
		ticks(self.reset_after)
	}

	/// The whole policy in the form a stored record is written in.
	pub fn text(&self) -> String {
		Record { attempts: Some(self.attempts), delay: Some(self.delay), backoff: Some(self.backoff), max_delay: Some(self.max_delay), reset_after: Some(self.reset_after), then: Some(self.then) }.encode()
	}
}

/// Milliseconds as ticks, rounded up: a wait is never shorter than what was asked for.
pub const fn ticks(ms: u64) -> u64 {
	ms.div_ceil(TICK_MS)
}

/// One stored record: the parameters that were given.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Record {
	pub attempts: Option<Attempts>,
	pub delay: Option<u64>,
	pub backoff: Option<u32>,
	pub max_delay: Option<u64>,
	pub reset_after: Option<u64>,
	pub then: Option<Then>,
}

/// Every parameter's name, in the order a record and a listing give them.
pub const PARAMETERS: [&str; 6] = ["attempts", "delay", "backoff", "max-delay", "reset-after", "then"];

impl Record {
	pub fn is_empty(&self) -> bool {
		*self == Record::default()
	}

	/// Set the parameter `name` to `value`, as an operator writes both. The refusal says which value and why.
	pub fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
		let refuse = |why: &str| Err(format!("{name} {value}: {why}"));
		match name {
			"attempts" if value == "unlimited" => self.attempts = Some(Attempts::Unlimited),
			"attempts" => match value.parse::<u32>() {
				Ok(limit) => self.attempts = Some(Attempts::Finite(limit)),
				Err(_) => return refuse("a count, or unlimited"),
			},
			"backoff" => match value.parse::<u32>() {
				Ok(factor) if (1..=LARGEST_BACKOFF).contains(&factor) => self.backoff = Some(factor),
				_ => return refuse("a whole number from 1 to 100; 1 keeps every wait the same"),
			},
			"then" => match value {
				"stop" => self.then = Some(Then::Stop),
				"reboot" => self.then = Some(Then::Reboot),
				_ => return refuse("stop or reboot"),
			},
			"delay" | "max-delay" | "reset-after" => {
				let Some(ms) = parse_time(value) else { return refuse("a time such as 100ms, 1s, 10min or 2h") };
				let shortest = if name == "reset-after" { SHORTEST_RESET_MS } else { SHORTEST_DELAY_MS };
				if ms < shortest {
					return refuse(&format!("shorter than {}", time_text(shortest)));
				}
				if ms > LONGEST_MS {
					return refuse("longer than thirty days");
				}
				match name {
					"delay" => self.delay = Some(ms),
					"max-delay" => self.max_delay = Some(ms),
					_ => self.reset_after = Some(ms),
				}
			}
			_ => return Err(format!("{name}: there is no such parameter; they are {}", PARAMETERS.join(", "))),
		}
		Ok(())
	}

	/// The value given for the parameter `name`, as an operator would write it.
	pub fn value(&self, name: &str) -> Option<String> {
		match name {
			"attempts" => self.attempts.map(Attempts::text),
			"delay" => self.delay.map(time_text),
			"backoff" => self.backoff.map(|factor| format!("{factor}")),
			"max-delay" => self.max_delay.map(time_text),
			"reset-after" => self.reset_after.map(time_text),
			"then" => self.then.map(|then| String::from(then.text())),
			_ => None,
		}
	}

	/// This record with every parameter `newer` gives put over it.
	pub fn with(self, newer: Record) -> Record {
		Record { attempts: newer.attempts.or(self.attempts), delay: newer.delay.or(self.delay), backoff: newer.backoff.or(self.backoff), max_delay: newer.max_delay.or(self.max_delay), reset_after: newer.reset_after.or(self.reset_after), then: newer.then.or(self.then) }
	}

	/// `under` with every parameter this record gives put over it.
	pub fn over(&self, under: Policy) -> Policy {
		Policy { attempts: self.attempts.unwrap_or(under.attempts), delay: self.delay.unwrap_or(under.delay), backoff: self.backoff.unwrap_or(under.backoff), max_delay: self.max_delay.unwrap_or(under.max_delay), reset_after: self.reset_after.unwrap_or(under.reset_after), then: self.then.unwrap_or(under.then) }
	}

	/// The stored text: `name=value` for each parameter given, in the one order.
	pub fn encode(&self) -> String {
		let mut out = String::new();
		for name in PARAMETERS {
			if let Some(value) = self.value(name) {
				if !out.is_empty() {
					out.push(' ');
				}
				out.push_str(name);
				out.push('=');
				out.push_str(&value);
			}
		}
		out
	}

	/// A stored record read back. `None` for one this build did not write: a record half understood is a policy nobody
	/// set, so nothing of it is used.
	pub fn decode(text: &str) -> Option<Record> {
		if text.len() > RECORD_BYTES {
			return None;
		}
		let mut record = Record::default();
		for field in text.split(' ') {
			let (name, value) = field.split_once('=')?;
			if record.value(name).is_some() {
				return None;
			}
			record.set(name, value).ok()?;
		}
		Some(record)
	}
}

/// Whose settings a record is.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Target {
	Services,
	Drivers,
	Service(String),
	Driver(String),
}

impl Target {
	pub fn kind(&self) -> Kind {
		match self {
			Target::Services | Target::Service(_) => Kind::Service,
			Target::Drivers | Target::Driver(_) => Kind::Driver,
		}
	}

	/// Its name, as the wire, the stored key and a listing give it.
	pub fn name(&self) -> String {
		match self {
			Target::Services => String::from("services"),
			Target::Drivers => String::from("drivers"),
			Target::Service(name) => format!("service.{name}"),
			Target::Driver(name) => format!("driver.{name}"),
		}
	}

	/// The target of that name. Whether there is such a service or driver is the caller's question.
	pub fn named(name: &str) -> Option<Target> {
		match name {
			"services" => Some(Target::Services),
			"drivers" => Some(Target::Drivers),
			_ => match name.split_once('.')? {
				("service", name) => Some(Target::Service(String::from(name))),
				("driver", name) => Some(Target::Driver(String::from(name))),
				_ => None,
			},
		}
	}

	/// Where its record is stored.
	pub fn key(&self) -> String {
		format!("{NAMESPACE}{}", self.name())
	}
}

/// The policy in force: the shipped one, the configured default over it, the named override over both.
pub fn effective(kind: Kind, default: Option<Record>, named: Option<Record>) -> Policy {
	named.unwrap_or_default().over(default.unwrap_or_default().over(kind.shipped()))
}

/// What a service's own start allows its policy to say.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ServiceStart {
	/// Its bootstrap can be run again in place.
	pub repeatable: bool,
	/// A crash after it was ready replaces it.
	pub replaced: bool,
}

/// Why `record` cannot be `target`'s, checked before anything is stored. `start` is the named service's.
pub fn refusal(target: &Target, record: &Record, start: Option<ServiceStart>) -> Option<String> {
	if target.kind() == Kind::Driver {
		if record.then == Some(Then::Reboot) {
			return Some(String::from("then reboot: a driver takes stop only - a device that fails is not a reason to restart the machine"));
		}
		if record.attempts == Some(Attempts::Finite(0)) {
			return Some(String::from("attempts 0: a driver's count includes its first bind, so the least is 1 - `devctl` disables a device"));
		}
	}
	if let (Target::Service(name), Some(start)) = (target, start)
		&& !start.repeatable
		&& !start.replaced
	{
		let beyond = PARAMETERS.iter().find(|parameter| **parameter != "then" && record.value(parameter).is_some());
		if let Some(parameter) = beyond {
			return Some(format!("{parameter}: {name} is started once and is not replaced after a crash, so nothing but `then` applies to it"));
		}
	}
	None
}

/// Why the policy a change comes to makes no sense, or `None`.
pub fn conflict(policy: &Policy) -> Option<String> {
	(policy.delay > policy.max_delay).then(|| format!("delay {} is longer than max-delay {}", time_text(policy.delay), time_text(policy.max_delay)))
}

/// A time as an operator writes it: a whole number and a unit.
fn parse_time(text: &str) -> Option<u64> {
	let digits = text.bytes().take_while(u8::is_ascii_digit).count();
	let (number, unit) = text.split_at(digits);
	let scale = match unit {
		"ms" => 1,
		"s" => 1000,
		"min" => 60_000,
		"h" => 3_600_000,
		_ => return None,
	};
	number.parse::<u64>().ok()?.checked_mul(scale)
}

/// A time in the largest unit that says it exactly.
pub fn time_text(ms: u64) -> String {
	match ms {
		ms if ms != 0 && ms % 3_600_000 == 0 => format!("{}h", ms / 3_600_000),
		ms if ms != 0 && ms % 60_000 == 0 => format!("{}min", ms / 60_000),
		ms if ms != 0 && ms % 1000 == 0 => format!("{}s", ms / 1000),
		ms => format!("{ms}ms"),
	}
}

#[cfg(test)]
mod tests;
