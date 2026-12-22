//! What the journal is told: each event once or not at all, and nothing else held up for it.

use super::*;

/// How often the journal holds that `event` happened to `source`.
fn kept(source: &str, event: &str) -> usize {
	world(|w| w.journal.iter().filter(|(from, what)| from == source && what == event).count())
}

#[test]
fn each_event_is_written_once() {
	let mut bed = up();
	bed.pass_time(5);
	assert_eq!((kept("camera_service", "online"), times("log_service mint journal")), (1, 1));
	world(|w| w.crash("camera_service"));
	bed.pass_time(200);
	assert_eq!((kept("camera_service", "crashed"), kept("camera_service", "restarted")), (1, 1));
	assert_eq!(times("log_service mint journal"), 1);
}

// NO ROOM ON THE CONNECTION, and more happens than the queue holds: the retry goes on in its time, what waited too long is
// gone, and what happens after there is room again is written - once.
#[test]
fn a_journal_that_takes_nothing_holds_nothing_up() {
	let mut bed = up();
	bed.pass_time(5);
	let held = bed.handles();
	world(|w| {
		w.stall("log_service", "journal", true);
		w.crash("camera_service");
	});
	bed.wait_until(5, "camera_service", State::Waiting);
	for _ in 0..100 {
		bed.record_event(b"a scenario", b"too much");
	}
	bed.wait_until(105, "camera_service", State::Ready);
	assert!(all("launch camera_service")[1] - last("crash camera_service") <= 102);
	bed.pass_time(600);
	assert_eq!((kept("a scenario", "too much"), kept("camera_service", "crashed")), (0, 0));
	// THE CONNECTION THE WRITE WAITED ON went with it, and another was asked for.
	assert_eq!((times("log_service mint journal"), bed.handles()), (2, held));
	bed.record_event(b"a scenario", b"heard again");
	bed.pass_time(5);
	assert_eq!(kept("a scenario", "heard again"), 1);
}

// THE CONNECTION COMES AFTER IT WAS GIVEN UP ON: it is closed, one is asked for again, and only then.
#[test]
fn a_late_connection_is_not_used() {
	world(|w| w.once("log_service", Script::asked("mint journal", How::In(700))));
	let mut bed = up();
	let first = last("log_service mint journal");
	bed.pass_time(690 - (clock() - first));
	assert_eq!(times("log_service mint journal"), 1);
	let held = bed.handles();
	world(|w| w.of("log_service").answers("mint journal", How::Now));
	bed.pass_time(20);
	// WHAT THE BOOT HAD TO SAY WAITED TOO LONG.
	assert_eq!((times("log_service mint journal"), kept("camera_service", "online")), (2, 0));
	assert_eq!(bed.handles(), held + 1);
	world(|w| w.crash("camera_service"));
	bed.pass_time(5);
	assert_eq!(kept("camera_service", "crashed"), 1);
}

// REFUSED, AND ASKED FOR AGAIN a second later, with everything that was to be written still waiting.
#[test]
fn a_refused_connection_is_asked_for_again() {
	world(|w| w.once("log_service", Script::asked("mint journal", How::Refused(Error::Again))));
	let mut bed = up();
	assert_eq!(world(|w| w.journal.len()), 0);
	world(|w| w.of("log_service").answers("mint journal", How::Now));
	bed.pass_time(110);
	let asked = all("log_service mint journal");
	assert!(asked.windows(2).all(|pair| pair[1] - pair[0] == 100), "{asked:?}");
	assert_eq!(kept("camera_service", "online"), 1);
}

// WRITTEN, AND THE ANSWER COMES TOO LATE: it is not written again, its answer is not taken for the next one's, and what
// comes after goes over a connection of its own.
#[test]
fn a_write_acknowledged_too_late_is_not_made_again() {
	let mut bed = up();
	bed.pass_time(5);
	world(|w| {
		w.of("log_service").answers("record", How::In(600));
		w.crash("camera_service");
	});
	bed.wait_until(5, "camera_service", State::Waiting);
	bed.wait_until(110, "camera_service", State::Ready);
	assert!(all("launch camera_service")[1] - last("crash camera_service") <= 102);
	bed.pass_time(300);
	assert_eq!((kept("camera_service", "crashed"), kept("camera_service", "restarted")), (1, 0));
	world(|w| w.of("log_service").answers("record", How::Now));
	bed.pass_time(110);
	assert_eq!((times("log_service mint journal"), kept("camera_service", "restarted")), (2, 1));
	bed.pass_time(200);
	assert_eq!(kept("camera_service", "crashed"), 1);
	bed.record_event(b"a scenario", b"afterwards");
	bed.pass_time(5);
	assert_eq!((kept("a scenario", "afterwards"), times("log_service mint journal")), (1, 2));
}

// NOBODY ANSWERS WHILE THE MACHINE GOES DOWN: the journal gets its half second for each service that ends, and no more.
#[test]
fn a_silent_journal_does_not_keep_the_machine_up() {
	let mut bed = up();
	bed.pass_time(5);
	world(|w| {
		w.of("log_service").answers("record", How::Never);
		w.ask_role("shell", "ADMIN", b"!reboot");
	});
	bed.pass_time(5);
	assert_eq!((times("reboot"), times("flush")), (1, 1));
	assert!(last("reboot") - all("bmc_service shutdown notice")[0] <= 100);
}
