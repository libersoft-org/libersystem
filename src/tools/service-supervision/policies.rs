//! The restart settings: what is stored and what runs, whoever the owner's and the device manager's answers come from and
//! whenever they do.

use super::*;
use proto::system::{RestartChange, RestartOutcome, RestartParameter, restart_policy};
use service_logic::restart_policy::Attempts;

const UNHEALTHY: &str = "service.restart.unhealthy";

fn door(bed: &mut Bed) -> u64 {
	world(|w| w.resolve("permission_manager", CAP_RESTART_POLICY));
	bed.pass_time(2);
	world(|w| w.heard("permission_manager"))[0].handles[0]
}

fn parameters(text: &str) -> Vec<RestartParameter> {
	text.split_whitespace().map(|word| word.split_once('=').unwrap()).map(|(name, value)| RestartParameter { name: String::from(name), value: String::from(value) }).collect()
}

/// `restartctl set TARGET ...`, or `reset` where nothing is given.
fn edit(on: u64, target: &str, given: Option<&str>) {
	let (bytes, _) = io::request_of(|script| match given {
		Some(given) => restart_policy::Client::new(script).set(target, &parameters(given)),
		None => restart_policy::Client::new(script).reset(target),
	});
	world(|w| w.ask("permission_manager", on, &bytes));
}

/// What the operator has been told: for each answer, its targets with what came of them.
fn told() -> Vec<Vec<(String, RestartOutcome)>> {
	let answers = world(|w| w.heard("permission_manager"));
	answers.into_iter().map(|heard| changes(heard.bytes).into_iter().map(|change| (change.target, change.outcome)).collect()).collect()
}

fn changes(bytes: Vec<u8>) -> Vec<RestartChange> {
	io::answer_of(bytes, Vec::new(), |script| restart_policy::Client::new(script).reset("")).unwrap().unwrap()
}

fn one(target: &str, outcome: RestartOutcome) -> Vec<Vec<(String, RestartOutcome)>> {
	vec![vec![(String::from(target), outcome)]]
}

fn stored(key: &str) -> Option<String> {
	world(|w| w.store.get(key).cloned())
}

/// How often the store was asked to write `key`, whatever the value.
fn writes(key: &str) -> usize {
	let (set, removed) = (format!("set {key} = "), format!("remove {key}"));
	world(|w| w.trace.iter().filter(|(_, said)| said.starts_with(&set) || *said == removed).count())
}

fn attempts(bed: &Bed, name: &str) -> Attempts {
	bed.policy_of(at(name)).attempts
}

/// The revisions the device manager was sent, taken or not.
fn sent() -> Vec<u64> {
	world(|w| w.trace.iter().filter_map(|(_, said)| said.strip_prefix("driver settings ")?.parse().ok()).collect())
}

/// The attempts of driver `name`, or of the default, as the device manager was last told.
fn told_drivers(name: Option<&str>) -> Attempts {
	world(|w| {
		let settings = w.of("device_manager").settings.last().expect("the device manager was told nothing");
		name.and_then(|name| settings.named.iter().find(|(named, _)| named == name)).map_or(settings.default, |(_, policy)| *policy).attempts
	})
}

// ---- edits ----------------------------------------------------------------------------

// STORED, IN FORCE AT ONCE, AND GONE AGAIN; what is refused is not written, and a reset without a name leaves the named.
#[test]
fn an_edit_is_stored_once_and_runs_at_once() {
	let mut bed = up();
	let on = door(&mut bed);
	edit(on, "service.camera_service", Some("attempts=2 delay=300ms"));
	bed.pass_time(2);
	assert_eq!((told(), attempts(&bed, "camera_service")), (one("service.camera_service", RestartOutcome::Applied), Attempts::Finite(2)));
	assert_eq!((writes("service.restart.service.camera_service"), stored("service.restart.service.camera_service")), (1, Some("attempts=2 delay=300ms".into())));
	// THE SCHEDULE OF A WAIT ALREADY GOING IS THE NEW ONE'S, measured from the failure.
	world(|w| w.crash("camera_service"));
	bed.wait_until(5, "camera_service", State::Waiting);
	edit(on, "service.camera_service", Some("delay=50ms"));
	bed.wait_until(10, "camera_service", State::Ready);
	assert!(all("launch camera_service")[1] - last("crash camera_service") <= 6);
	assert_eq!(told(), one("service.camera_service", RestartOutcome::Applied));
	assert_eq!(stored("service.restart.service.camera_service").as_deref(), Some("attempts=2 delay=50ms"));
	edit(on, "services", Some("attempts=7"));
	bed.pass_time(2);
	assert_eq!((told(), attempts(&bed, "midi_service"), attempts(&bed, "camera_service")), (one("services", RestartOutcome::Applied), Attempts::Finite(7), Attempts::Finite(2)));
	// THE PROBE'S IS THE SERVICES' DEFAULT.
	assert_eq!(bed.policy_of(PROBE).attempts, Attempts::Finite(7));
	for (target, given) in [
		("service.nobody", "attempts=1"),
		("somebody", "attempts=1"),
		("service.camera_service", "attempts=many"),
		("service.camera_service", "attempts=1 attempts=2"),
		("driver.nobody", "attempts=1"),
		("driver.nvme", "then=reboot"),
	] {
		edit(on, target, Some(given));
		bed.pass_time(2);
		assert_eq!(told(), one(target, RestartOutcome::Refused), "{target} {given}");
	}
	assert_eq!((writes("service.restart.service.camera_service"), writes("service.restart.driver.nvme")), (2, 0));
	edit(on, "", None);
	bed.pass_time(2);
	assert_eq!(told(), [vec![(String::from("services"), RestartOutcome::Applied), (String::from("drivers"), RestartOutcome::Applied)]]);
	assert_eq!((attempts(&bed, "midi_service"), attempts(&bed, "camera_service")), (Attempts::Finite(5), Attempts::Finite(2)));
	edit(on, "service.camera_service", None);
	bed.pass_time(2);
	assert_eq!((told(), attempts(&bed, "camera_service"), stored("service.restart.service.camera_service")), (one("service.camera_service", RestartOutcome::Applied), Attempts::Finite(5), None));
}

// A LIMIT BROUGHT DOWN TO WHAT HAS BEEN SPENT ends the run there and then: its `then` once, and no launch more. And a
// lowered default does the same to the probe.
#[test]
fn a_lowered_limit_ends_a_wait() {
	let mut bed = up();
	let on = door(&mut bed);
	edit(on, "service.camera_service", Some("delay=10s max-delay=10s"));
	bed.pass_time(2);
	world(|w| {
		w.always("camera_service", Script::reports(Report::Ends));
		w.crash("camera_service");
	});
	bed.wait_until(1_100, "camera_service", State::Starting);
	bed.wait_until(20, "camera_service", State::Waiting);
	let launched = times("launch camera_service");
	assert_eq!(status_of(&bed, "camera_service").spent, 1);
	edit(on, "service.camera_service", Some("attempts=1"));
	bed.pass_time(5);
	assert!(bed.is("camera_service", State::Failed));
	bed.pass_time(3_000);
	assert_eq!((times("launch camera_service"), said("supervisor: camera_service escalated")), (launched, 1));

	world(|w| {
		w.always("watchdog_probe", Script::reports(Report::Ends));
		w.crash("watchdog_probe");
	});
	bed.wait_for(400, |bed| bed.is("watchdog_probe", State::Waiting) && status_of(bed, "watchdog_probe").spent == 1);
	let probes = world(|w| w.processes("watchdog_probe"));
	edit(on, "services", Some("attempts=1 then=reboot"));
	bed.pass_time(500);
	assert_eq!((bed.state("watchdog_probe") == State::Failed, world(|w| w.processes("watchdog_probe")), world(|w| w.outside.powered.len())), (true, probes, 0));
	assert_eq!(status_of(&bed, "watchdog_probe").desired, "");
}

// ---- the owner's channel ---------------------------------------------------------------

// THE REQUEST DOES NOT LEAVE BEFORE ITS TIME IS UP: nothing was written, and whoever asked may ask again.
#[test]
fn an_edit_that_never_left_may_be_made_again() {
	let mut bed = up();
	let on = door(&mut bed);
	bed.pass_time(5);
	world(|w| w.stall("config_service", "RESTARTOWNER", true));
	edit(on, "services", Some("attempts=2"));
	let asked = clock();
	bed.pass_time(1_010);
	let answers = world(|w| w.heard("permission_manager"));
	assert_eq!((answers.len(), answers[0].at - asked), (1, 1_000));
	assert_eq!(changes(answers[0].bytes.clone())[0].outcome, RestartOutcome::Again);
	assert_eq!((writes("service.restart.services"), attempts(&bed, "midi_service")), (0, Attempts::Finite(5)));
	world(|w| w.stall("config_service", "RESTARTOWNER", false));
	bed.pass_time(20);
	edit(on, "services", Some("attempts=2"));
	bed.pass_time(5);
	assert_eq!((told(), writes("service.restart.services")), (one("services", RestartOutcome::Applied), 1));
}

// WRITTEN, AND NOBODY SAYS SO IN TIME: for a set and for a reset alike it is not made twice, it is told as what it is, and
// the settings in force are the stored ones once they could be read again.
#[test]
fn an_edit_nobody_confirmed_is_read_again_and_not_repeated() {
	let mut bed = up();
	let on = door(&mut bed);
	for (given, how, now) in [
		(Some("attempts=2"), How::In(1_200), Attempts::Finite(2)),
		(None, How::In(1_200), Attempts::Finite(5)),
		(Some("attempts=3"), How::Refused(Error::CommitUncertain), Attempts::Finite(3)),
		(None, How::Lost, Attempts::Finite(5)),
	] {
		let before = (writes("service.restart.services"), attempts(&bed, "midi_service"));
		let verb = if given.is_some() { "set" } else { "remove" };
		world(|w| w.of("config_service").answers(&format!("{verb} service.restart.services"), how));
		if let (How::Refused(_), Some(given)) = (how, given) {
			// SAID TO BE UNKNOWN BY THE OWNER ITSELF, and it was made.
			world(|w| w.store.insert("service.restart.services".into(), given.into()));
		}
		edit(on, "services", given);
		bed.pass_time(5);
		assert_eq!(attempts(&bed, "midi_service"), if matches!(how, How::Refused(_)) { now } else { before.1 });
		bed.pass_time(1_300);
		assert_eq!(told(), one("services", RestartOutcome::Uncertain));
		assert_eq!((writes("service.restart.services"), attempts(&bed, "midi_service")), (before.0 + 1, now), "{given:?}");
		world(|w| w.of("config_service").answers(&format!("{verb} service.restart.services"), How::Now));
	}
}

// ITS OWNER GOES IN THE MIDDLE of an edit: not repeated on the next instance, which the settings are read from.
#[test]
fn an_edit_that_went_with_the_owner_is_not_repeated() {
	let mut bed = up();
	let on = door(&mut bed);
	world(|w| w.of("config_service").answers("set service.restart.services", How::Lost));
	edit(on, "services", Some("attempts=2"));
	edit(on, "service.camera_service", Some("attempts=3"));
	bed.pass_time(10);
	assert_eq!(told(), Vec::<Vec<_>>::new());
	world(|w| w.crash("config_service"));
	bed.pass_time(5);
	assert_eq!(told(), one("services", RestartOutcome::Uncertain));
	bed.wait_until(200, "config_service", State::Ready);
	bed.pass_time(5);
	// THE ONE THAT WAITED IS MADE ON THE NEW ONE, after the settings were read from it.
	assert_eq!(told(), one("service.camera_service", RestartOutcome::Applied));
	assert_eq!((writes("service.restart.services"), writes("service.restart.service.camera_service")), (1, 1));
	assert_eq!((attempts(&bed, "midi_service"), attempts(&bed, "camera_service")), (Attempts::Finite(2), Attempts::Finite(3)));
}

// WHOEVER ASKED HAS GONE: what was begun is finished, what was not is not made.
#[test]
fn an_edit_nobody_waits_for_is_finished_or_not_begun() {
	let mut bed = up();
	let on = door(&mut bed);
	world(|w| w.of("config_service").answers("set service.restart.services", How::In(100)));
	edit(on, "services", Some("attempts=2"));
	edit(on, "service.camera_service", Some("attempts=3"));
	bed.pass_time(10);
	world(|w| {
		let pid = w.pid("permission_manager").unwrap();
		w.of("permission_manager").asking.clear();
		w.k.close(pid, on);
	});
	bed.pass_time(200);
	assert_eq!((writes("service.restart.services"), writes("service.restart.service.camera_service")), (1, 0));
	assert_eq!(attempts(&bed, "midi_service"), Attempts::Finite(2));
}

// ---- the drivers' copy -----------------------------------------------------------------

// A SET THE DEVICE MANAGER HAS NO ROOM FOR, or says nothing of: stored, told as pending, and sent again under its own number
// until it is confirmed - with no second write, and no retry of anything else held up.
#[test]
fn a_drivers_setting_is_pending_until_it_runs() {
	let mut bed = up();
	let on = door(&mut bed);
	edit(on, "driver.nvme", Some("attempts=1"));
	bed.pass_time(2);
	assert_eq!((told(), told_drivers(Some("nvme")), told_drivers(None)), (one("driver.nvme", RestartOutcome::Applied), Attempts::Finite(1), Attempts::Finite(3)));
	// NO ROOM.
	world(|w| {
		w.stall("device_manager", "control", true);
		w.crash("camera_service");
	});
	edit(on, "driver.nvme", Some("attempts=2"));
	let asked = clock();
	bed.pass_time(505);
	let answers = world(|w| w.heard("permission_manager"));
	assert_eq!((answers.len(), answers[0].at - asked), (1, 500));
	assert_eq!(changes(answers[0].bytes.clone())[0].outcome, RestartOutcome::Pending);
	assert!(bed.is("camera_service", State::Ready));
	assert_eq!(told_drivers(Some("nvme")), Attempts::Finite(1));
	world(|w| w.stall("device_manager", "control", false));
	bed.pass_time(510);
	assert_eq!(told_drivers(Some("nvme")), Attempts::Finite(2));
	// A LOST ANSWER, to a set and to a reset.
	for given in [Some("attempts=4"), None] {
		let before = (writes("service.restart.driver.nvme"), sent().len());
		world(|w| w.of("device_manager").answers("settings", How::Lost));
		edit(on, "driver.nvme", given);
		bed.pass_time(505);
		assert_eq!(told(), one("driver.nvme", RestartOutcome::Pending));
		world(|w| w.of("device_manager").answers("settings", How::Now));
		// ONCE MORE, UNDER THE SAME NUMBER, and not again after it was confirmed.
		bed.pass_time(2_000);
		let revisions = sent().split_off(before.1);
		assert!(revisions.len() == 2 && revisions[0] == revisions[1], "{revisions:?}");
		assert_eq!(writes("service.restart.driver.nvme"), before.0 + 1);
	}
	assert_eq!(told_drivers(Some("nvme")), Attempts::Finite(3));
}

// A NEWER SET TAKES ITS PLACE while the older one is unconfirmed, by an edit or by settings read again: only the newest goes
// out from then on, and a late word for the old one confirms nothing.
#[test]
fn a_late_confirmation_is_not_the_newer_sets() {
	let mut bed = up();
	let on = door(&mut bed);
	world(|w| w.of("device_manager").answers("settings", How::In(700)));
	edit(on, "driver.nvme", Some("attempts=1"));
	bed.pass_time(505);
	assert_eq!(told(), one("driver.nvme", RestartOutcome::Pending));
	let old = *sent().last().unwrap();
	// SETTINGS READ AGAIN from another instance of the configuration service.
	world(|w| w.store.insert("service.restart.driver.ahci".into(), "attempts=9".into()));
	world(|w| w.of("device_manager").answers("settings", How::Never));
	world(|w| w.crash("config_service"));
	bed.wait_until(200, "config_service", State::Ready);
	bed.pass_time(150);
	// THE OLD ONE'S ANSWER HAS COME BY NOW, and the newer one is still not confirmed: it is sent again.
	let newer = *sent().last().unwrap();
	assert!(newer > old);
	world(|w| w.of("device_manager").answers("settings", How::Now));
	bed.pass_time(2_000);
	let after: Vec<u64> = sent().into_iter().skip_while(|revision| *revision != newer).collect();
	assert_eq!(after, [newer, newer]);
	assert_eq!((told_drivers(Some("nvme")), told_drivers(Some("ahci"))), (Attempts::Finite(1), Attempts::Finite(9)));
	assert_eq!((writes("service.restart.driver.nvme"), writes("service.restart.driver.ahci")), (1, 0));
}

// ---- the count of unhealthy boots ---------------------------------------------------------

/// A machine whose services' policy is to restart it after one retry.
fn rebooting(count: u32) {
	world(|w| {
		w.store.insert("service.restart.services".into(), "attempts=1 then=reboot".into());
		if count != 0 {
			w.store.insert(UNHEALTHY.into(), count.to_string());
		}
	});
}

/// Crash the camera service until it is given up on.
fn exhaust(bed: &mut Bed) {
	world(|w| {
		w.always("camera_service", Script::reports(Report::Ends));
		w.crash("camera_service");
	});
	bed.wait_for(1_000, |bed| bed.is("camera_service", State::Failed) || !world(|w| w.outside.powered.is_empty()));
	bed.pass_time(300);
}

#[test]
fn a_boot_is_counted_once_and_restarts_the_machine() {
	rebooting(0);
	let mut bed = up();
	bed.pass_time(5);
	assert_eq!((stored(UNHEALTHY).as_deref(), writes(UNHEALTHY)), (Some("1"), 1));
	// ANOTHER CONFIGURATION SERVICE FINDS IT COUNTED.
	world(|w| w.crash("config_service"));
	bed.wait_until(200, "config_service", State::Ready);
	bed.pass_time(50);
	assert_eq!(writes(UNHEALTHY), 1);
	exhaust(&mut bed);
	assert_eq!((world(|w| w.outside.powered.clone()), said("supervisor: the orderly reboot begins")), (vec!["reboot"], 1));
}

// AFTER THREE THAT WERE NOT HEALTHY it stays up, and so it does where the boot cannot be written down.
#[test]
fn a_machine_that_restarting_does_not_mend_stays_up() {
	rebooting(3);
	let mut bed = up();
	bed.pass_time(5);
	assert_eq!(stored(UNHEALTHY).as_deref(), Some("4"));
	exhaust(&mut bed);
	assert_eq!((world(|w| w.outside.powered.len()), said("its policy restarts the machine, and it does not")), (0, 1));
	assert!(bed.is("camera_service", State::Failed));
}

#[test]
fn a_boot_from_memory_is_not_counted() {
	rebooting(0);
	world(|w| w.disks = vec![4]);
	let mut bed = booted(WINDOW, true, false);
	bed.wait_for(WINDOW, |bed| bed.announced);
	bed.pass_time(5);
	assert_eq!(writes(UNHEALTHY), 0);
	assert_eq!(attempts(&bed, "camera_service"), Attempts::Finite(1));
	exhaust(&mut bed);
	assert_eq!((world(|w| w.outside.powered.len()), said("this boot is not recorded on a disk")), (0, 1));
}

// THE COUNT NEVER LEFT, for want of room: it is made later, once, and counts from then on.
#[test]
fn a_count_that_never_left_is_made_later() {
	rebooting(0);
	world(|w| w.once("config_service", Script::asked("get service.shutdown-notice-ticks", How::In(50))));
	let mut bed = up();
	bed.wait_for(100, |_| times("up config_service") == 1);
	world(|w| w.stall("config_service", "RESTARTOWNER", true));
	bed.pass_time(1_100);
	assert_eq!((writes(UNHEALTHY), bed.settings.guard.recorded()), (0, None));
	world(|w| w.stall("config_service", "RESTARTOWNER", false));
	bed.pass_time(600);
	assert_eq!((writes(UNHEALTHY), bed.settings.guard.recorded()), (1, Some(1)));
}

// MADE, AND NOBODY SAID SO IN TIME: not made again - by this configuration service, or by the one after it - and no policy
// restarts the machine this boot.
#[test]
fn a_count_nobody_confirmed_is_not_made_twice() {
	rebooting(0);
	world(|w| w.once("config_service", Script::asked(&format!("set {UNHEALTHY}"), How::In(1_200))));
	let mut bed = up();
	bed.pass_time(1_300);
	assert_eq!((writes(UNHEALTHY), stored(UNHEALTHY).as_deref(), bed.settings.guard.recorded()), (1, Some("1"), None));
	world(|w| w.crash("config_service"));
	bed.wait_until(200, "config_service", State::Ready);
	bed.pass_time(600);
	assert_eq!(writes(UNHEALTHY), 1);
	exhaust(&mut bed);
	assert_eq!((world(|w| w.outside.powered.len()), said("whether this boot was recorded is not known")), (0, 1));
}

// ONCE THIS BOOT HAS BEEN WELL FOR LONG ENOUGH the count is cleared - which it is when the owner says so, however late
// within its time, and not when nothing comes.
#[test]
fn a_healthy_boot_clears_the_count() {
	assert_eq!(cleared(How::In(900)), 0);
}

#[test]
fn a_clear_nobody_confirmed_leaves_the_count() {
	assert_eq!(cleared(How::Lost), 3);
}

/// The count this boot goes by once its clear has been answered like that.
fn cleared(how: How) -> u32 {
	world(|w| {
		w.store.insert("service.restart.services".into(), "attempts=1 then=reboot reset-after=1min".into());
		w.store.insert(UNHEALTHY.into(), "2".into());
	});
	let mut bed = up();
	bed.pass_time(5);
	assert_eq!(bed.settings.guard.recorded(), Some(3));
	world(|w| w.of("config_service").answers(&format!("set {UNHEALTHY}"), how));
	bed.pass_time(6_100);
	assert_eq!((writes(UNHEALTHY), stored(UNHEALTHY).as_deref()), (2, Some("0")));
	assert_eq!(bed.settings.guard.recorded(), Some(3));
	bed.pass_time(1_000);
	assert_eq!(writes(UNHEALTHY), 2);
	// ON THE NEXT CONFIGURATION SERVICE TOO: neither the count nor its clear is made again.
	world(|w| w.crash("config_service"));
	bed.wait_until(200, "config_service", State::Ready);
	bed.pass_time(7_000);
	assert_eq!(writes(UNHEALTHY), 2);
	bed.settings.guard.recorded().unwrap()
}
