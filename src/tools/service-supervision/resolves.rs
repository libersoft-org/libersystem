//! A NAME ASKED FOR AGAIN: each question answered once, with a connection to the instance that runs now, or told that there
//! is none.

use super::*;
use proto::codec::Handles;
use service_logic::restart_policy::Attempts;

/// What `name` has been told since it was last asked, in words.
fn told(name: &str) -> Vec<String> {
	world(|w| w.heard(name)).iter().map(|heard| format!("{}{}", String::from_utf8_lossy(&heard.bytes), if heard.handles.is_empty() { "" } else { "+" })).collect()
}

#[test]
fn a_name_is_resolved_to_the_instance_that_runs_now() {
	let mut bed = up();
	world(|w| {
		w.resolve("permission_manager", CAP_CONFIG);
		w.resolve("shell", CAP_CONFIG);
	});
	bed.pass_time(5);
	assert_eq!((told("permission_manager"), told("shell")), (vec!["OK+".into()], vec!["DENIED".into()]));
	// HELD WHILE THE SERVICE IS REPLACED, and answered from the replacement.
	world(|w| {
		w.crash("config_service");
		w.resolve("permission_manager", CAP_CONFIG);
	});
	bed.pass_time(20);
	assert_eq!(told("permission_manager"), Vec::<String>::new());
	let before = times("config_service mint SERVE");
	bed.wait_until(300, "config_service", State::Ready);
	bed.pass_time(5);
	assert_eq!(told("permission_manager"), ["OK+"]);
	assert_eq!(times("config_service mint SERVE"), before + 1);
}

// STOPPED WHILE THEY WAIT, failed for good while they wait: they are told at once.
#[test]
fn those_waiting_are_told_when_it_will_not_come_back() {
	let mut bed = up();
	world(|w| {
		w.crash("camera_service");
		w.resolve("permission_manager", CAP_CAMERA);
	});
	bed.pass_time(20);
	assert_eq!(told("permission_manager"), Vec::<String>::new());
	world(|w| w.ask_role("shell", "ADMIN", b"camera_service"));
	bed.pass_time(5);
	assert_eq!(told("permission_manager"), ["DOWN"]);
	assert!(bed.is("camera_service", State::Stopped));

	world(|w| {
		w.always("process_service", Script::default());
		w.of("process_service").answers("launch midi_service", How::Refused(Error::NotFound));
		w.crash("midi_service");
		w.resolve("permission_manager", CAP_MIDI);
	});
	bed.pass_time(50);
	assert_eq!(told("permission_manager"), Vec::<String>::new());
	bed.wait_until(200, "midi_service", State::Failed);
	bed.pass_time(5);
	assert_eq!(told("permission_manager"), ["DOWN"]);
	// AND ONE THAT IS DOWN ALREADY.
	world(|w| w.resolve("permission_manager", CAP_MIDI));
	bed.pass_time(5);
	assert_eq!(told("permission_manager"), ["DOWN"]);
}

// ONE DEADLINE FROM THE QUESTION, which no attempt moves: a service that never comes up does not hold its clients.
#[test]
fn a_question_is_not_held_from_attempt_to_attempt() {
	let mut bed = up();
	world(|w| {
		w.always("camera_service", Script::reports(Report::Never));
		w.crash("camera_service");
		w.resolve("permission_manager", CAP_CAMERA);
	});
	let asked = clock();
	bed.wait_for(2_000, |_| world(|w| !w.of("permission_manager").heard.is_empty()));
	let heard = world(|w| w.heard("permission_manager"));
	assert_eq!((heard.len(), heard[0].bytes.as_slice(), heard[0].at - asked), (1, &b"DOWN"[..], 1_500));
	assert!(matches!(bed.state("camera_service"), State::Starting | State::Waiting));
	bed.pass_time(8_000);
	assert_eq!(told("permission_manager"), Vec::<String>::new());
}

// THE ANSWER TO A QUESTION GIVEN UP ON COMES AFTER THE NEXT ONE WAS ASKED: it is closed, and the next one's is the next
// one's.
#[test]
fn a_late_connection_is_given_to_nobody() {
	let mut bed = up();
	let held = bed.handles();
	world(|w| {
		w.of("config_service").answers("mint SERVE", How::In(1_600));
		w.resolve("permission_manager", CAP_CONFIG);
	});
	bed.pass_time(1_510);
	assert_eq!(told("permission_manager"), ["DOWN"]);
	world(|w| {
		w.of("config_service").answers("mint SERVE", How::Now);
		w.resolve("console_service", CAP_CONFIG);
	});
	bed.pass_time(50);
	assert_eq!(told("console_service"), Vec::<String>::new(), "a request went out on a connection an answer was still owed on");
	bed.pass_time(60);
	assert_eq!((told("console_service"), told("permission_manager")), (vec!["OK+".into()], vec![]));
	bed.pass_time(100);
	assert_eq!(bed.handles(), held);
}

// WHOEVER ASKED HAS GONE, or the instance that was asked has: nobody is handed the connection, and it is not kept either.
#[test]
fn a_connection_for_somebody_who_went_is_closed() {
	let mut bed = up();
	world(|w| {
		w.crash("camera_service");
		w.crash("processor_power_service");
	});
	bed.pass_time(500);
	let held = bed.handles();
	world(|w| {
		w.of("config_service").answers("mint SERVE", How::In(50));
		w.resolve("permission_manager", CAP_CONFIG);
	});
	bed.pass_time(10);
	world(|w| w.crash("config_service"));
	bed.wait_until(300, "config_service", State::Ready);
	bed.pass_time(5);
	// ITS INSTANCE WENT IN THE MIDDLE: the question is the next one's, and is answered from it.
	assert_eq!(told("permission_manager"), Vec::<String>::new());
	bed.pass_time(200);
	let answer = world(|w| w.heard("permission_manager"));
	assert_eq!((answer.len(), answer[0].bytes.as_slice()), (1, &b"OK"[..]));
	world(|w| {
		let pid = w.pid("permission_manager").unwrap();
		w.k.close(pid, answer[0].handles[0]);
	});
	bed.pass_time(1_000);
	assert_eq!(bed.handles(), held);
	world(|w| {
		w.of("config_service").answers("mint SERVE", How::In(50));
		w.resolve("permission_manager", CAP_CONFIG);
	});
	bed.pass_time(10);
	world(|w| w.crash("permission_manager"));
	bed.pass_time(1_000);
	assert!(bed.resolves.is_empty());
	assert!(bed.handles() < held);
}

// ---- this supervisor's own two ------------------------------------------------------

// A DOOR FOR EACH LAUNCH, as many as there are places: the last one's holder is told there is none, and a place comes back
// with the program that had it.
#[test]
fn a_door_is_taken_for_each_launch_and_given_back() {
	let mut bed = up();
	let doors = bed.doors.len();
	let held = bed.handles();
	for _ in 0..17 {
		world(|w| w.resolve("permission_manager", CAP_SERVICES));
	}
	bed.pass_time(5);
	let answers = world(|w| w.heard("permission_manager"));
	assert_eq!(answers.iter().filter(|heard| heard.bytes == b"OK" && heard.handles.len() == 1).count(), 16);
	assert_eq!((answers[16].bytes.as_slice(), answers[16].handles.len()), (&b"DOWN"[..], 0));
	assert_eq!(bed.doors.len(), doors + 16);
	// TWO ASK AT ONCE, and each hears its own answer.
	let (one, other) = (answers[0].handles[0], answers[1].handles[0]);
	let (request, _) = io::request_of(|script| supervisor::Client::new(script).status());
	let mut second = request.clone();
	second[2..6].copy_from_slice(&77u32.to_le_bytes());
	world(|w| {
		w.ask("permission_manager", one, &request);
		w.ask("permission_manager", other, &second);
	});
	bed.pass_time(5);
	let status = world(|w| w.heard("permission_manager"));
	assert_eq!(status.len(), 2);
	assert_eq!((&status[0].bytes[..4], &status[1].bytes[..4]), (&request[2..6], &77u32.to_le_bytes()[..]));
	let rows = io::answer_of(status[0].bytes.clone(), Vec::new(), |script| supervisor::Client::new(script).status()).unwrap().unwrap();
	assert_eq!(rows.iter().filter(|row| row.state == "running").count(), ALL + DRIVER_NAMES.iter().filter(|name| bed.facts.of(name)).count());
	// ONE GIVEN UP IN THE MIDDLE, another before anything was asked on it.
	world(|w| {
		let pid = w.pid("permission_manager").unwrap();
		w.ask("permission_manager", one, &request);
		w.of("permission_manager").asking.clear();
		for heard in &answers[..16] {
			w.k.close(pid, heard.handles[0]);
		}
	});
	bed.pass_time(5);
	assert_eq!((bed.doors.len(), bed.handles()), (doors, held));
	world(|w| w.resolve("permission_manager", CAP_SERVICES));
	bed.pass_time(5);
	assert_eq!(told("permission_manager"), ["OK+"]);
}

// EVERY ROW AT ITS LONGEST, each service with settings of its own and a failure told in full: one answer holds them all, and
// a client that asked would otherwise hear nothing.
#[test]
fn the_longest_status_there_is_fits_its_answer() {
	let longest = Policy { attempts: Attempts::Finite(u32::MAX), delay: 86_399_990, backoff: 100, max_delay: 86_399_990, reset_after: 86_399_999, then: Then::Reboot };
	world(|w| {
		for row in &MANIFEST {
			w.store.insert(Target::Service(String::from(crate::roles::text(row.name))).key(), longest.text());
		}
	});
	let mut bed = up();
	for idx in 0..ALL {
		let row = &mut bed.set.rows[idx];
		(row.state, row.retry, row.reason) = (State::Waiting, true, "w".repeat(abi::boot_report::FAILURE_BYTES));
	}
	let (request, _) = io::request_of(|script| supervisor::Client::new(script).status());
	let mut reply = vec![0u8; lifecycle::STATUS_REPLY_BYTES];
	let written = supervisor::dispatch(&mut lifecycle::StatsApi { supervisor: &bed }, &request, &mut Handles::new(), &mut reply, &mut Handles::new()).expect("the longest status is answered");
	let rows = io::answer_of(reply[..written].to_vec(), Vec::new(), |script| supervisor::Client::new(script).status()).unwrap().unwrap();
	assert_eq!(rows.len(), ALL + DRIVER_NAMES.len());
	assert!(rows[..MANIFEST.len()].iter().all(|row| row.policy == longest.text() && row.due_ms.is_some() && row.last_failure.len() == abi::boot_report::FAILURE_BYTES), "{:?}", rows[0]);
	// AND WITH ROOM TO SPARE for what a failure's own words add to it.
	assert!(written < lifecycle::STATUS_REPLY_BYTES * 9 / 10, "{written}");
}
