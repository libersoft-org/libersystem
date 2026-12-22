//! A start, from its launch to the last message it owes, and every way it can stop short.

use super::*;

#[test]
fn everything_comes_up() {
	let bed = up();
	assert!((0..ALL).all(|idx| bed.set.rows[idx].state == State::Ready));
	assert_eq!(said("FAILED"), 0);
	world(|w| {
		assert_eq!(w.outside.reports.last().map(String::as_str), Some("ServiceManager: online"));
		// THE TWO WITH LIMITS OF THEIR OWN AND NOBODY ELSE, each with the ones its table states.
		let mut limited: Vec<&str> = w.limits.keys().map(String::as_str).collect();
		limited.sort();
		assert_eq!(limited, ["bluetooth_bond_store", "bluetooth_service"]);
		assert_eq!((w.limits["bluetooth_bond_store"].memory, w.limits["bluetooth_bond_store"].handles), (16 * 1024 * 1024, 64));
	});
}

// A START THAT DOES NOT END IN TIME IS OVER, and the next one is made when its policy says: nothing of the first is left.
#[test]
fn a_service_that_never_reports_is_started_again() {
	world(|w| w.once("camera_service", Script::reports(Report::Never)));
	let mut bed = up();
	let launched = all("launch camera_service");
	assert_eq!(launched.len(), 2);
	assert_eq!(launched[1] - launched[0], 1_500 + 100, "the attempt's own bound, and its policy's first delay");
	assert_eq!(world(|w| w.instances("camera_service")), 1);
	assert_eq!((said("ServiceManager: camera_service: FAILED to start"), said("supervisor: camera_service restarted")), (1, 0));
	// WHAT IT TOOK TO COME UP WAS A RETRY AND NO RESTART: it had not served.
	assert_eq!(bed.set.rows[at("camera_service")].restarts, 0);
	// AND ONE THAT HAD, was started again.
	world(|w| w.crash("camera_service"));
	bed.wait_for(300, |bed| bed.set.rows[at("camera_service")].restarts == 1 && bed.is("camera_service", State::Ready));
	assert_eq!(said("supervisor: camera_service restarted"), 1);
}

#[test]
fn one_that_never_reports_ends_failed_after_its_attempts() {
	world(|w| w.always("camera_service", Script::reports(Report::Never)));
	let mut bed = boot();
	bed.wait_until(60_000, "camera_service", State::Failed);
	// THE FIRST START AND FIVE RETRIES, each a bound and a delay twice the last one's after the one before - and the ones
	// made before the boot ended, by its end and no later.
	let launched = all("launch camera_service");
	assert_eq!(launched.iter().zip(&launched[1..]).map(|(one, next)| next - one).collect::<Vec<_>>(), [1_600, 1_400 + 200, 1_500 + 400, 1_500 + 800, 1_500 + 1_600]);
	assert_eq!(said("camera_service: it stays failed"), 0);
	assert_eq!(said("- it stays failed"), 1);
	assert_eq!(world(|w| w.processes("camera_service")), 0);
	// EVERYTHING ELSE IS UP, and the boot does not claim that all of it is.
	bed.pass_time(1_000);
	assert!((0..N).all(|idx| idx == at("camera_service") || bed.set.rows[idx].state == State::Ready));
	assert!(!bed.announced);
}

// THE BOOT'S TIME RUNS OUT UNDER ONE THAT CANNOT BE MADE AGAIN: it has the whole of its own, and what needs it comes up
// late and not never.
#[test]
fn the_end_of_the_boot_does_not_end_a_start_that_is_the_only_one() {
	world(|w| {
		w.once("camera_service", Script::reports(Report::In(1_400)));
		w.once("config_service", Script::reports(Report::In(900)));
		w.once("permission_manager", Script::reports(Report::In(1_400)));
	});
	let begun = clock();
	let mut bed = boot();
	bed.wait_until(5_000, "permission_manager", State::Ready);
	let launched = all("launch permission_manager");
	assert_eq!(launched.len(), 1);
	assert!(launched[0] < begun + 3_000 && clock() > begun + 3_000, "it was not being started as the boot ended");
	bed.wait_until(500, "shell", State::Ready);
	assert_eq!(said("FAILED"), 0);
}

// WHATEVER IS MISSING, NOTHING IS LEFT BEHIND: every way a start can stop short, each followed by one that succeeds, and
// this supervisor holds as much afterwards as before.
#[test]
fn a_failed_start_leaves_nothing() {
	let mut bed = up();
	let service = "brightness_policy";
	// EACH ROUND IN A RUN OF ITS OWN: up for as long as its policy wants before it forgets the last failure.
	let healthy = 61_000;
	world(|w| w.crash(service));
	bed.wait_until(500, service, State::Ready);
	bed.pass_time(healthy);
	let (held, processes) = (bed.handles(), world(|w| w.processes(service)));
	let ways = [
		("silent", Script::reports(Report::Never)),
		("gone", Script::reports(Report::Ends)),
		("late", Script::reports(Report::In(1_600))),
		("another's report", Script::reports(Report::Says(b"CameraService: online"))),
		("no report", Script::reports(Report::Says(b"brightness_policy: onlin"))),
		("a reason", Script::reports(Report::Fails(Class::Transient, "its panel is not there"))),
	];
	for (way, script) in ways {
		world(|w| {
			w.once(service, script);
			w.crash(service);
		});
		bed.wait_until(10, service, State::Waiting);
		bed.wait_until(2_500, service, State::Ready);
		bed.pass_time(healthy);
		assert_eq!((bed.handles(), world(|w| w.processes(service))), (held, processes), "after {way}");
	}
	// AND ONE OF ITS PROVIDERS THAT DOES NOT ANSWER, or refuses it: at each thing it is handed in turn.
	for (provider, what) in [
		("display_service", "mint BRIGHTNESS"),
		("display_service", "mint BRIGHTNESSCTL"),
		("power_service", "mint SERVE"),
		("input_service", "mint ACTIVITY"),
		("device_manager", "consumer"),
	] {
		for how in [How::Refused(Error::Again), How::In(1_550)] {
			world(|w| {
				w.of(provider).answers(what, how);
				w.crash(service);
			});
			// WHAT IS MISSING IS SAID in the failure of this start, and the next one is made without it missing. Its panel it can
			// be without, and where that is refused it comes up.
			let ups = times("up brightness_policy");
			bed.wait_for(1_800, |bed| !bed.set.rows[at(service)].reason.is_empty() || times("up brightness_policy") > ups);
			world(|w| w.of(provider).answers(what, How::Now));
			bed.wait_until(4_000, service, State::Ready);
			bed.pass_time(healthy);
			assert_eq!((bed.handles(), world(|w| w.processes(service))), (held, processes), "after {provider} did not {what}");
		}
	}
	// ONE THAT NEVER ANSWERS HAS A CONNECTION NOBODY CAN ASK ON AGAIN - what came next there could be the late answer - until
	// another instance of it is up.
	for how in [How::Never, How::Lost] {
		world(|w| {
			w.of("power_service").answers("mint SERVE", how);
			w.crash(service);
		});
		bed.wait_for(3_500, |bed| !bed.set.rows[at(service)].reason.is_empty());
		assert_eq!(bed.set.rows[at(service)].reason, "it had not finished starting when its time ran out");
		world(|w| w.crash("power_service"));
		bed.wait_until(4_000, service, State::Ready);
		bed.pass_time(healthy);
		assert_eq!((bed.handles(), world(|w| w.processes(service))), (held, processes));
	}
}

// IT STOPS READING IN THE MIDDLE OF ITS ROLES: the start waits no longer than its bound, nobody is given a connection to
// it, and nothing that needs it is started.
#[test]
fn roles_that_are_not_taken_end_the_start() {
	world(|w| {
		w.once("process_service", Script::asked("launch config_service", How::Refused(Error::Again)));
		w.once("config_service", Script { takes: 1, ..Script::default() });
	});
	let mut bed = boot();
	bed.wait_until(500, "config_service", State::Waiting);
	world(|w| {
		w.of("process_service").answers("launch config_service", How::Now);
		w.k.depth = 1;
	});
	bed.wait_until(500, "config_service", State::Starting);
	world(|w| w.k.depth = 64);
	bed.pass_time(700);
	assert!(bed.is("config_service", State::Starting));
	assert_eq!(bed.kept.end_of(b"config_service", CAP_SERVE), 0, "a root of a start that is not over was given out");
	assert_eq!((times("launch permission_manager"), times("launch brightness_policy")), (0, 0));
	bed.wait_until(1_000, "config_service", State::Waiting);
	assert_eq!(bed.kept.end_of(b"config_service", CAP_SERVE), 0);
	bed.wait_for(2_000, |bed| bed.announced);
	assert_eq!(times("up config_service"), 1);
}

// ---- the launch --------------------------------------------------------------------

// A LAUNCH IS MADE UNDER THE SERVICE'S LIMITS EVERY TIME, and never without them because it did not work with them.
#[test]
fn a_limited_launch_keeps_its_limits() {
	world(|w| w.always("process_service", Script::asked("launch bluetooth_service", How::Refused(Error::Again))));
	let mut bed = boot();
	bed.wait_until(500, "bluetooth_service", State::Waiting);
	let limits = world(|w| w.limits.remove("bluetooth_service")).expect("the first launch had limits");
	assert_eq!(limits.memory, service_logic::bt_bounds::DOMAIN_MEMORY as u64);
	world(|w| w.of("process_service").answers("launch bluetooth_service", How::Now));
	bed.wait_until(1_000, "bluetooth_service", State::Ready);
	assert_eq!(world(|w| w.limits.remove("bluetooth_service")), Some(limits.clone()));
	// AND WHEN IT IS REPLACED.
	world(|w| w.crash("bluetooth_service"));
	bed.wait_until(50, "bluetooth_service", State::Waiting);
	bed.wait_until(500, "bluetooth_service", State::Ready);
	assert_eq!(world(|w| w.limits.remove("bluetooth_service")), Some(limits));
}

// REFUSED FOR GOOD, or for now: the first is not tried again.
#[test]
fn a_definite_refusal_is_not_tried_again() {
	world(|w| w.always("process_service", Script { how: vec![(String::from("launch camera_service"), How::Refused(Error::NotFound)), (String::from("release midi_service"), How::Refused(Error::Again))], ..Script::default() }));
	let mut bed = boot();
	bed.wait_until(500, "camera_service", State::Failed);
	assert_eq!(times("launch camera_service"), 1);
	assert!(bed.set.rows[at("camera_service")].reason.contains("could not load it"), "{}", bed.set.rows[at("camera_service")].reason);
	assert_eq!(world(|w| w.processes("camera_service")), 0);
	// A RELEASE THAT WAS REFUSED STARTED NOTHING, and there is nothing to wait for before the next attempt.
	bed.wait_for(1_000, |_| times("launch midi_service") == 2);
	assert_eq!(times("up midi_service"), 0);
	world(|w| w.of("process_service").answers("release midi_service", How::Now));
	bed.wait_until(3_000, "midi_service", State::Ready);
	assert_eq!(world(|w| w.instances("midi_service")), 1);
}

// THE RELEASE WAS OBEYED AND NOBODY SAID SO: the child is ended by its own handle, not taken for one that never ran.
#[test]
fn a_release_nobody_answered_is_ended_by_its_task() {
	world(|w| {
		w.once("process_service", Script::asked("release camera_service", How::Lost));
		// AND IT DOES NOT NOTICE that nobody is on its channel any more.
		w.once("camera_service", Script { takes: 0, dies_in: Some(20), ..Script::default() });
	});
	let mut bed = boot();
	bed.wait_for(500, |_| world(|w| w.instances("camera_service")) == 1);
	bed.pass_time(500);
	assert!(bed.is("camera_service", State::Starting) && times("up camera_service") == 0);
	bed.wait_until(1_600, "camera_service", State::Waiting);
	bed.pass_time(25);
	assert_eq!(world(|w| w.processes("camera_service")), 0);
	world(|w| w.of("process_service").answers("release camera_service", How::Now));
	bed.wait_until(500, "camera_service", State::Ready);
	assert_eq!(world(|w| w.instances("camera_service")), 1);
}

// THE RELEASE COULD NOT BE SENT, and what it was for went away: the prepared program never runs.
#[test]
fn a_start_is_given_up_while_its_release_waits() {
	world(|w| w.once("process_service", Script::asked("release brightness_policy", How::Stalled)));
	let mut bed = boot();
	bed.wait_for(500, |_| times("launch brightness_policy") == 1);
	bed.pass_time(200);
	assert!(bed.is("brightness_policy", State::Starting));
	// WHAT IT NEEDS GOES AWAY: the start ends with it, counts for nothing, and is made again once that is back.
	world(|w| {
		w.of("process_service").answers("release brightness_policy", How::Now);
		w.crash("config_service");
	});
	bed.wait_until(10, "brightness_policy", State::Absent);
	assert_eq!((times("release brightness_policy"), times("abandon brightness_policy")), (0, 1));
	assert_eq!(world(|w| w.processes("brightness_policy")), 0);
	bed.wait_for(1_000, |bed| bed.announced);
	assert_eq!((times("up brightness_policy"), bed.set.rows[at("brightness_policy")].streak.spent(&bed.policy_of(at("brightness_policy")), clock())), (1, 0));
}

// WHAT IS LEFT OF A START THAT FAILED DOES NOT DIE: it is said once, and nothing is started over it until it has.
#[test]
fn nothing_is_started_over_what_has_not_ended() {
	world(|w| w.once("camera_service", Script { report: Report::Never, dies_in: None, ..Script::default() }));
	let mut bed = boot();
	bed.wait_until(2_000, "camera_service", State::Waiting);
	bed.pass_time(2_000);
	assert!(bed.is("camera_service", State::Waiting));
	assert_eq!((times("launch camera_service"), said("camera_service did not end within its bound after SIG_KILL")), (1, 1));
	world(|w| {
		let pid = w.pid("camera_service").unwrap();
		w.k.dies_in(pid, Some(5));
	});
	bed.wait_until(20, "camera_service", State::Ready);
	assert_eq!((times("launch camera_service"), world(|w| w.processes("camera_service"))), (2, 1));
}

// ---- the directories ----------------------------------------------------------------

// A DIRECTORY'S CLIENT COMES LATE: the one who is given the endpoint they are opened on waits for all of them, whoever else
// does not.
#[test]
fn the_storage_endpoint_is_handed_over_after_the_directories() {
	world(|w| w.once("storage_service", Script::asked("open vol://system/admin-audit", How::In(700))));
	let bed = up();
	let opened = all("storage_service open vol://system/admin-audit");
	assert_eq!(opened.len(), 1);
	assert!(all("launch permission_manager")[0] >= opened[0] + 700, "PermissionManager was given the endpoint with a request of the supervisor's on it");
	assert!(times("up admin_service") == 1 && bed.is("admin_service", State::Ready));
}

// ONE THAT CANNOT BE OPENED fails the start that needs it, says which, and hands nobody a wider client instead.
fn without_the_journals_directory(how: How) -> Bed {
	world(|w| w.once("storage_service", Script::asked("open vol://system/admin-audit", how)));
	let mut bed = boot();
	bed.wait_until(3_500, "permission_manager", State::Ready);
	assert_eq!(times("up admin_service"), 0);
	assert_eq!(bed.set.rows[at("admin_service")].reason, "JOURNAL: no client of vol://system/admin-audit could be opened");
	assert_eq!(said("vol://system/admin-audit: no client could be opened for it"), 1);
	bed
}

#[test]
fn a_directory_that_is_refused_fails_its_service_alone() {
	let bed = without_the_journals_directory(How::Refused(Error::Denied));
	assert!(bed.is("bluetooth_bond_store", State::Ready) && bed.is("config_service", State::Ready), "the other two directories were given up with it");
	assert_eq!(times("storage_service open vol://system/admin-audit"), 1);
}

#[test]
fn a_directory_nobody_opened_in_time_fails_its_service() {
	let bed = without_the_journals_directory(How::In(1_600));
	assert!(bed.is("config_service", State::Ready));
	// THE ENDPOINT WAS HANDED ON ONLY WHEN THE LAST ANSWER OWED ON IT HAD COME, and had been closed.
	let asked = all("storage_service open vol://system/admin-audit");
	assert_eq!(asked.len(), 2);
	assert!(all("launch permission_manager")[0] >= asked[1] + 1_600);
}

// A CONNECTION OF ONE THAT ARRIVES AFTER ITS START GAVE UP is closed, and is no part of the next start.
#[test]
fn a_late_directory_mint_is_nobodys() {
	let mut bed = up();
	let held = {
		world(|w| w.crash("admin_service"));
		bed.wait_until(300, "admin_service", State::Ready);
		bed.pass_time(1_000);
		bed.handles()
	};
	world(|w| {
		w.of("storage_service").answers("mint directory", How::In(1_520));
		w.crash("admin_service");
	});
	bed.wait_for(1_800, |bed| bed.set.rows[at("admin_service")].reason.contains("JOURNAL"));
	world(|w| w.of("storage_service").answers("mint directory", How::Now));
	bed.wait_until(2_000, "admin_service", State::Ready);
	bed.pass_time(2_000);
	assert_eq!(bed.handles(), held);
	// AND THE VOLUME'S LOSS TAKES THE THREE WITH IT.
	world(|w| w.crash("storage_service"));
	bed.wait_until(50, "storage_service", State::Failed);
	assert_eq!([roles::Scope::Config, roles::Scope::AdminJournal, roles::Scope::Bonds].map(|scope| bed.scopes.of(scope)), [0; 3]);
}
