// WHAT WAS TYPED: the command, and whose settings it names.

use super::*;

pub const USAGE: &str = "usage: restartctl [show [NAME]] [--json]\n       restartctl set --services | --drivers | --service NAME | --driver NAME  PARAMETER VALUE ... [--json]\n       restartctl reset [NAME] [--json]\nparameters: attempts COUNT|unlimited, delay TIME, backoff FACTOR, max-delay TIME, reset-after TIME, then stop|reboot\n";

pub enum Command {
	Show(Option<String>),
	Set(Target, Vec<RestartParameter>),
	Reset(Option<String>),
}

// A name on the command line.
pub enum Whose {
	// It says itself whether it is a service's or a driver's: `service.NAME`, `driver.NAME`.
	Told(Target),
	// It does not, and the supervisor's rows do.
	Bare,
}

pub fn whose(name: &str) -> Whose {
	match Target::named(name) {
		Some(target @ (Target::Service(_) | Target::Driver(_))) => Whose::Told(target),
		_ => Whose::Bare,
	}
}

pub fn parse(arguments: &str) -> Result<(Option<JsonMode>, Command), String> {
	let mut mode: Option<JsonMode> = None;
	let mut words: Vec<&str> = Vec::new();
	for word in arguments.split_ascii_whitespace() {
		// THE SHELL WRITES `--json` AS `json`, wherever it stood. No service, driver, parameter or value is called that.
		match JsonMode::parse(word.strip_prefix("--").unwrap_or(word).as_bytes()) {
			Some(asked) => mode = Some(asked),
			None => words.push(word),
		}
	}
	let command = match words.as_slice() {
		[] | ["show"] => Command::Show(None),
		["show", name] => Command::Show(Some(String::from(*name))),
		["reset"] => Command::Reset(None),
		["reset", name] => Command::Reset(Some(String::from(*name))),
		["set", rest @ ..] => set(rest)?,
		["show" | "reset", ..] => return Err(String::from("one name at a time")),
		[other, ..] => return Err(format!("{other}: there is no such command")),
	};
	Ok((mode, command))
}

fn set(words: &[&str]) -> Result<Command, String> {
	let (target, rest) = match words {
		["--services", rest @ ..] => (Target::Services, rest),
		["--drivers", rest @ ..] => (Target::Drivers, rest),
		["--service", name, rest @ ..] => (Target::Service(bare(name, "service.")), rest),
		["--driver", name, rest @ ..] => (Target::Driver(bare(name, "driver.")), rest),
		// NEVER GUESSED: the two defaults count different things, and an operator who meant the one would have changed the
		// other.
		_ => return Err(String::from("set: whose settings - --services, --drivers, --service NAME or --driver NAME")),
	};
	if rest.is_empty() {
		return Err(String::from("set: no parameter was given"));
	}
	let mut parameters: Vec<RestartParameter> = Vec::new();
	for pair in rest.chunks(2) {
		let [name, value] = pair else { return Err(format!("set: {} has no value", pair[0])) };
		parameters.push(parameter(name, value));
	}
	Ok(Command::Set(target, parameters))
}

// A name after `--service` or `--driver`, which a listing writes with its kind in front.
fn bare(name: &str, kind: &str) -> String {
	String::from(name.strip_prefix(kind).unwrap_or(name))
}
