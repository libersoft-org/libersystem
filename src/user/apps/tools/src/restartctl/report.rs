// WHAT IS SHOWN: the stored settings, the services as they run and the devices as they run, each for itself.
//
// THE THREE ARE NEVER MIXED. What runs may not be what is stored - DeviceManager may still have an older set, a
// replacement of ConfigService may still be being read - and a reader who was given one for the other would look for the
// fault in the wrong place. So a part nobody could answer for says that, and is not filled in from another.

use super::*;
use proto::codec::json_escape;
use proto::system::{BindingState, FailureCause, RestartOutcome};
use service_logic::restart_policy::{Kind, PARAMETERS, Record};

// The rows of the status that are nothing an operator sets anything for: the supervisor's own probe, and the last sleep.
const NOT_MANAGED: [&str; 2] = ["watchdog_probe", "sleep"];
const DRIVER_PREFIX: &str = "driver.";

// Whose settings a row of the status is about.
fn target_of(row: &SupervisorStat) -> Option<Target> {
	if NOT_MANAGED.contains(&row.name.as_str()) {
		return None;
	}
	Some(match row.name.strip_prefix(DRIVER_PREFIX) {
		Some(driver) => Target::Driver(String::from(driver)),
		None => Target::Service(row.name.clone()),
	})
}

// The service or the driver of that name.
pub fn named(rows: &[SupervisorStat], name: &str) -> Option<Target> {
	rows.iter().filter_map(target_of).find(|target| matches!(target, Target::Service(held) | Target::Driver(held) if held == name))
}

// WHOSE RECORDS TO READ: both defaults and everything there is, or what one name is under.
pub fn targets(rows: &[SupervisorStat], only: Option<&Target>) -> Vec<Target> {
	match only {
		Some(target) if target.kind() == Kind::Service => alloc::vec![Target::Services, target.clone()],
		Some(target) => alloc::vec![Target::Drivers, target.clone()],
		None => [Target::Services, Target::Drivers].into_iter().chain(rows.iter().filter_map(target_of)).collect(),
	}
}

// What is stored: a record each, in the text it is stored as.
pub struct Stored(Vec<(Target, String)>);

impl Stored {
	pub fn of(records: Vec<(Target, String)>) -> Stored {
		Stored(records)
	}

	fn of_target(&self, target: &Target) -> Option<&str> {
		self.0.iter().find(|(held, _)| held == target).map(|(_, text)| text.as_str())
	}

	fn overrides(&self) -> impl Iterator<Item = &(Target, String)> {
		self.0.iter().filter(|(target, _)| matches!(target, Target::Service(_) | Target::Driver(_)))
	}
}

pub struct Listing {
	pub stored: Result<Stored, String>,
	pub services: Result<Vec<SupervisorStat>, String>,
	pub devices: Result<Vec<BindingRecord>, String>,
	// What one name was asked about.
	pub only: Option<Target>,
}

impl Listing {
	fn shows(&self, kind: Kind) -> bool {
		self.only.as_ref().is_none_or(|target| target.kind() == kind)
	}

	fn services<'a>(&'a self, rows: &'a [SupervisorStat]) -> impl Iterator<Item = &'a SupervisorStat> {
		rows.iter().filter(|row| match target_of(row) {
			Some(target @ Target::Service(_)) => self.only.as_ref().is_none_or(|only| *only == target),
			_ => false,
		})
	}

	fn devices<'a>(&'a self, rows: &'a [BindingRecord]) -> impl Iterator<Item = &'a BindingRecord> {
		rows.iter().filter(|row| match &self.only {
			Some(Target::Driver(name)) => row.artifact.strip_prefix(DRIVER_PREFIX).unwrap_or(&row.artifact) == name,
			Some(_) => false,
			None => true,
		})
	}

	// ---- for a person --------------------------------------------------------------

	pub fn text(&self) -> String {
		let mut out = String::new();
		match &self.stored {
			Ok(stored) => {
				out.push_str("defaults, as stored:\n");
				for (kind, target) in [(Kind::Service, Target::Services), (Kind::Driver, Target::Drivers)] {
					if !self.shows(kind) {
						continue;
					}
					let shipped = kind.shipped().text();
					out.push_str(&match stored.of_target(&target) {
						None => format!("  {}: nothing - the shipped {shipped} hold\n", target.name()),
						Some(text) => format!("  {}: {} - the rest as shipped, {shipped}\n", target.name(), stored_text(text)),
					});
				}
				out.push_str("overrides, as stored:\n");
				let mut any = false;
				for (target, text) in stored.overrides() {
					any = true;
					out.push_str(&format!("  {}: {}\n", target.name(), stored_text(text)));
				}
				if !any {
					out.push_str("  none\n");
				}
			}
			Err(why) => out.push_str(&format!("defaults and overrides, as stored: unavailable - {why}\n")),
		}
		if self.shows(Kind::Service) {
			match &self.services {
				Ok(rows) => {
					out.push_str(&format!("services, as they run - attempts are {}:\n", Kind::Service.unit()));
					for row in self.services(rows) {
						out.push_str(&service_text(row));
					}
				}
				Err(why) => out.push_str(&format!("services, as they run: unavailable - {why}\n")),
			}
		}
		if self.shows(Kind::Driver) {
			match &self.devices {
				Ok(rows) => {
					out.push_str(&format!("devices, as they run - attempts are {}:\n", Kind::Driver.unit()));
					let mut any = false;
					for row in self.devices(rows) {
						any = true;
						out.push_str(&device_text(row));
					}
					if !any {
						out.push_str(if self.only.is_some() { "  none bound to this driver\n" } else { "  none\n" });
					}
				}
				Err(why) => out.push_str(&format!("devices, as they run: unavailable - {why}\n")),
			}
		}
		out
	}

	// ---- for a machine -------------------------------------------------------------

	// THE SAME, and a row whole: what the supervisor and DeviceManager said, in the form every other tool prints it.
	pub fn json(&self) -> String {
		let mut out = String::from("{\"stored\":");
		match &self.stored {
			Ok(stored) => {
				out.push_str("{\"available\":true,\"defaults\":{");
				let mut first = true;
				for (kind, target) in [(Kind::Service, Target::Services), (Kind::Driver, Target::Drivers)] {
					if !self.shows(kind) {
						continue;
					}
					separate(&mut first, &mut out);
					json_escape(&target.name(), &mut out);
					out.push_str(":{\"stored\":");
					match stored.of_target(&target) {
						Some(text) => record_json(text, &mut out),
						None => out.push_str("null"),
					}
					out.push_str(",\"shipped\":");
					record_json(&kind.shipped().text(), &mut out);
					out.push('}');
				}
				out.push_str("},\"overrides\":{");
				let mut first = true;
				for (target, text) in stored.overrides() {
					separate(&mut first, &mut out);
					json_escape(&target.name(), &mut out);
					out.push(':');
					record_json(text, &mut out);
				}
				out.push_str("}}");
			}
			Err(why) => unavailable_json(why, &mut out),
		}
		if self.shows(Kind::Service) {
			out.push_str(",\"services\":");
			match &self.services {
				Ok(rows) => live_json(Kind::Service, self.services(rows).map(SupervisorStat::to_json), &mut out),
				Err(why) => unavailable_json(why, &mut out),
			}
		}
		if self.shows(Kind::Driver) {
			out.push_str(",\"devices\":");
			match &self.devices {
				Ok(rows) => live_json(Kind::Driver, self.devices(rows).map(BindingRecord::to_json), &mut out),
				Err(why) => unavailable_json(why, &mut out),
			}
		}
		out.push('}');
		out
	}
}

fn separate(first: &mut bool, out: &mut String) {
	if !core::mem::take(first) {
		out.push(',');
	}
}

fn unavailable_json(why: &str, out: &mut String) {
	out.push_str("{\"available\":false,\"why\":");
	json_escape(why, out);
	out.push('}');
}

fn live_json(kind: Kind, rows: impl Iterator<Item = String>, out: &mut String) {
	out.push_str("{\"available\":true,\"attempts-are\":");
	json_escape(kind.unit(), out);
	out.push_str(",\"rows\":[");
	let mut first = true;
	for row in rows {
		separate(&mut first, out);
		out.push_str(&row);
	}
	out.push_str("]}");
}

// A stored record: each parameter that was given, or the text itself where this program does not understand it.
fn record_json(text: &str, out: &mut String) {
	let Some(record) = Record::decode(text) else {
		out.push_str("{\"unreadable\":");
		json_escape(text, out);
		out.push('}');
		return;
	};
	out.push('{');
	let mut first = true;
	for name in PARAMETERS {
		if let Some(value) = record.value(name) {
			separate(&mut first, out);
			json_escape(name, out);
			out.push(':');
			json_escape(&value, out);
		}
	}
	out.push('}');
}

fn stored_text(text: &str) -> String {
	match Record::decode(text) {
		Some(record) => record.encode(),
		None => format!("a record that cannot be read, \"{text}\", which nothing uses"),
	}
}

// How much of the limit in force is spent, and when the next one is due.
fn spent_text(policy: &str, spent: u32, due_ms: Option<u64>) -> String {
	let limit = Record::decode(policy).and_then(|record| record.value("attempts"));
	let mut out = match limit {
		Some(limit) if limit != "unlimited" => format!(", spent {spent} of {limit}"),
		_ => format!(", spent {spent}"),
	};
	if let Some(due) = due_ms {
		out.push_str(&format!(", the next in {due} ms"));
	}
	out
}

fn service_text(row: &SupervisorStat) -> String {
	let mut out = format!("  {}: {}{}", row.name, row.state, spent_text(&row.policy, row.spent, row.due_ms));
	if !row.last_failure.is_empty() {
		out.push_str(&format!(", last failure: {}", row.last_failure));
	}
	out.push_str(&format!("\n    {}\n", row.policy));
	out
}

fn device_text(row: &BindingRecord) -> String {
	let place = match row.platform {
		Some(number) => format!("platform {number}"),
		None => format!("{}:{}.{}", row.bus, row.dev, row.func),
	};
	let driver = if row.artifact.is_empty() { "no driver" } else { row.artifact.as_str() };
	let mut out = format!("  device {} ({place}), {driver}: {}{}", row.index, state_text(row.state), spent_text(&row.policy, row.spent, row.due_ms));
	if row.cause != FailureCause::None {
		out.push_str(&format!(", last failure: {}", row.cause.to_text()));
	}
	out.push_str("\n    ");
	// ONE OF THE TWO: a device no stored policy applies to says why.
	out.push_str(if row.policy.is_empty() { &row.exemption } else { &row.policy });
	out.push('\n');
	out
}

fn state_text(state: BindingState) -> String {
	// THE SAME WORD FOR A SERVICE AND A DEVICE that failed and is waited for: what the listing is read for.
	if state == BindingState::Backoff { String::from("waiting") } else { state.to_text() }
}

// ---- a change ----------------------------------------------------------------------

fn outcome_text(outcome: RestartOutcome) -> &'static str {
	match outcome {
		RestartOutcome::Applied => "stored and in force",
		RestartOutcome::Pending => "stored, application pending",
		RestartOutcome::Uncertain => "whether it was stored is not known",
		RestartOutcome::Again => "not stored, ask again",
		RestartOutcome::Refused => "refused, nothing was stored",
	}
}

pub fn changes_text(changes: &[RestartChange]) -> String {
	let mut out = String::new();
	for change in changes {
		out.push_str(&format!("{}: {}", change.target, outcome_text(change.outcome)));
		if !change.why.is_empty() {
			out.push_str(&format!(" - {}", change.why));
		}
		out.push('\n');
	}
	out
}

pub fn changes_json(changes: &[RestartChange]) -> String {
	// WHETHER ALL OF IT IS DONE, said once for a reader that looks at nothing else: stored and in force, every record.
	let done = changes.iter().all(|change| change.outcome == RestartOutcome::Applied);
	let mut out = format!("{{\"applied\":{done},\"changes\":[");
	let mut first = true;
	for change in changes {
		separate(&mut first, &mut out);
		out.push_str(&change.to_json());
	}
	out.push_str("]}");
	out
}
