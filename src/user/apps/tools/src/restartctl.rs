// restartctl - how often a service or a driver is started again: what is stored, what runs, and the change of either.
//
// THE FOUR AUTHORITIES IT HOLDS, and what each is for. The supervisor's status, on a connection of this launch's own, is
// the names and the services as they run; the devices' bindings are the drivers as they run; the configuration, which it
// can only read, is what is stored; and `restart-policy` is the one way to change any of it - the supervisor checks a
// change, stores it and runs under it, and this program writes nothing itself.
//
// THE DEVICES AND THE CONFIGURATION MAY BE MISSING, because the services behind them may be what is down. Each comes as
// its tag with no connection then, and that part of the listing says so. The rest is shown all the same: an operator runs
// this to see what has failed.

#![no_std]
#![no_main]

extern crate alloc;

#[path = "restartctl/command.rs"]
mod command;
#[path = "restartctl/report.rs"]
mod report;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use command::{Command, Whose};
use config_client::ConfigClient;
use device_client::DeviceClient;
use observability_client::{RestartPolicyClient, SupervisorClient};
use proto::codec::JsonMode;
use proto::system::{BindingRecord, Error, LaunchContext, RestartChange, RestartParameter, SupervisorStat};
use report::{Listing, Stored};
use rt::*;
use service_logic::restart_policy::Target;

// What the four grants came to: 0 for the two that may be missing.
struct Grants {
	devices: u64,
	config: u64,
	status: u64,
	policy: u64,
}

fn complain(text: &str) {
	eprint(b"restartctl: ");
	eprint(text.as_bytes());
	eprint(b"\n");
}

#[unsafe(no_mangle)]
pub extern "C" fn __user_main(bootstrap: u64) -> ! {
	let mut buf: [u8; 256] = [0u8; 256];
	// 1. adopt the forwarded stdout console, and take the argument string.
	inherit_stdout(bootstrap);
	let context: LaunchContext = match recv_launch_bytes(bootstrap).as_deref().and_then(LaunchContext::decode) {
		Some(context) => context,
		None => exit(),
	};
	// 2. the four grants, in the order they are sent in. A TAG WITH NO CONNECTION IS STILL ITS MESSAGE, and is taken as one:
	//    the next grant is the next message either way.
	let grants = Grants { devices: recv_tagged(bootstrap, &mut buf, b"DEVICE").unwrap_or(0), config: recv_tagged(bootstrap, &mut buf, b"CONFIG").unwrap_or(0), status: recv_tagged(bootstrap, &mut buf, b"SERVICES").unwrap_or_else(|| exit()), policy: recv_tagged(bootstrap, &mut buf, b"RESTARTPOLICY").unwrap_or_else(|| exit()) };
	match command::parse(&context.arguments) {
		Ok((mode, command)) => run(&grants, mode, command),
		Err(why) => {
			complain(&why);
			eprint(command::USAGE.as_bytes());
		}
	}
	exit();
}

fn run(grants: &Grants, mode: Option<JsonMode>, command: Command) {
	match command {
		Command::Show(name) => show(grants, mode, name.as_deref()),
		Command::Set(target, parameters) => changed(mode, RestartPolicyClient::new(grants.policy).set(&target.name(), &parameters)),
		Command::Reset(None) => changed(mode, RestartPolicyClient::new(grants.policy).reset("")),
		Command::Reset(Some(name)) => match whose(grants, &name) {
			Ok(target) => changed(mode, RestartPolicyClient::new(grants.policy).reset(&target.name())),
			Err(why) => complain(&why),
		},
	}
}

// Every service and driver there is, from the supervisor: the one that starts them all.
fn status(grants: &Grants) -> Result<Vec<SupervisorStat>, String> {
	match SupervisorClient::new(grants.status).status() {
		Some(Ok(rows)) => Ok(rows),
		Some(Err(error)) => Err(format!("the supervisor did not say: {error:?}")),
		None => Err(String::from("the supervisor's answer could not be read")),
	}
}

fn whose(grants: &Grants, name: &str) -> Result<Target, String> {
	match command::whose(name) {
		Whose::Told(target) => Ok(target),
		Whose::Bare => report::named(&status(grants)?, name).ok_or_else(|| format!("{name}: there is no such service or driver")),
	}
}

// ONE RECORD AT A TIME, because the whole tree does not fit a reply. A record that is not there is one that was never set;
// anything else short of an answer leaves the set incomplete, and part of one shown as all of it would be a claim about
// what is not stored.
fn stored(grants: &Grants, targets: &[Target]) -> Result<Vec<(Target, String)>, String> {
	if grants.config == 0 {
		return Err(String::from("ConfigService is down"));
	}
	let mut client = ConfigClient::new(grants.config);
	let mut out: Vec<(Target, String)> = Vec::new();
	for target in targets {
		match client.get(&target.key()) {
			Some(Ok(text)) => out.push((target.clone(), text)),
			Some(Err(Error::NotFound)) => {}
			Some(Err(error)) => return Err(format!("{} could not be read: {error:?}", target.name())),
			None => return Err(format!("{} could not be read", target.name())),
		}
	}
	Ok(out)
}

fn bindings(grants: &Grants) -> Result<Vec<BindingRecord>, String> {
	if grants.devices == 0 {
		return Err(String::from("DeviceService is down"));
	}
	match DeviceClient::new(grants.devices).bindings() {
		Some(Ok(rows)) => Ok(rows),
		Some(Err(error)) => Err(format!("DeviceService did not say: {error:?}")),
		None => Err(String::from("DeviceService's answer could not be read")),
	}
}

fn show(grants: &Grants, mode: Option<JsonMode>, name: Option<&str>) {
	let services = status(grants);
	let only: Option<Target> = match (name, &services) {
		(None, _) => None,
		(Some(name), rows) => match (command::whose(name), rows) {
			(Whose::Told(target), _) => Some(target),
			(Whose::Bare, Ok(rows)) => match report::named(rows, name) {
				Some(target) => Some(target),
				None => return complain(&format!("{name}: there is no such service or driver")),
			},
			(Whose::Bare, Err(why)) => return complain(why),
		},
	};
	// THE NAMES COME FROM THE SUPERVISOR'S ROWS, so without them nobody knows whose records there are to read.
	let records = match &services {
		Ok(rows) => stored(grants, &report::targets(rows, only.as_ref())),
		Err(why) => Err(why.clone()),
	};
	let listing = Listing { stored: records.map(Stored::of), services, devices: bindings(grants), only };
	match mode {
		Some(mode) => {
			print(mode.render(listing.json()).as_bytes());
			print(b"\n");
		}
		None => print(listing.text().as_bytes()),
	}
}

// WHAT CAME OF A CHANGE, record by record: nothing here calls a change done that is not both stored and in force.
fn changed(mode: Option<JsonMode>, answer: Option<Result<Vec<RestartChange>, Error>>) {
	let changes = match answer {
		Some(Ok(changes)) => changes,
		// THE REQUEST ITSELF WAS NOT TAKEN, or its answer was lost on the way.
		Some(Err(Error::Again)) => return complain("nothing was changed - the supervisor takes no change now; ask again"),
		Some(Err(Error::CommitUncertain)) | None => return complain("the supervisor's answer was lost, so what was changed is not known - `restartctl show` says what is stored"),
		Some(Err(error)) => return complain(&format!("the supervisor refused it: {error:?}")),
	};
	match mode {
		Some(mode) => {
			print(mode.render(report::changes_json(&changes)).as_bytes());
			print(b"\n");
		}
		None => print(report::changes_text(&changes).as_bytes()),
	}
}

// The parameters as the interface takes them.
fn parameter(name: &str, value: &str) -> RestartParameter {
	RestartParameter { name: String::from(name), value: String::from(value) }
}
