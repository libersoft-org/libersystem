//! The suspend transaction beside the restarts: what falls due while one runs, what the image component is asked and when
//! its answer comes, and a platform nobody can prepare.

use super::*;
use proto::system::{SleepOutcome, SleepReason, SleepRecord, SleepState, SleepStatus, system_sleep};

const DOWN: &[u8] = b"!poweroff";

/// A machine that offers a suspend to idle and hibernation, with everything up.
fn sleeper() -> Bed {
	world(|w| w.k.sleep_states = 1 << SLEEP_STATE_IDLE | 1 << SLEEP_STATE_DISK);
	up()
}

/// A connection to the sleep, as a tool is given one.
fn door(bed: &mut Bed) -> u64 {
	world(|w| w.resolve("permission_manager", CAP_SLEEP));
	bed.pass_time(2);
	world(|w| w.heard("permission_manager"))[0].handles[0]
}

/// Ask on it, as request `correlation`.
fn ask<T>(on: u64, correlation: u32, call: impl FnOnce(&mut system_sleep::Client<&mut io::Script>) -> T) {
	let (mut bytes, _) = io::request_of(|script| call(&mut system_sleep::Client::new(script)));
	bytes[2..6].copy_from_slice(&correlation.to_le_bytes());
	world(|w| w.ask("permission_manager", on, &bytes));
}

/// What came back, each with the request it answers.
fn answers() -> Vec<(u32, Vec<u8>)> {
	world(|w| w.heard("permission_manager")).into_iter().map(|heard| (u32::from_le_bytes(heard.bytes[..4].try_into().unwrap()), heard.bytes)).collect()
}

fn read<T>(bytes: &[u8], call: impl FnOnce(&mut system_sleep::Client<&mut io::Script>) -> T) -> T {
	// READ AS THE FIRST REQUEST'S, which is what a client that has asked nothing else expects.
	let (request, _) = io::request_of(|script| system_sleep::Client::new(script).last_sleep());
	let mut bytes = bytes.to_vec();
	bytes[..4].copy_from_slice(&request[2..6]);
	io::answer_of(bytes, Vec::new(), |script| call(&mut system_sleep::Client::new(script)))
}

fn status_in(bytes: &[u8]) -> SleepStatus {
	read(bytes, |client| client.status()).unwrap().unwrap()
}

fn suspend(bed: &mut Bed, on: u64, state: SleepState) -> Result<(), Error> {
	ask(on, 1, |client| client.suspend(&state, &0, &SleepReason::Requested));
	bed.pass_time(1);
	let answers = answers();
	assert_eq!(answers.len(), 1);
	read(&answers[0].1, |client| client.suspend(&state, &0, &SleepReason::Requested)).unwrap()
}

fn record(bed: &mut Bed, on: u64) -> SleepRecord {
	ask(on, 2, |client| client.last_sleep());
	bed.pass_time(1);
	let answers = answers();
	read(&answers[0].1, |client| client.last_sleep()).unwrap().unwrap()
}

// A RETRY THAT FALLS DUE WHILE THE MACHINE GOES TO SLEEP waits until it is awake again, and is made then - at once, since
// its time has come. So does one of a service that crashed in the middle.
#[test]
fn nothing_is_started_until_the_machine_is_awake() {
	let mut bed = sleeper();
	let on = door(&mut bed);
	world(|w| {
		w.crash("camera_service");
		w.outside.enter = Some(How::In(400));
	});
	bed.pass_time(20);
	assert_eq!(suspend(&mut bed, on, SleepState::Idle), Ok(()));
	bed.wait_for(50, |_| times("the machine sleeps") == 1);
	let launched = (times("launch camera_service"), times("launch midi_service"));
	world(|w| w.crash("midi_service"));
	bed.pass_time(390);
	assert_eq!((times("launch camera_service"), times("launch midi_service")), launched);
	assert!(bed.is("camera_service", State::Waiting) && bed.is("midi_service", State::Waiting));
	bed.wait_until(50, "camera_service", State::Ready);
	bed.wait_until(50, "midi_service", State::Ready);
	assert!(last("launch camera_service") >= last("thaw") && last("up camera_service") <= last("thaw") + 20);
	assert_eq!((status_of(&bed, "camera_service").spent, status_of(&bed, "midi_service").spent), (1, 1));
	assert_eq!(record(&mut bed, on).outcome, SleepOutcome::Resumed);
}

// AND WHERE THE MACHINE IS TO GO DOWN ONCE IT IS AWAKE, it is not made at all.
#[test]
fn a_machine_that_goes_down_after_its_sleep_starts_nothing() {
	let mut bed = sleeper();
	let on = door(&mut bed);
	world(|w| {
		w.crash("camera_service");
		w.outside.enter = Some(How::In(400));
	});
	bed.pass_time(20);
	let launched = times("launch camera_service");
	assert_eq!(suspend(&mut bed, on, SleepState::Idle), Ok(()));
	bed.wait_for(50, |_| times("the machine sleeps") == 1);
	world(|w| w.ask_role("shell", "ADMIN", DOWN));
	bed.wait_for(5_000, |_| !world(|w| w.outside.powered.is_empty()));
	assert_eq!((times("off"), times("launch camera_service")), (1, launched));
	// THE TRANSACTION WAS UNDONE FIRST: the applications thawed, then the sequence.
	assert!(last("thaw") <= last("device_manager stop"));
	assert_eq!(said("supervisor: the orderly power-off begins"), 1);
}

// AN OPERATOR'S STOP IS NOT TAKEN MEANWHILE.
#[test]
fn a_stop_during_a_sleep_is_told_so() {
	let mut bed = sleeper();
	let on = door(&mut bed);
	world(|w| w.outside.enter = Some(How::In(400)));
	assert_eq!(suspend(&mut bed, on, SleepState::Idle), Ok(()));
	bed.wait_for(50, |_| times("the machine sleeps") == 1);
	world(|w| w.ask_role("shell", "ADMIN", b"camera_service"));
	bed.pass_time(5);
	assert_eq!(world(|w| w.heard("shell"))[0].bytes, b"SLEEPING");
	bed.wait_for(1_000, |bed| !bed.sleeper.running());
	assert!(bed.is("camera_service", State::Ready));
}

// ---- the image component's word ------------------------------------------------------

// ITS ROOM IS FULL and then there is room: the question goes out late and is answered. While it is out everything else goes
// on, a second one that needs it is told to come back, and one that does not is answered.
#[test]
fn a_question_the_component_has_no_room_for_waits_alone() {
	let mut bed = sleeper();
	let on = door(&mut bed);
	world(|w| {
		w.stall("hibernation_service", "control", true);
		w.crash("camera_service");
	});
	ask(on, 5, |client| client.status());
	bed.pass_time(50);
	assert_eq!(answers(), []);
	ask(on, 6, |client| client.hibernate(&false, &SleepReason::Requested));
	ask(on, 7, |client| client.last_sleep());
	bed.pass_time(5);
	let meanwhile = answers();
	assert_eq!(meanwhile.iter().map(|(correlation, _)| *correlation).collect::<Vec<_>>(), [6, 7]);
	assert_eq!(read(&meanwhile[0].1, |client| client.hibernate(&false, &SleepReason::Requested)).unwrap(), Err(Error::Again));
	bed.wait_until(100, "camera_service", State::Ready);
	world(|w| w.stall("hibernation_service", "control", false));
	bed.pass_time(10);
	let answered = answers();
	assert_eq!((answered.len(), answered[0].0), (1, 5));
	assert!(status_in(&answered[0].1).hibernation_set_up);
	assert_eq!(times("hibernation_service image"), 1);
}

// IT DOES NOT ANSWER IN TIME, and answers while the next question is out: the first is told it did not, and the late answer
// is not taken for the second one's.
#[test]
fn a_late_word_answers_nobody_elses_question() {
	let mut bed = sleeper();
	let on = door(&mut bed);
	world(|w| w.of("hibernation_service").answers("image", How::In(1_200)));
	let asked = clock();
	ask(on, 5, |client| client.hibernate(&false, &SleepReason::Requested));
	bed.pass_time(1_050);
	assert_eq!(world(|w| w.of("permission_manager").heard[0].at) - asked, 1_000);
	let refused = answers();
	assert_eq!((refused.len(), refused[0].0), (1, 5));
	assert_eq!(read(&refused[0].1, |client| client.hibernate(&false, &SleepReason::Requested)).unwrap(), Err(Error::Unsupported));
	assert!(!bed.sleeper.running());
	assert_eq!(record(&mut bed, on).why, "the image component did not answer");
	// NOT SET UP, SAYS THE SECOND - which the first one's late answer would have contradicted.
	ask(on, 6, |client| client.status());
	bed.pass_time(250);
	assert_eq!((answers(), times("hibernation_service image")), (vec![], 2));
	world(|w| w.crash("hibernation_service"));
	bed.pass_time(5);
	let told = answers();
	assert_eq!((told.len(), told[0].0), (1, 6));
	let status = status_in(&told[0].1);
	assert_eq!((status.hibernation_set_up, status.hibernation_why.as_str()), (false, "the image component ended before it answered"));
	// WITHOUT IT, AND WITH THE ONE THAT TOOK ITS PLACE.
	ask(on, 7, |client| client.status());
	bed.pass_time(1);
	assert_eq!(status_in(&answers()[0].1).hibernation_why, "the hibernation image component does not run");
	bed.wait_until(200, "hibernation_service", State::Ready);
	ask(on, 8, |client| client.status());
	bed.pass_time(2);
	let now = answers();
	assert_eq!((now[0].0, status_in(&now[0].1).hibernation_set_up), (8, true));
}

// WHOEVER ASKED HAS GONE: its answer is nobody's, and the next one's question is its own.
#[test]
fn a_question_goes_with_whoever_asked_it() {
	let mut bed = sleeper();
	let (one, other) = (door(&mut bed), door(&mut bed));
	world(|w| w.of("hibernation_service").answers("image", How::In(100)));
	ask(one, 5, |client| client.hibernate(&false, &SleepReason::Requested));
	bed.pass_time(10);
	world(|w| {
		let pid = w.pid("permission_manager").unwrap();
		w.of("permission_manager").asking.clear();
		w.k.close(pid, one);
	});
	bed.pass_time(10);
	ask(other, 6, |client| client.status());
	bed.pass_time(85);
	assert_eq!((answers(), bed.sleeper.running()), (vec![], false));
	bed.pass_time(20);
	let answered = answers();
	assert_eq!((answered.len(), answered[0].0), (1, 6));
	assert_eq!(times("the machine sleeps"), 0);
}

// ASKED WITH THE WORD IN HAND: accepted, and everything it goes through is this transaction's.
#[test]
fn a_hibernation_is_accepted_on_the_components_word() {
	let mut bed = sleeper();
	let on = door(&mut bed);
	world(|w| w.outside.enter = Some(How::Refused(Error::Closed)));
	ask(on, 5, |client| client.hibernate(&false, &SleepReason::Requested));
	bed.pass_time(1);
	assert_eq!(read(&answers()[0].1, |client| client.hibernate(&false, &SleepReason::Requested)).unwrap(), Ok(()));
	bed.wait_for(1_000, |bed| !bed.sleeper.running());
	assert_eq!(record(&mut bed, on).outcome, SleepOutcome::Unwound);
	assert_eq!((times("the machine sleeps"), times("thaw")), (1, 1));
}

// ---- the platform --------------------------------------------------------------------

// A MACHINE WITHOUT ACPI has no platform to prepare, and sleeps whether its ACPI service runs or not.
#[test]
fn a_machine_without_acpi_sleeps_without_it() {
	let mut bed = sleeper();
	let on = door(&mut bed);
	world(|w| w.crash("acpi_service"));
	bed.pass_time(20);
	assert_eq!(suspend(&mut bed, on, SleepState::Idle), Ok(()));
	bed.wait_for(1_000, |bed| !bed.sleeper.running());
	assert_eq!((times("the machine sleeps"), times("acpi_service prepare")), (1, 0));
	assert_eq!(record(&mut bed, on).outcome, SleepOutcome::Resumed);
}

fn with_acpi() -> (Bed, u64) {
	world(|w| {
		w.acpi = true;
		w.k.sleep_states = 1 << SLEEP_STATE_IDLE | 1 << SLEEP_STATE_RAM;
	});
	let mut bed = up();
	let on = door(&mut bed);
	(bed, on)
}

// ONE WITH ACPI IS PREPARED FIRST AND WOKEN AFTER; and while its service is being replaced no sleep is accepted.
#[test]
fn a_machine_with_acpi_is_prepared_first() {
	let (mut bed, on) = with_acpi();
	assert_eq!(suspend(&mut bed, on, SleepState::Ram), Ok(()));
	bed.wait_for(1_000, |bed| !bed.sleeper.running());
	assert_eq!((times("acpi_service prepare"), times("the machine sleeps"), times("acpi_service wake")), (1, 1, 1));
	// BETWEEN TWO INSTANCES, AND BEFORE THE NEXT ONE IS UP.
	world(|w| {
		w.once("acpi_service", Script::reports(Report::In(100)));
		w.crash("acpi_service");
	});
	bed.pass_time(20);
	assert_eq!(suspend(&mut bed, on, SleepState::Ram), Err(Error::Again));
	assert_eq!(suspend(&mut bed, on, SleepState::Idle), Err(Error::Again));
	bed.wait_until(200, "acpi_service", State::Starting);
	bed.pass_time(20);
	assert_eq!(suspend(&mut bed, on, SleepState::Ram), Err(Error::Again));
	bed.wait_until(200, "acpi_service", State::Ready);
	assert_eq!(suspend(&mut bed, on, SleepState::Ram), Ok(()));
	bed.wait_for(1_000, |bed| !bed.sleeper.running());
	assert_eq!((times("acpi_service prepare"), times("the machine sleeps")), (2, 2));
}

// LOST BETWEEN THE ACCEPTANCE AND ITS STEP: the machine does not sleep, what was done is undone, and the service is started
// again only then.
#[test]
fn a_platform_lost_on_the_way_stops_the_sleep() {
	let (mut bed, on) = with_acpi();
	world(|w| w.of("process_service").answers("freeze", How::In(200)));
	assert_eq!(suspend(&mut bed, on, SleepState::Ram), Ok(()));
	bed.wait_for(100, |_| times("freeze") == 1);
	let launched = times("launch acpi_service");
	world(|w| w.crash("acpi_service"));
	bed.pass_time(150);
	assert_eq!(times("launch acpi_service"), launched, "it was started in the middle of the sleep");
	bed.wait_for(1_000, |bed| !bed.sleeper.running());
	assert_eq!((times("the machine sleeps"), times("thaw"), times("device_manager resume")), (0, 1, 1));
	let record = record(&mut bed, on);
	assert_eq!((record.outcome, record.who.as_str()), (SleepOutcome::Unwound, "acpi_service"));
	bed.wait_until(100, "acpi_service", State::Ready);
	// AND ONE THAT DIED OVER ITS OWN STEP.
	world(|w| w.of("process_service").answers("freeze", How::Now));
	world(|w| w.of("acpi_service").answers("prepare", How::Never));
	assert_eq!(suspend(&mut bed, on, SleepState::Ram), Ok(()));
	bed.wait_for(100, |_| times("acpi_service prepare") == 1);
	world(|w| w.crash("acpi_service"));
	bed.wait_for(20, |bed| !bed.sleeper.running());
	assert_eq!((times("the machine sleeps"), times("thaw")), (0, 2));
}
