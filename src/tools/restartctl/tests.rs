//! WHAT AN OPERATOR GETS while everything is up, while something is down, and where a launch must not go on.

use super::json::Json;
use super::world::{Answer, World, binding};
use proto::system::{BindingState, Capability, FailureCause};

// The two forms the tool writes a listing in for a program: the shell hands `--json` over as `json`.
const FORMS: [&str; 2] = ["show json", "show json-min"];

fn shown(world: &World, arguments: &str) -> String {
	let (ran, _) = world.launch(arguments);
	assert_eq!(ran.refused, None);
	assert_eq!(ran.complained, "", "{arguments}");
	ran.printed
}

fn json(world: &World, arguments: &str) -> Json {
	Json::read(&shown(world, arguments))
}

// EVERY DEVICE OF THE LARGEST MACHINE, each with what an operator looks for: more than a page of rows from the program that
// has them, through DeviceService and out of the tool in all of its forms.
fn largest() -> World {
	let mut world = World::new();
	world.bindings = (0..super::NODES as u32)
		.map(|at| {
			let mut row = binding(at, super::DRIVERS[at as usize % super::DRIVERS.len()]);
			row.state = [BindingState::Online, BindingState::Backoff, BindingState::Failed][at as usize % 3];
			row.cause = if at % 3 == 0 { FailureCause::None } else { FailureCause::HandshakeTimeout };
			row.spent = at + 1;
			row.due_ms = (at % 3 == 1).then_some(1000 + at as u64);
			row.platform = (at % 5 == 0).then_some(at);
			if at % 7 == 0 {
				(row.policy, row.exemption) = (String::new(), String::from("the system volume is on it"));
			}
			row
		})
		.collect();
	world
}

#[test]
fn every_device_of_the_largest_machine_is_shown() {
	let world = largest();
	let text = shown(&world, "show");
	for form in FORMS {
		let listing = json(&world, form);
		let rows = listing.at("devices").at("rows").list();
		assert_eq!(rows.len(), world.bindings.len(), "{form}");
		for (row, held) in rows.iter().zip(&world.bindings) {
			assert_eq!(row.at("index").number(), held.index as u64);
			assert_eq!(row.at("artifact").text(), held.artifact);
			assert_eq!(row.at("state").text(), held.state.to_text());
			assert_eq!(row.at("policy").text(), held.policy);
			assert_eq!(row.at("exemption").text(), held.exemption);
			assert_eq!(row.at("spent").number(), held.spent as u64);
			assert_eq!(row.at("due-ms"), &held.due_ms.map_or(Json::Null, |due| Json::Number(due.to_string())));
		}
	}
	let mut at = text.lines().skip_while(|line| !line.starts_with("devices, as they run"));
	assert!(at.next().is_some());
	for held in &world.bindings {
		let (row, under) = (at.next().unwrap(), at.next().unwrap());
		let place = held.platform.map_or(format!("0:{}.{}", held.dev, held.func), |number| format!("platform {number}"));
		assert!(row.starts_with(&format!("  device {} ({place}), {}: ", held.index, held.artifact)), "{row}");
		assert!(row.contains(&if held.exemption.is_empty() { format!("spent {} of 3", held.spent) } else { format!("spent {}", held.spent) }), "{row}");
		assert_eq!(row.contains("the next in"), held.due_ms.is_some(), "{row}");
		assert_eq!(row.contains("waiting"), held.state == BindingState::Backoff, "{row}");
		assert_eq!(under.trim(), if held.policy.is_empty() { &held.exemption } else { &held.policy });
	}
	assert_eq!(at.next(), None);
}

#[test]
fn a_list_past_a_page_is_shown_whole() {
	let mut world = largest();
	// A few more than fit the page the reply used to be.
	world.bindings.truncate(4096 / 128 + 1);
	assert_eq!(json(&world, "show json").at("devices").at("rows").list().len(), world.bindings.len());
}

// THE DEVICES AND THE CONFIGURATION, EITHER AND BOTH: what is out of reach says so and nothing else moves out of its place.
#[test]
fn what_is_down_is_said_and_the_rest_is_shown() {
	for (device, config) in [(Answer::Down, Answer::Fresh), (Answer::Fresh, Answer::Down), (Answer::Down, Answer::Down)] {
		let mut world = World { device, config, ..World::new() };
		world.store.insert(String::from("service.restart.service.device_service"), String::from("attempts=2"));
		*world.row("device_service") = super::world::service("device_service", "failed");
		world.row("device_service").spent = 5;
		world.row("device_service").last_failure = String::from("it ended");
		let (ran, seen) = world.launch("show");
		assert_eq!(ran.granted, [(Capability::Device, device == Answer::Fresh), (Capability::Config, config == Answer::Fresh), (Capability::Services, true), (Capability::RestartPolicy, true)]);
		assert_eq!(seen.asked, ["DEVICE", "CONFIG", "SERVICES", "RESTARTPOLICY"]);
		assert_eq!(seen.sealed, usize::from(config == Answer::Fresh));
		assert!(ran.printed.contains("  device_service: failed, spent 5 of 5, last failure: it ended\n"), "{}", ran.printed);
		assert_eq!(ran.printed.contains("devices, as they run: unavailable - DeviceService is down\n"), device == Answer::Down);
		assert_eq!(ran.printed.contains("  device 3 (0:3.0), driver.virtio_net: online, spent 0 of 3\n"), device == Answer::Fresh);
		assert_eq!(ran.printed.contains("defaults and overrides, as stored: unavailable - ConfigService is down\n"), config == Answer::Down);
		assert_eq!(ran.printed.contains("  service.device_service: attempts=2\n"), config == Answer::Fresh);
		let listing = json(&world, "show json");
		assert_eq!(listing.at("services").at("available"), &Json::Is(true));
		for (part, answer) in [("devices", device), ("stored", config)] {
			assert_eq!(listing.at(part).at("available"), &Json::Is(answer == Answer::Fresh));
			assert!(answer == Answer::Fresh || listing.at(part).at("why").text().ends_with("Service is down"));
		}
	}
}

// DEVICESERVICE UP AND WITHOUT A WAY TO THE DEVICES is not a machine without devices, and a machine without any is not a
// service that is down.
#[test]
fn no_devices_and_no_answer_are_told_apart() {
	let mut world = World { catalogue: false, ..World::new() };
	assert!(shown(&world, "show").contains("devices, as they run: unavailable - DeviceService did not say: Closed\n"));
	assert_eq!(json(&world, "show json").at("devices").at("available"), &Json::Is(false));
	world = World { bindings: Vec::new(), ..World::new() };
	let text = shown(&world, "show");
	assert!(text.ends_with("  none\n") && text.contains("\ndevices, as they run - "), "{text}");
	let devices = json(&world, "show json");
	assert_eq!((devices.at("devices").at("available"), devices.at("devices").at("rows").list().len()), (&Json::Is(true), 0));
}

// WHAT A LAUNCH CANNOT DO WITHOUT, and everything about a grant that is not known to be right: nothing is started.
#[test]
fn a_launch_goes_on_only_with_what_it_was_granted() {
	let up = World::new();
	let refused = [
		(World { device: Answer::Denied, ..up.clone() }, "Device: the supervisor denies it"),
		(World { config: Answer::Denied, ..up.clone() }, "Config: the supervisor denies it"),
		(World { device: Answer::Empty, ..up.clone() }, "Device: the supervisor's answer could not be read"),
		(World { config: Answer::Garbled, ..up.clone() }, "Config: the supervisor's answer could not be read"),
		(World { device: Answer::Gone, ..up.clone() }, "Device: the supervisor did not answer"),
		(World { config: Answer::Gone, ..up.clone() }, "Config: the supervisor did not answer"),
		(World { seals: false, ..up.clone() }, "Config: the connection could not be made read-only"),
		(World { services: Answer::Down, ..up.clone() }, "Services: the supervisor has no place for another one"),
		(World { services: Answer::Denied, ..up.clone() }, "Services: the supervisor denies it"),
		(World { policy: Answer::Down, ..up.clone() }, "RestartPolicy: the supervisor has no place for another one"),
		(World { taken: false, ..up.clone() }, "Device: it could not be delivered"),
		(World { taken: false, device: Answer::Down, ..up.clone() }, "Device: its tag could not be delivered"),
	];
	for (world, why) in refused {
		let (ran, _) = world.launch("show");
		assert_eq!(ran.refused.as_deref(), Some(why));
		assert_eq!(ran.printed, "");
	}
}

// AN EDIT IS THE SUPERVISOR'S TO MAKE, with what the operator typed; and the tool writes nothing where it may only read,
// which the configuration of this world would not survive.
#[test]
fn a_change_goes_to_the_supervisor_as_it_was_typed() {
	let world = World { device: Answer::Down, ..World::new() };
	for (typed, asked) in [
		("set --service device_service attempts 3 delay 2s", "set service.device_service attempts=3 delay=2s"),
		("set --driver driver.virtio_net then stop", "set driver.virtio_net then=stop"),
		("set --services backoff 3", "set services backoff=3"),
		("set --drivers max-delay 5s json", "set drivers max-delay=5s"),
		("reset device_service", "reset service.device_service"),
		("reset virtio_net", "reset driver.virtio_net"),
		("reset", "reset "),
	] {
		let (ran, seen) = world.launch(typed);
		assert_eq!(seen.edits, [asked], "{typed}: {}", ran.complained);
		assert!(ran.printed.contains(if typed.ends_with("json") { "\"applied\"" } else { "stored and in force" }), "{typed}: {}", ran.printed);
	}
	for typed in ["set attempts 3", "set --service", "set --service log_service attempts", "set --services", "reset nobody_s", "set --drivers"] {
		let (ran, seen) = world.launch(typed);
		assert_eq!(seen.edits, Vec::<String>::new(), "{typed}");
		assert!(ran.printed.is_empty() && ran.complained.starts_with("restartctl: "), "{typed}: {}", ran.complained);
	}
}

// WHAT IS STORED AND WHAT RUNS, each as it is: a record equal to the default is still a record, one of a driver no device
// has is shown, and one nobody can read is shown as the text it is.
#[test]
fn stored_records_are_shown_as_they_are() {
	let mut world = World::new();
	for (key, text) in [("services", "delay=2s"), ("service.log_service", "attempts=5"), ("driver.xhci", "attempts=3"), ("driver.virtio_net", "attempts=many")] {
		world.store.insert(format!("service.restart.{key}"), String::from(text));
	}
	let text = shown(&world, "show");
	assert!(text.contains("  services: delay=2s - the rest as shipped, "), "{text}");
	assert!(text.contains("  drivers: nothing - the shipped "), "{text}");
	assert!(text.contains("  service.log_service: attempts=5\n  "), "{text}");
	assert!(text.contains("  driver.xhci: attempts=3\n"), "{text}");
	assert!(text.contains("  driver.virtio_net: a record that cannot be read, \"attempts=many\", which nothing uses\n"), "{text}");
	let listing = json(&world, "show json");
	let stored = listing.at("stored");
	assert_eq!(stored.at("defaults").at("services").at("stored").at("delay").text(), "2s");
	assert_eq!(stored.at("defaults").at("drivers").at("stored"), &Json::Null);
	assert_eq!(stored.at("defaults").at("drivers").at("shipped").at("attempts").text(), "3");
	assert_eq!(stored.at("overrides").at("service.log_service").at("attempts").text(), "5");
	assert_eq!(stored.at("overrides").at("driver.xhci").at("attempts").text(), "3");
	assert_eq!(stored.at("overrides").at("driver.virtio_net").at("unreadable").text(), "attempts=many");
	let one = json(&world, "show log_service json");
	assert_eq!(one.at("services").at("rows").list().len(), 1);
	assert!(one.get("devices").is_none());
}
