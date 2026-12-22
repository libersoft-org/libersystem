//! An operator's stop and start, the retries that fall due around them, and the orderly shutdown.

use super::*;

/// What the shell is answered on its admin channel to `request`.
fn admin(bed: &mut Bed, ticks: u64, request: &str) -> Vec<String> {
	world(|w| w.ask_role("shell", "ADMIN", request.as_bytes()));
	bed.pass_time(ticks);
	answers()
}

fn answers() -> Vec<String> {
	world(|w| w.heard("shell")).into_iter().map(|heard| String::from_utf8(heard.bytes).unwrap()).collect()
}

// DOWN IN ORDER, each once it is confirmed gone, and up again as it was.
#[test]
fn a_service_is_stopped_with_what_needs_it_and_started_again() {
	let mut bed = up();
	// EACH TAKES ITS TIME TO GO: two of them, one after the other.
	world(|w| {
		let pids = ["processor_power_service", "brightness_policy", "power_service"].map(|name| w.pid(name).unwrap());
		pids.into_iter().for_each(|pid| w.k.dies_in(pid, Some(30)));
	});
	world(|w| w.ask_role("shell", "ADMIN", b"power_service"));
	bed.pass_time(5);
	assert_eq!(answers(), Vec::<String>::new());
	assert_eq!((bed.state("power_service") == State::Ready, bed.set.rows[at("power_service")].desired == Desired::Stopped), (true, true));
	bed.pass_time(100);
	let answered = answers();
	assert_eq!(answered.len(), 1);
	let mut lines = answered[0].lines();
	assert_eq!(lines.next(), Some("STOPPED"));
	let order: Vec<&str> = lines.collect();
	assert_eq!(order.last(), Some(&"power_service"));
	assert!(order.contains(&"processor_power_service") && order.contains(&"brightness_policy"), "{order:?}");
	assert!(order.iter().all(|name| bed.is(name, State::Stopped)));
	// NOTHING STARTS IT BUT WHOEVER STOPPED IT, and not before what it needs.
	bed.pass_time(2_000);
	assert_eq!(admin(&mut bed, 5, "+processor_power_service"), ["NOTSTARTED"]);
	assert_eq!(admin(&mut bed, 5, "+power_service"), ["STARTED\npower_service"]);
	assert_eq!(admin(&mut bed, 5, "+processor_power_service"), ["STARTED\nprocessor_power_service"]);
	assert!(bed.is("brightness_policy", State::Stopped));
	assert_eq!(admin(&mut bed, 5, "+power_service"), ["NOTSTARTED"], "one that runs was started");
}

// IT DOES NOT END IN TIME: said once, never as a stop that succeeded, nothing started over it - and it is down when it is.
#[test]
fn a_stop_that_is_not_confirmed_is_incomplete() {
	let mut bed = up();
	world(|w| {
		let pid = w.pid("camera_service").unwrap();
		w.k.dies_in(pid, Some(500));
	});
	world(|w| w.ask_role("shell", "ADMIN", b"camera_service"));
	bed.pass_time(stop::KILL_DRAIN_TICKS - 5);
	assert_eq!((answers(), bed.state("camera_service") == State::Stopping), (vec![], true));
	bed.pass_time(10);
	assert_eq!(answers(), ["INCOMPLETE\n\nstill up: camera_service"]);
	assert_eq!(status_of(&bed, "camera_service").state, "stopping");
	assert_eq!(admin(&mut bed, 5, "+camera_service"), ["NOTSTARTED"]);
	assert_eq!(world(|w| w.instances("camera_service")), 1);
	// CONFIRMED LATE: the state says so, and nobody is answered twice.
	bed.pass_time(400);
	assert!(bed.is("camera_service", State::Stopped));
	assert_eq!(answers(), Vec::<String>::new());
	assert_eq!(admin(&mut bed, 5, "+camera_service"), ["STARTED\ncamera_service"]);
	assert_eq!(world(|w| w.instances("camera_service")), 1);
}

// STOPPED BETWEEN TWO ATTEMPTS, and while it is being started: neither comes up afterwards.
#[test]
fn what_is_on_its_way_up_is_stopped_too() {
	let mut bed = up();
	world(|w| w.crash("camera_service"));
	bed.wait_until(5, "camera_service", State::Waiting);
	assert_eq!(admin(&mut bed, 5, "camera_service"), ["STOPPED\ncamera_service"]);
	bed.pass_time(1_000);
	assert_eq!((times("up camera_service"), bed.state("camera_service") == State::Stopped), (1, true));

	world(|w| {
		w.always("midi_service", Script { report: Report::In(400), dies_in: Some(20), ..Script::default() });
		w.crash("midi_service");
	});
	bed.wait_until(200, "midi_service", State::Starting);
	bed.pass_time(100);
	world(|w| w.ask_role("shell", "ADMIN", b"midi_service"));
	bed.pass_time(5);
	assert_eq!(answers(), Vec::<String>::new());
	bed.pass_time(30);
	assert_eq!(answers(), ["STOPPED\nmidi_service"]);
	bed.pass_time(1_000);
	assert_eq!((times("up midi_service"), world(|w| w.processes("midi_service"))), (1, 0));
	assert_eq!(status_of(&bed, "midi_service").last_failure, "stopped");
	// AN OPERATOR'S OWN START GIVEN UP is answered as one that did not start.
	world(|w| w.ask_role("shell", "ADMIN", b"+midi_service"));
	bed.pass_time(100);
	assert_eq!(answers(), Vec::<String>::new());
	assert_eq!(admin(&mut bed, 50, "midi_service"), ["NOTSTARTED", "STOPPED\nmidi_service"]);
}

// ONE WHOSE INPUTS ARE GONE, or whose clients hold the channels of the instance before, is not started again by anybody.
#[test]
fn a_start_that_would_help_nobody_is_refused() {
	let mut bed = up();
	assert_eq!(admin(&mut bed, 5, "media_storage")[0].lines().next(), Some("STOPPED"));
	assert_eq!(admin(&mut bed, 5, "+media_storage"), ["NOTSTARTED"], "its disk was given to the instance before");
	assert_eq!(admin(&mut bed, 5, "session_service")[0].lines().next(), Some("STOPPED"));
	assert_eq!(admin(&mut bed, 5, "+session_service"), ["NOTSTARTED"], "its clients hold the last one's channels");
	assert_eq!(admin(&mut bed, 5, "+no_such_service"), ["NOTSTARTED"]);
	assert_eq!(admin(&mut bed, 5, "no_such_service"), ["NOTFOUND"]);
}

// ONE THAT FAILED FOR GOOD IS STARTED BY AN OPERATOR WITH ITS COUNT AFRESH.
#[test]
fn an_operator_starts_what_failed_with_its_attempts_back() {
	world(|w| w.always("camera_service", Script::reports(Report::Ends)));
	let mut bed = boot();
	bed.wait_until(10_000, "camera_service", State::Failed);
	bed.pass_time(20);
	assert_eq!(status_of(&bed, "camera_service").spent, 5);
	assert_eq!(admin(&mut bed, 5, "+camera_service"), ["NOTSTARTED"]);
	assert_eq!((status_of(&bed, "camera_service").spent, bed.state("camera_service") == State::Waiting), (0, true));
	world(|w| w.always("camera_service", Script::default()));
	bed.wait_until(200, "camera_service", State::Ready);
}

// ---- the power -----------------------------------------------------------------------

// ORDERLY: whatever is on its way up is given up, what runs goes down dependents first, and the machine last.
#[test]
fn the_machine_goes_down_with_starts_under_way() {
	let mut bed = up();
	world(|w| {
		w.always("camera_service", Script::reports(Report::In(1_000)));
		w.crash("camera_service");
	});
	bed.wait_until(200, "camera_service", State::Starting);
	world(|w| w.crash("midi_service"));
	bed.wait_until(5, "midi_service", State::Waiting);
	let launched = times("launch midi_service");
	world(|w| w.ask_role("shell", "ADMIN", b"!poweroff"));
	bed.wait_for(3_000, |_| !world(|w| w.outside.powered.is_empty()));
	assert_eq!(world(|w| w.outside.powered.clone()), ["off"]);
	assert_eq!((said("supervisor: the orderly power-off begins"), times("launch midi_service"), times("up camera_service")), (1, launched, 1));
	assert_eq!((times("bmc_service shutdown notice"), times("watchdog_service shutdown notice")), (1, 1));
	// EVERY SERVICE THAT RAN IS GONE BUT THE TWO THE MACHINE TAKES WITH IT.
	let left: Vec<&str> = (0..N).map(|idx| roles::text(MANIFEST[idx].name)).filter(|name| world(|w| w.instances(name)) != 0).collect();
	assert_eq!(left, ["console_service", "shell"]);
	// AND THE DRIVERS WERE STOPPED BY THEIR MANAGER before anything ended it.
	assert_eq!(times("device_manager stop"), 1);
	assert!(last("device_manager stop") <= last("off"));
}
