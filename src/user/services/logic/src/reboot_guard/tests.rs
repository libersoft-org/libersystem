use super::*;

const NOW: u64 = 1000;

fn recorded(stored: Answer) -> Guard {
	let mut guard = Guard::new();
	assert_eq!(guard.ask(NOW, true, false), Some(Ask::Read));
	guard.answered(stored, NOW);
	let Some(Ask::Write(_)) = guard.ask(NOW, true, false) else { panic!("nothing was written") };
	guard.answered(Answer::Written, NOW);
	guard
}

#[test]
fn nothing_is_asked_and_nothing_permitted_where_it_would_not_be_on_a_disk() {
	let mut guard = Guard::new();
	assert_eq!(guard.ask(NOW, false, true), None);
	assert!(guard.permits().is_err());
	assert_eq!(guard.recorded(), None);
}

#[test]
fn a_boot_is_recorded_once_and_permits_from_the_acknowledgement() {
	let mut guard = Guard::new();
	assert_eq!(guard.ask(NOW, true, false), Some(Ask::Read));
	assert_eq!(guard.ask(NOW, true, false), None, "one question at a time");
	guard.answered(Answer::Missing, NOW);
	assert_eq!(guard.ask(NOW, true, false), Some(Ask::Write(1)));
	assert!(guard.permits().is_err(), "sent is not recorded");
	guard.answered(Answer::Written, NOW);
	assert_eq!(guard.permits(), Ok(()));
	assert_eq!(guard.ask(NOW + 100_000, true, false), None, "and never again in this boot");
}

#[test]
fn the_fourth_boot_in_a_row_does_not_restart() {
	for (stored, count, permitted) in [("0", 1, true), ("2", 3, true), ("3", 4, false), ("4294967295", u32::MAX, false)] {
		let guard = recorded(Answer::Value(String::from(stored)));
		assert_eq!(guard.recorded(), Some(count));
		assert_eq!(guard.permits().is_ok(), permitted, "{stored}");
	}
}

#[test]
fn a_failed_read_is_tried_again_and_writes_nothing_meanwhile() {
	let mut guard = Guard::new();
	guard.ask(NOW, true, false);
	guard.answered(Answer::Refused, NOW);
	assert_eq!(guard.ask(NOW, true, false), None);
	assert!(guard.permits().is_err());
	assert_eq!(guard.ask(guard.wake_at(), true, false), Some(Ask::Read));
	guard.answered(Answer::Value(String::from("3")), NOW);
	assert_eq!(guard.ask(NOW, true, false), Some(Ask::Write(4)));
}

#[test]
fn a_count_that_is_not_one_is_left_alone() {
	let mut guard = Guard::new();
	guard.ask(NOW, true, false);
	guard.answered(Answer::Value(String::from("many")), NOW);
	assert_eq!(guard.ask(u64::MAX, true, true), None);
	assert!(guard.permits().is_err());
}

#[test]
fn an_increment_whose_outcome_is_not_known_ends_it_for_this_boot() {
	let mut guard = Guard::new();
	guard.ask(NOW, true, false);
	guard.answered(Answer::Missing, NOW);
	guard.ask(NOW, true, false);
	guard.answered(Answer::Uncertain, NOW);
	assert!(guard.permits().is_err());
	guard.answered(Answer::Written, NOW);
	assert!(guard.permits().is_err(), "a late acknowledgement does not turn it on");
	assert_eq!(guard.ask(u64::MAX, true, true), None, "and it is not written again");
}

#[test]
fn a_refused_increment_wrote_nothing_and_is_made_later() {
	let mut guard = Guard::new();
	guard.ask(NOW, true, false);
	guard.answered(Answer::Value(String::from("1")), NOW);
	guard.ask(NOW, true, false);
	guard.answered(Answer::Refused, NOW);
	assert_eq!(guard.ask(NOW, true, false), None);
	assert_eq!(guard.ask(guard.wake_at(), true, false), Some(Ask::Write(2)));
}

#[test]
fn health_clears_the_count_when_the_clear_is_acknowledged() {
	let mut guard = recorded(Answer::Value(String::from("3")));
	assert!(guard.permits().is_err());
	assert_eq!(guard.ask(NOW, true, true), Some(Ask::Write(0)));
	assert_eq!(guard.recorded(), Some(4), "not before it is");
	guard.answered(Answer::Written, NOW);
	assert_eq!(guard.recorded(), Some(0));
	assert_eq!(guard.permits(), Ok(()));
	assert_eq!(guard.ask(u64::MAX, true, true), None);
}

#[test]
fn a_clear_whose_outcome_is_not_known_keeps_the_count_and_is_not_repeated() {
	let mut guard = recorded(Answer::Value(String::from("3")));
	guard.ask(NOW, true, true);
	guard.answered(Answer::Uncertain, NOW);
	assert_eq!(guard.recorded(), Some(4));
	assert!(guard.permits().is_err());
	assert_eq!(guard.ask(u64::MAX, true, true), None);
	guard.answered(Answer::Written, NOW);
	assert_eq!(guard.recorded(), Some(4), "a late answer changes nothing");
}

#[test]
fn a_clear_that_was_never_sent_is_sent_later() {
	let mut guard = recorded(Answer::Missing);
	guard.ask(NOW, true, true);
	guard.answered(Answer::Refused, NOW);
	assert_eq!(guard.recorded(), Some(1));
	assert_eq!(guard.ask(NOW, true, true), None);
	assert_eq!(guard.ask(guard.wake_at(), true, true), Some(Ask::Write(0)));
}
