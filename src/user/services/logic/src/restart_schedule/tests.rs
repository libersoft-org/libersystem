use super::*;
use crate::restart_policy::{Attempts, Kind};
use alloc::vec::Vec;

const SERVICE: Policy = Kind::Service.shipped();
const DRIVER: Policy = Kind::Driver.shipped();

fn due(next: Next) -> u64 {
	match next {
		Next::Attempt { due } => due,
		Next::Over { why, .. } => panic!("over: {why:?}"),
	}
}

#[test]
fn a_service_that_never_comes_up_is_tried_five_times_more_with_growing_waits() {
	let mut streak = Streak::new();
	let (mut now, mut waits) = (1000, Vec::new());
	loop {
		streak.fail(&SERVICE, now);
		match streak.next(&SERVICE, Class::Transient, true) {
			Next::Attempt { due } => {
				waits.push(due - now);
				now = due;
				streak.charge();
			}
			Next::Over { why, then } => {
				assert_eq!((why, then), (Over::Spent, Then::Stop));
				break;
			}
		}
	}
	assert_eq!(waits, [100, 200, 400, 800, 1600]);
}

#[test]
fn a_driver_is_bound_three_times_with_two_waits() {
	let mut streak = Streak::new();
	let mut waits = Vec::new();
	streak.charge();
	streak.fail(&DRIVER, 500);
	while let Next::Attempt { due } = streak.next(&DRIVER, Class::Transient, true) {
		waits.push(due - 500);
		streak.charge();
		streak.fail(&DRIVER, 500);
	}
	assert_eq!(waits, [10, 20]);
	assert_eq!(streak.spent(&DRIVER, 500), 3);
}

#[test]
fn coming_up_and_dying_soon_after_is_the_same_run() {
	let mut streak = Streak::new();
	streak.fail(&SERVICE, 0);
	streak.charge();
	streak.up(200);
	assert_eq!(streak.fail(&SERVICE, 200 + SERVICE.reset_ticks() - 1), 2);
	assert_eq!(streak.spent(&SERVICE, 200 + SERVICE.reset_ticks()), 1);
}

#[test]
fn a_healthy_interval_starts_a_fresh_run() {
	let mut streak = Streak::new();
	streak.fail(&SERVICE, 0);
	streak.charge();
	streak.up(200);
	let well = 200 + SERVICE.reset_ticks();
	assert_eq!((streak.spent(&SERVICE, well - 1), streak.spent(&SERVICE, well)), (1, 0));
	assert_eq!(streak.fail(&SERVICE, well), 1);
	assert_eq!(due(streak.next(&SERVICE, Class::Transient, true)), well + 100);
}

#[test]
fn an_end_that_is_no_failure_keeps_what_was_spent_and_where_the_waits_are() {
	let mut streak = Streak::new();
	streak.charge();
	streak.fail(&DRIVER, 0);
	streak.charge();
	streak.fail(&DRIVER, 100);
	streak.up(200);
	streak.down(&DRIVER, 300);
	assert_eq!((streak.spent(&DRIVER, u64::MAX), streak.failures(&DRIVER, u64::MAX)), (2, 2), "the time it is not up is no healthy time");
	assert_eq!(streak.due(&DRIVER), 100 + 20);
	streak.up(400);
	streak.down(&DRIVER, 400 + DRIVER.reset_ticks());
	assert_eq!(streak, Streak::new(), "well for long enough before it was asked to stop");
}

#[test]
fn it_is_well_a_whole_interval_after_it_came_up_and_never_while_it_is_down() {
	let mut streak = Streak::new();
	assert_eq!(streak.healthy_at(&SERVICE), None);
	streak.up(700);
	assert_eq!(streak.healthy_at(&SERVICE), Some(700 + SERVICE.reset_ticks()));
	streak.fail(&SERVICE, 800);
	assert_eq!(streak.healthy_at(&SERVICE), None);
	streak.up(u64::MAX - 1);
	assert_eq!(streak.healthy_at(&SERVICE), Some(u64::MAX));
}

#[test]
fn a_longer_healthy_interval_applies_to_the_time_already_up() {
	let mut streak = Streak::new();
	streak.fail(&SERVICE, 0);
	streak.charge();
	streak.up(0);
	let longer = Policy { reset_after: 2 * SERVICE.reset_after, ..SERVICE };
	let at = SERVICE.reset_ticks();
	assert_eq!((streak.spent(&SERVICE, at), streak.spent(&longer, at)), (0, 1));
}

#[test]
fn a_changed_delay_moves_a_wait_from_the_failure_it_follows() {
	let mut streak = Streak::new();
	streak.fail(&SERVICE, 1000);
	streak.charge();
	streak.fail(&SERVICE, 2000);
	assert_eq!(due(streak.next(&SERVICE, Class::Transient, true)), 2200);
	let slower = Policy { delay: 4000, ..SERVICE };
	assert_eq!(due(streak.next(&slower, Class::Transient, true)), 2800, "still the second wait");
}

#[test]
fn a_lowered_limit_ends_a_wait_already_due() {
	let mut streak = Streak::new();
	streak.fail(&SERVICE, 1000);
	streak.charge();
	streak.fail(&SERVICE, 2000);
	let one = Policy { attempts: Attempts::Finite(1), then: Then::Reboot, ..SERVICE };
	assert_eq!(streak.next(&one, Class::Transient, true), Next::Over { why: Over::Spent, then: Then::Reboot });
}

#[test]
fn unlimited_stays_eligible_at_the_end_of_the_count() {
	let endless = Policy { attempts: Attempts::Unlimited, ..SERVICE };
	let mut streak = Streak { spent: u32::MAX, failures: u32::MAX, failed_at: 0, up_since: None };
	streak.charge();
	assert_eq!(streak.fail(&endless, 7), u32::MAX);
	assert_eq!(due(streak.next(&endless, Class::Transient, true)), 7 + 6000);
}

#[test]
fn a_permanent_failure_and_a_start_that_cannot_be_repeated_are_over_at_once() {
	let mut streak = Streak::new();
	streak.fail(&SERVICE, 0);
	assert_eq!(streak.next(&SERVICE, Class::Permanent, true), Next::Over { why: Over::Permanent, then: Then::Stop });
	assert_eq!(streak.next(&SERVICE, Class::Transient, false), Next::Over { why: Over::Once, then: Then::Stop });
}

#[test]
fn a_run_is_said_at_the_first_failure_and_each_doubling() {
	assert_eq!((1..=20).filter(|failures| said(*failures)).collect::<Vec<_>>(), [1, 2, 4, 8, 16]);
}
