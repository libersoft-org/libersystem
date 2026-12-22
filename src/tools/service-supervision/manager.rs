//! DeviceManager, which owns a subtree, and the canary, which owns nothing.

use super::*;

fn drivers() -> usize {
	world(|w| w.processes("a driver"))
}

// NO DOMAIN, NO DEVICEMANAGER: in the supervisor's own its drivers would outlive it.
#[test]
fn without_a_domain_the_manager_is_not_started() {
	world(|w| w.k.no_domains = 2);
	let mut bed = boot();
	bed.wait_until(50, "device_manager", State::Waiting);
	assert_eq!(world(|w| w.processes("device_manager")), 0);
	assert_eq!((drivers(), said("no Domain could be made for it and its drivers")), (0, 1));
	bed.wait_for(1_000, |bed| bed.announced);
	assert_eq!(times("up device_manager"), 1);
}

// IT SAYS HALF OF WHAT IT OWES, WITH DRIVERS ALREADY RUNNING: they go with it, and the next one is started in a Domain of
// its own.
#[test]
fn a_manager_that_does_not_finish_takes_its_drivers_with_it() {
	world(|w| w.once("device_manager", Script::asked("disks", How::Never)));
	let mut bed = boot();
	bed.wait_for(50, |_| drivers() == 1);
	assert!(bed.is("device_manager", State::Starting));
	assert_eq!(bed.kept.end_of(b"device_manager", CAP_SERVE), 0);
	bed.wait_until(1_600, "device_manager", State::Waiting);
	assert_eq!((drivers(), world(|w| w.processes("device_manager"))), (0, 0));
	assert_eq!(said("device_manager its driver subtree was killed with it"), 1);
	bed.wait_for(1_000, |bed| bed.announced);
	assert_eq!(drivers(), 1);
}

// THE SUBTREE CANNOT BE KILLED: nothing is started over it, for as long as that lasts.
#[test]
fn no_manager_is_started_over_a_subtree_that_was_not_killed() {
	world(|w| {
		w.once("device_manager", Script::asked("disks", How::Never));
		w.k.no_domain_kills = 5;
	});
	let mut bed = boot();
	bed.wait_until(1_600, "device_manager", State::Waiting);
	assert_eq!(said("its driver subtree could not be killed"), 1);
	bed.pass_time(350);
	assert_eq!((drivers(), times("up device_manager")), (1, 1), "a second manager was started beside the first one's drivers");
	bed.wait_for(1_100, |bed| bed.announced);
	assert_eq!((drivers(), times("up device_manager"), said("its driver subtree was killed with it")), (1, 2, 1));
}

// GIVEN UP WITH ITS DRIVERS RUNNING because what it needs went: ended whole, counted for nothing, and not made again.
#[test]
fn a_manager_given_up_leaves_no_driver() {
	world(|w| w.once("device_manager", Script::asked("disks", How::Never)));
	let mut bed = boot();
	bed.wait_for(50, |_| drivers() == 1);
	world(|w| w.crash("log_service"));
	bed.wait_until(20, "device_manager", State::Absent);
	assert_eq!((drivers(), world(|w| w.processes("device_manager"))), (0, 0));
	assert_eq!(bed.set.rows[at("device_manager")].streak.spent(&bed.policy_of(at("device_manager")), clock()), 0);
	bed.pass_time(5_000);
	assert_eq!(times("up device_manager"), 1);
	assert_eq!(said("device_manager: FAILED to start"), 0);
}

// ---- the canary ---------------------------------------------------------------------

#[test]
fn a_silent_canary_is_tried_again_and_restarts_nothing() {
	world(|w| {
		w.once("watchdog_probe", Script::reports(Report::Never));
		w.once("watchdog_probe", Script::reports(Report::Says(b"WatchdogProbe: recovered")));
	});
	let mut bed = boot();
	bed.wait_until(2_000, "watchdog_probe", State::Waiting);
	let row = status_of(&bed, "watchdog_probe");
	assert_eq!((row.state.as_str(), row.desired.as_str(), row.restarts, row.spent), ("waiting", "", 0, 0));
	assert!(row.due_ms.is_some_and(|due| due > 0 && due <= 1_000));
	// A REPORT THAT IS NOT ITS START'S is not one.
	bed.wait_for(500, |bed| status_of(bed, "watchdog_probe").spent == 1 && bed.is("watchdog_probe", State::Waiting));
	bed.wait_until(500, "watchdog_probe", State::Ready);
	let row = status_of(&bed, "watchdog_probe");
	assert_eq!((row.state.as_str(), row.restarts, row.spent, row.watchdog_trips), ("running", 0, 2, 0));
}

// IT PROVES THE MACHINERY AND NOTHING ABOUT THE SYSTEM: under a default that restarts the machine it does not.
#[test]
fn a_canary_that_stays_down_never_restarts_the_machine() {
	world(|w| {
		w.store.insert(Target::Services.key(), "attempts=2 delay=100ms max-delay=1s then=reboot".into());
		w.always("watchdog_probe", Script::reports(Report::Ends));
	});
	let mut bed = boot();
	bed.wait_until(5_000, "watchdog_probe", State::Failed);
	assert_eq!(bed.policy_of(PROBE).then, Then::Reboot);
	bed.pass_time(5_000);
	assert_eq!(world(|w| w.outside.powered.clone()), Vec::<&str>::new());
	assert_eq!(status_of(&bed, "watchdog_probe").desired, "");
	assert_eq!(said("supervisor: watchdog_probe escalated"), 1);
}
