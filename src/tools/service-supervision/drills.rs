//! The drills of a test boot, which break the system on purpose while its loop turns.

use super::*;

#[test]
fn the_drills_report_what_they_proved_in_order() {
	let mut bed = booted(WINDOW, false, true);
	bed.drills();
	bed.pass_time(5);
	let of = |prefix: &str| world(|w| w.outside.reports.iter().filter(|report| report.starts_with(prefix)).cloned().collect::<Vec<_>>());
	assert_eq!(of("WatchdogProbe"), ["WatchdogProbe: online", "WatchdogProbe: restarted", "WatchdogProbe: recovered", "WatchdogProbe: config client survived"]);
	assert_eq!(of("ConfigService"), ["ConfigService: restarted", "ConfigService: new epoch"]);
	let all = world(|w| w.outside.reports.clone());
	let place = |report: &str| all.iter().position(|said| said == report).unwrap_or_else(|| panic!("no '{report}' in {all:#?}"));
	assert!(place("WatchdogProbe: recovered") < place("ConfigService: restarted"));
	assert!(place("WatchdogProbe: config client survived") < place("DeviceManager: stopped"));
	assert!(place("DeviceManager: stopped") < place("ServiceManager: shutdown order ok"));
	// ONE MISSED HEARTBEAT, ONE TRIP; and its two restarts counted as what they are.
	let probe = status_of(&bed, "watchdog_probe");
	assert_eq!((probe.state.as_str(), probe.watchdog_trips, probe.restarts), ("running", 1, 2));
	assert_eq!(probe.last_failure, "");
	assert!(bed.is("device_manager", State::Stopped));
}

// THE CANARY'S REPLACEMENT SAYS NOTHING: no recovery is reported, and a service whose retry falls due meanwhile is started in
// its time.
#[test]
fn a_recovery_that_did_not_happen_is_not_reported() {
	world(|w| {
		w.once("watchdog_probe", Script::default());
		w.always("watchdog_probe", Script::reports(Report::Never));
		w.store.insert(Target::Services.key(), "attempts=1".into());
	});
	let mut bed = booted(WINDOW, false, true);
	world(|w| w.once("camera_service", Script { lives: Some(200), ..Script::default() }));
	bed.drills();
	bed.pass_time(5);
	let reports = world(|w| w.outside.reports.clone());
	assert!(reports.iter().any(|report| report == "WatchdogProbe: online"));
	assert!(!reports.iter().any(|report| report == "WatchdogProbe: restarted" || report == "WatchdogProbe: recovered"), "{reports:#?}");
	assert!(bed.is("camera_service", State::Ready));
	assert!(last("launch camera_service") - last("crash camera_service") <= 102);
	let probe = status_of(&bed, "watchdog_probe");
	assert_eq!((probe.state.as_str(), probe.spent, probe.watchdog_trips), ("failed", 1, 0));
}
