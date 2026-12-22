// THE TABLE IS THE TEST. Every edge it allows is walked, and a sample of what it does not is refused
// - because "enforced rather than implied" is a claim about the edges that are NOT there, and a test
// that only walks the legal ones would pass against a function that returns true for everything.

use super::*;

const EVERY_STATE: [BindingState; 9] = [
	BindingState::Unbound,
	BindingState::DependencyPending,
	BindingState::Disabled,
	BindingState::Binding,
	BindingState::Online,
	BindingState::Stopping,
	BindingState::Backoff,
	BindingState::Failed,
	BindingState::Quarantined,
];

// The table, written out a second time and independently, so this test disagrees with the
// implementation rather than restating it.
const LEGAL: [(BindingState, BindingState); 28] = [
	(BindingState::Unbound, BindingState::Binding),
	(BindingState::Binding, BindingState::Online),
	(BindingState::Binding, BindingState::Backoff),
	(BindingState::Binding, BindingState::Failed),
	(BindingState::Binding, BindingState::Stopping),
	(BindingState::Online, BindingState::Stopping),
	(BindingState::Stopping, BindingState::Backoff),
	(BindingState::Stopping, BindingState::Failed),
	(BindingState::Stopping, BindingState::Quarantined),
	// A bind that READS the device as already quarantined adopts that fact. It took no claim, so
	// `Failed`/`teardown-unconfirmed` - which is where the refused move used to leave it - describes
	// an attempt that tore something down badly, and this one tore nothing down at all.
	(BindingState::Binding, BindingState::Quarantined),
	(BindingState::Backoff, BindingState::Binding),
	(BindingState::Backoff, BindingState::Failed),
	(BindingState::Failed, BindingState::Binding),
	// P02M0164's, added by the milestone that first gave a node something to wait for.
	(BindingState::Unbound, BindingState::DependencyPending),
	(BindingState::DependencyPending, BindingState::Binding),
	(BindingState::Binding, BindingState::DependencyPending),
	(BindingState::Backoff, BindingState::DependencyPending),
	(BindingState::Stopping, BindingState::DependencyPending),
	(BindingState::Failed, BindingState::DependencyPending),
	// P02M0166's, added by the milestone where an operator first has a way to reach it.
	(BindingState::Binding, BindingState::Disabled),
	(BindingState::Stopping, BindingState::Disabled),
	(BindingState::Unbound, BindingState::Disabled),
	(BindingState::Backoff, BindingState::Disabled),
	(BindingState::Failed, BindingState::Disabled),
	(BindingState::DependencyPending, BindingState::Disabled),
	(BindingState::Disabled, BindingState::Unbound),
	// A PERMANENT FAILURE THAT HAPPENS BEFORE ANY ATTEMPT. No candidate artifact is on the volume,
	// or the one selected does not declare this build's driver protocol and is refused before the
	// claim. Neither is a driver that ran, and without these edges neither could be recorded at all.
	(BindingState::Unbound, BindingState::Failed),
	(BindingState::DependencyPending, BindingState::Failed),
];

#[test]
fn exactly_the_table_is_legal_and_nothing_else_is() {
	for &from in EVERY_STATE.iter() {
		for &to in EVERY_STATE.iter() {
			let expected = LEGAL.contains(&(from, to));
			assert_eq!(from.may_move_to(to), expected, "{:?} -> {:?}", core::str::from_utf8(from.name()), core::str::from_utf8(to.name()));
		}
	}
}

#[test]
fn a_node_that_never_got_to_attempt_anything_still_records_why() {
	// THE TWO PRE-ATTEMPT FAILURES, which are the ones this table used to have no destination for.
	//
	// `Failed` was reachable only from a state a driver had run in, so recording "every candidate
	// artifact is missing" or "this artifact does not speak our protocol" attempted an edge that did
	// not exist. The move was refused, its answer was discarded, and the served record stayed
	// `Unbound` with no cause - which is the one thing an operator needs to tell a packaging fault
	// from a device nothing has tried yet.
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Failed, Some(FailureCause::DriverMissing)), "a node with nothing on the volume to try records that");
	assert!(record.state == BindingState::Failed, "a pre-attempt failure is terminal");
	assert!(record.failure == Some(FailureCause::DriverMissing), "and the cause with it");

	let mut parked = BindingRecord::new();
	assert!(parked.move_to(BindingState::DependencyPending, None));
	assert!(parked.move_to(BindingState::Failed, Some(FailureCause::ProtocolMismatch)), "the same for a node whose requirements had just arrived");
	assert!(parked.failure == Some(FailureCause::ProtocolMismatch), "and the cause with it");

	// AND IT IS STILL NOT A WAY INTO `Failed` FROM A RUNNING BINDING. `Online -> Failed` would
	// bypass the teardown, which is the reason the edge is absent.
	assert!(!BindingState::Online.may_move_to(BindingState::Failed), "a driver that came up fails through its teardown, never directly");

	// AND THE ORIGINS PRODUCTION ACTUALLY STARTS A CANDIDATE FROM (added 2026-09-03). A candidate is
	// started from an expired `Backoff` and from an operator retry out of `Failed`, and both can
	// reach a pre-attempt refusal - a selected artifact that is not on the volume, a note that does
	// not declare this build's protocol. `record_failure` is what covers all four origins.
	let mut backed_off = BindingRecord::new();
	assert!(backed_off.move_to(BindingState::Binding, None));
	assert!(backed_off.move_to(BindingState::Backoff, Some(FailureCause::SpawnFailed)));
	assert!(backed_off.record_failure(FailureCause::DriverMissing), "a node whose backoff expired onto a missing artifact is recorded, not left parked");
	assert!(backed_off.state == BindingState::Failed, "and it leaves Backoff, where nothing would ever wake it again");
	assert!(backed_off.failure == Some(FailureCause::DriverMissing));

	// FROM `Failed` THE STATE IS ALREADY RIGHT AND ONLY THE CAUSE IS STALE. `Failed -> Failed` is
	// deliberately absent - a state with an edge to itself is one a duplicate event moves - so the
	// cause is restated without a transition.
	let mut already = BindingRecord::new();
	assert!(already.record_failure(FailureCause::SpawnFailed));
	assert!(already.record_failure(FailureCause::ProtocolMismatch), "a fallback candidate refused for its note replaces the cause");
	assert!(already.failure == Some(FailureCause::ProtocolMismatch), "and the node does not keep the previous candidate's reason");
	assert!(!BindingState::Failed.may_move_to(BindingState::Failed), "which is not a self-edge in the table");

	// AND A RUNNING BINDING IS REFUSED, which the caller logs.
	let mut online = BindingRecord::new();
	assert!(online.move_to(BindingState::Binding, None));
	assert!(online.move_to(BindingState::Online, None));
	assert!(!online.record_failure(FailureCause::DriverMissing), "a driver that is running does not become Failed without its teardown");
}

#[test]
fn a_shutdown_asks_everything_that_still_holds_a_device_and_not_only_what_is_online() {
	use crate::{ShutdownStep, shutdown_step, shutdown_stops};
	// THE SAME TRAP AS THE DISABLE BELOW, IN THE OTHER PLACE THAT WALKS THE ACTIVE SET.
	//
	// `stop_all` asked whether the record was `Online`. A crash recovery starts a bind from the
	// standing loop and returns to the central wait with the node in `Binding`, its process spawned,
	// its device claimed and its channel open - and a shutdown arriving there was answered by
	// skipping that node entirely. No `STOP`, no bounded wait, no forced teardown; the manager then
	// acknowledged the shutdown and exited leaving the driver running.
	assert!(shutdown_stops(BindingState::Online, true, false), "a running driver is asked to stop");
	assert!(shutdown_stops(BindingState::Binding, true, false), "and so is one that has taken the device but not reported ready");
	assert!(!shutdown_stops(BindingState::Binding, false, false), "before the claim there is nothing to ask and nothing to give back");
	assert!(BindingState::Binding.may_move_to(BindingState::Stopping), "and the edge that stop needs exists from there");
	// EVERYTHING ELSE HOLDS NOTHING.
	for &state in [
		BindingState::Unbound,
		BindingState::Backoff,
		BindingState::Failed,
		BindingState::DependencyPending,
		BindingState::Stopping,
		BindingState::Quarantined,
		BindingState::Disabled,
	]
	.iter()
	{
		assert!(!shutdown_stops(state, false, false), "{:?} holds no device", core::str::from_utf8(state.name()));
	}
	// AND A PLANNED STOP ALREADY IN FLIGHT IS NEITHER SKIPPED NOR ASKED AGAIN (corrected
	// 2026-09-04). This test used to assert `!shutdown_stops(Stopping, true)` with the reasoning
	// that a teardown under way has already taken the binding. That is true of the FAULT path and
	// false of the planned one, which is the path this case is about: `begin_operator_stop` and
	// `begin_dependency_stop` move the record to `Stopping`, send `STOP` and BORROW the binding,
	// leaving it installed while they wait. So the assertion pinned the very premise that let a
	// shutdown walk past a live driver, and it survived a round because it read as obvious.
	assert!(shutdown_stops(BindingState::Stopping, true, false), "a stop that was sent and not yet answered still holds the device");
	assert_eq!(shutdown_step(BindingState::Stopping, true, false), ShutdownStep::WaitForTheStopAlreadySent, "so the shutdown waits for the answer instead of sending a second STOP");
	assert_eq!(shutdown_step(BindingState::Online, true, false), ShutdownStep::AskItToStop);
	assert_eq!(shutdown_step(BindingState::Binding, true, false), ShutdownStep::AskItToStop);
	assert_eq!(shutdown_step(BindingState::Quarantined, true, false), ShutdownStep::Nothing, "a device nothing confirmed quiet is not asked to stop again");

	// AND A TEARDOWN ALREADY RUNNING IS WAITED OUT RATHER THAN SKIPPED (added 2026-09-04). `advance`
	// takes the binding out of the node when it starts a teardown, so such a node holds no device
	// and the first version of this predicate answered `Nothing` for it - which is how a shutdown
	// came to acknowledge and exit before the two confirmations that say whether the device came
	// back `Free` or has to be quarantined. That outcome is the one M3 asks a shutdown to classify,
	// so it is the one thing it may not walk past.
	assert_eq!(shutdown_step(BindingState::Stopping, false, true), ShutdownStep::WaitForTheTeardownToSettle);
	assert_eq!(shutdown_step(BindingState::Stopping, false, false), ShutdownStep::Nothing, "and a node with neither a binding nor a teardown is genuinely finished");
	assert_eq!(shutdown_step(BindingState::Stopping, true, false), ShutdownStep::WaitForTheStopAlreadySent, "a live binding outranks it: the stop has to be answered before there is a teardown at all");
	// AND A SHUTDOWN DESCRIBES NO NEXT STATE, which is what makes this a traversal rather than a
	// transition table: there is no manager left to read one.
	assert!(crate::StopIntent::Shutdown.confirmed_lands_at(true).is_none());
}

#[test]
fn a_disable_uses_the_teardown_wherever_there_is_one_to_use() {
	use crate::{DisableAction, disable_action};
	// THE THREE CASES, AND THE TWO THAT WERE MISSING.
	//
	// A disable that only relabels the record leaves whatever the node was holding attached to it:
	// a live process and a claimed device for a binding past its claim, and an unresolved teardown
	// for one already stopping. Both are reachable - `begin_bind` installs the binding while the
	// node is still `Binding`, and an operator can disable a device that is already being torn down
	// - and both used to take the direct move.
	assert_eq!(disable_action(BindingState::Online, true, false), DisableAction::StopTheBinding, "a running driver is asked to stop");
	assert_eq!(disable_action(BindingState::Binding, true, false), DisableAction::StopTheBinding, "and so is one that has taken the device but not reported ready");
	assert_eq!(disable_action(BindingState::Binding, false, false), DisableAction::RecordItDirectly, "before the claim there is nothing to give back");
	assert_eq!(disable_action(BindingState::Stopping, true, true), DisableAction::RelandTheTeardown, "a teardown under way is the one that completes");
	// A SECOND DISABLE DOES NOT QUEUE A SECOND TEARDOWN, whatever state the record says: what the
	// node HOLDS is the question, and a teardown in flight answers it.
	assert_eq!(disable_action(BindingState::Online, true, true), DisableAction::RelandTheTeardown);
	for &state in [BindingState::Unbound, BindingState::Backoff, BindingState::Failed, BindingState::DependencyPending].iter() {
		assert!(disable_action(state, false, false) == DisableAction::RecordItDirectly, "{:?} holds nothing", core::str::from_utf8(state.name()));
		assert!(state.may_move_to(BindingState::Disabled), "{:?} has the edge that direct move needs", core::str::from_utf8(state.name()));
	}
	// AND WHERE A RELANDED TEARDOWN GOES. `Stopping -> Disabled` is the edge, and the intent is what
	// selects it.
	assert!(crate::StopIntent::OperatorDisable.confirmed_lands_at(true) == Some(BindingState::Disabled), "an operator's stop lands disabled");
	assert!(BindingState::Stopping.may_move_to(BindingState::Disabled));
}

#[test]
fn an_operators_one_attempt_is_not_turned_back_into_the_automatic_budget() {
	use crate::{Admission, admission};
	// WHILE THE OPERATOR'S CHAIN RUNS, WHAT THE POLICY HAS LEFT IS NOT ASKED ABOUT, in either direction: the grant is
	// there with every automatic attempt spent, and once it is claimed nothing follows it however many are left.
	for within_limit in [false, true] {
		assert_eq!(admission(Some(true), false, within_limit), Some(Admission::Operator));
		assert_eq!(admission(Some(false), false, within_limit), None, "the operator's one attempt is claimed, and there is no second");
	}
	assert_eq!(admission(None, false, true), Some(Admission::Automatic));
	assert_eq!(admission(None, false, false), None);
}

#[test]
fn a_device_lost_to_a_sleep_is_bound_again_however_many_sleeps_the_boot_has() {
	use crate::{Admission, admission, admit_attempt};
	// EVERY ATTEMPT THE POLICY ALLOWS IS SPENT, then ten sleeps that each lose the device: every rebind is admitted, on an
	// account of its own.
	for sleep in 0..10 {
		assert_eq!(admit_attempt(admission(None, true, false), 100, 0, 0), Some(Admission::FreeRebind), "sleep {sleep}'s rebind was refused");
	}
	// NOR IS IT CHARGED WHERE THE POLICY WOULD HAVE ALLOWED ONE.
	assert_eq!(admission(None, true, true), Some(Admission::FreeRebind));
	// A REBIND THAT THEN FAILS is over: what follows it is the policy's to allow.
	assert_eq!(admission(None, false, false), None, "an attempt after the rebind is charged");
	// ONLY THE COUNT IS PASSED OVER. A chain with no time left for a bind has none left for this one either.
	assert_eq!(admit_attempt(admission(None, true, false), 250, 300, 50), None, "a free rebind cannot spend the teardown reserve");
	// AN OPERATOR'S ONE ATTEMPT is neither.
	assert_eq!(admission(Some(true), true, false), Some(Admission::Operator));
}

#[test]
fn no_state_has_an_edge_to_itself_so_a_duplicate_event_changes_nothing() {
	// A DUPLICATE EVENT IS IDEMPOTENT, and it falls out of the table rather than needing a rule of
	// its own: the second arrival of the event that already moved the node is refused like any other
	// illegal transition.
	for &state in EVERY_STATE.iter() {
		assert!(!state.may_move_to(state), "{:?} has an edge to itself", core::str::from_utf8(state.name()));
	}
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	assert!(!record.move_to(BindingState::Binding, None), "the same event twice moves nothing");
	assert!(record.state == BindingState::Binding);
}

#[test]
fn quarantined_is_terminal_for_the_boot() {
	// Its resources are never reused, so there is nowhere for it to go: an edge out would be a
	// device being handed to somebody while its last binding's mappings may still be live.
	for &to in EVERY_STATE.iter() {
		assert!(!BindingState::Quarantined.may_move_to(to), "quarantined moved somewhere");
	}
}

#[test]
fn a_failed_bind_never_lands_back_where_a_bind_begins() {
	// `Unbound` is what INVITES a bind. A failed bind landing there is a bind that immediately
	// happens again with nothing recorded about why the last one did not work.
	//
	// ONE STATE MAY REACH IT, AND IT IS NOT A FAILURE: `Disabled`, on an `enable`. An operator
	// asking for the device back is asking for exactly the bind `Unbound` invites, which is why
	// that is where it lands - and why this test names the exception rather than dropping the rule.
	for &from in EVERY_STATE.iter() {
		if from == BindingState::Disabled {
			assert!(from.may_move_to(BindingState::Unbound), "enable is what takes a node out of Disabled");
			continue;
		}
		assert!(!from.may_move_to(BindingState::Unbound), "something that FAILED can reach Unbound again");
	}
}

#[test]
fn every_cause_answers_whether_it_is_retryable() {
	// A flag some variants leave unset is a flag each call site guesses at. This is the whole list,
	// including the ones that are NOT retryable - the half a table written from memory loses.
	assert!(FailureCause::HandshakeTimeout.retryable());
	assert!(FailureCause::DriverExited.retryable());
	assert!(FailureCause::SpawnFailed.retryable(), "usually a transient shortage");
	assert!(!FailureCause::DriverMissing.retryable());
	assert!(!FailureCause::ProtocolMismatch.retryable());
	assert!(!FailureCause::ClaimRefused.retryable(), "somebody else holds it and waiting changes nothing this controls");
	assert!(!FailureCause::IommuRequired.retryable());
	assert!(!FailureCause::ResourceExhausted.retryable());
}

#[test]
fn a_driver_reported_cause_keeps_the_code_and_reads_retryability_off_it() {
	// "The driver said it failed" without saying what it said is a cause that explains nothing - and
	// the driver's own closed set is the only party that can honestly answer retryability about
	// itself.
	assert!(FailureCause::DriverReported(DriverFailureCode::DeviceNotResponding).retryable());
	assert!(FailureCause::DriverReported(DriverFailureCode::OutOfMemory).retryable());
	assert!(!FailureCause::DriverReported(DriverFailureCode::UnsupportedDevice).retryable());
	assert!(!FailureCause::DriverReported(DriverFailureCode::ResourceUnusable).retryable());
	assert!(!FailureCause::DriverReported(DriverFailureCode::InternalError).retryable());
}

#[test]
fn a_record_that_comes_up_stops_carrying_the_reason_its_last_attempt_failed() {
	// A node that is `Online` carrying an old cause reads as a node that is broken and running.
	let mut record = BindingRecord::new();
	record.move_to(BindingState::Binding, None);
	record.move_to(BindingState::Backoff, Some(FailureCause::SpawnFailed));
	assert!(record.failure == Some(FailureCause::SpawnFailed), "the backoff explains itself");
	record.move_to(BindingState::Binding, None);
	assert!(record.failure.is_none(), "a fresh attempt carries no verdict from the last one");
	record.move_to(BindingState::Online, None);
	assert!(record.failure.is_none());
}

#[test]
fn a_teardown_that_did_not_confirm_ends_at_quarantined_and_never_asks_about_a_retry() {
	// `teardown-unconfirmed` is in neither retryability column because it never reaches the
	// question. Walking it is how that stays true rather than being asserted about a value.
	let mut record = BindingRecord::new();
	record.move_to(BindingState::Binding, None);
	record.move_to(BindingState::Stopping, Some(FailureCause::DriverExited));
	assert!(record.move_to(BindingState::Quarantined, Some(FailureCause::TeardownUnconfirmed)));
	assert!(record.failure == Some(FailureCause::TeardownUnconfirmed));
	assert!(!record.move_to(BindingState::Binding, None), "there is no way out of quarantine");
	assert!(!record.move_to(BindingState::Backoff, None));
}

// ------------------------------------------------------- the fault cases
//
// FIVE SHAPES A BIND CAN GO WRONG IN, each walked end to end rather than argued about.
//
// NOT removal racing a bind: the scan runs once and there is no removal event, so that test could
// only pass by first inventing the mechanism it tests.
//
// What each one asserts is the same three things: where the node ended up, what it says about why,
// and that the path it took was one the table allows - which `move_to` answers by refusing anything
// else, so a walk that returns true at every step IS the assertion that the path is legal.

#[test]
fn a_crash_during_bind_goes_back_through_the_teardown() {
	// THE DEVICE WAS TAKEN, so the only way out is through `Stopping`. Going straight to `Failed`
	// would record a node that never had a device, which is a different story about the same boot.
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	assert!(record.move_to(BindingState::Stopping, Some(FailureCause::DriverExited)));
	assert!(record.move_to(BindingState::Backoff, Some(FailureCause::DriverExited)));
	assert!(record.state == BindingState::Backoff);
	assert!(record.failure == Some(FailureCause::DriverExited));
	assert!(FailureCause::DriverExited.retryable(), "a driver that died before saying anything is worth another attempt");
}

#[test]
fn a_crash_after_online_is_the_same_teardown_from_one_state_further_on() {
	// The difference from a crash during bind is WHERE it starts, and the table has an edge for
	// each: `Binding -> Stopping` and `Online -> Stopping`. What follows is identical, which is the
	// point - a driver that dies is a driver that dies, and the teardown does not care when.
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	assert!(record.move_to(BindingState::Online, None));
	assert!(record.failure == None, "coming up clears the reason the last attempt failed");
	assert!(record.move_to(BindingState::Stopping, Some(FailureCause::DriverExited)));
	assert!(record.move_to(BindingState::Backoff, Some(FailureCause::DriverExited)));
	assert!(record.state == BindingState::Backoff);
}

#[test]
fn an_exit_racing_a_restart_cannot_touch_the_binding_that_replaced_it() {
	// THE CASE THE QUEUE EXISTS FOR. The old driver's exit is queued while its binding is being
	// torn down; by the time anything reads the queue the node holds a NEW binding with a new
	// generation. Its exit is not this binding's exit, and its offer is a capability from a binding
	// that is over.
	let mut queue = BindingQueue::new();
	assert!(queue.push(BindingEvent::Exited { generation: 7 }));
	assert!(queue.push(BindingEvent::Offered { generation: 7 }));
	assert!(queue.push(BindingEvent::Ready { generation: 8 }));
	// Reading as the NEW binding: everything the old one left is dropped, and the first event that
	// comes back is the one that is actually about generation 8.
	assert!(queue.pop(8) == Some(BindingEvent::Ready { generation: 8 }));
	assert!(queue.is_empty(), "the stale events were consumed rather than left to be found later");
}

#[test]
fn a_node_holding_no_binding_finds_nothing_in_its_queue_to_act_on() {
	// Between a teardown and the next attempt a node holds nothing, which is exactly where a dying
	// driver's last events land. Answering them would be acting on a binding that is over.
	let mut queue = BindingQueue::new();
	assert!(queue.push(BindingEvent::Exited { generation: 3 }));
	assert!(queue.push(BindingEvent::TimedOut { generation: 3 }));
	assert!(queue.pop(0) == None);
	assert!(queue.is_empty());
}

#[test]
fn a_full_queue_refuses_the_newest_rather_than_forgetting_its_oldest() {
	// A queue that drops its front to make room is a queue that REORDERS: an exit before a `READY`
	// is a different story from an exit after it, and the story is the whole reason to keep them
	// in order.
	let mut queue = BindingQueue::new();
	for taken in 0..MAX_NODE_EVENTS {
		assert_eq!(queue.room(), MAX_NODE_EVENTS - taken, "what is left is known before a frame is taken for it");
		assert!(queue.push(BindingEvent::Offered { generation: 1 }));
	}
	assert_eq!(queue.room(), 0);
	assert!(!queue.push(BindingEvent::Ready { generation: 1 }), "past the bound is a refusal");
	assert!(queue.len() == MAX_NODE_EVENTS);
	assert!(queue.pop(1) == Some(BindingEvent::Offered { generation: 1 }), "and the oldest is still the oldest");
	assert_eq!(queue.room(), 1);
}

#[test]
fn a_driver_that_never_answers_ends_the_same_way_a_crashed_one_does_and_says_so_differently() {
	// A timeout says nothing about the DEVICE - only that this attempt spent its allowance - so it
	// is retryable like a crash. What differs is what the node says about why, and that difference
	// is the whole reason the cause is carried beside the state.
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	assert!(record.move_to(BindingState::Stopping, Some(FailureCause::HandshakeTimeout)));
	assert!(record.move_to(BindingState::Backoff, Some(FailureCause::HandshakeTimeout)));
	assert!(record.failure == Some(FailureCause::HandshakeTimeout));
	assert!(FailureCause::HandshakeTimeout.retryable());
	assert!(record.failure != Some(FailureCause::DriverExited), "a driver that is still there is not a driver that died");
}

#[test]
fn a_teardown_that_does_not_confirm_outranks_every_retry_the_budget_would_have_allowed() {
	// QUARANTINE OUTRANKS A RETRY, whatever the cause was and however many attempts are left. A
	// device that may still be live is not a device to try again on, and its resources stay charged
	// and out of circulation - which is the one stated exception to "leaves nothing behind".
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	// A retryable cause, and attempts to spare - and it still ends here.
	assert!(record.move_to(BindingState::Stopping, Some(FailureCause::DriverExited)));
	assert!(record.move_to(BindingState::Quarantined, Some(FailureCause::TeardownUnconfirmed)));
	assert!(record.state == BindingState::Quarantined);
	assert!(record.failure == Some(FailureCause::TeardownUnconfirmed));
	for state in EVERY_STATE {
		assert!(!record.state.may_move_to(state), "quarantined is terminal for the boot");
	}
}

// ------------------------------------------------------- identity and generation

#[test]
fn a_rebound_node_keeps_its_function_and_takes_a_new_binding() {
	// THE ONLY PLACE IN THIS SCOPE WHERE A SECOND GENERATION EXISTS, and therefore the only place
	// the pairing can be shown to work at all: nothing rescans, so a rebind after a driver crash is
	// what produces one.
	let first = BindingId::new(0, 4, 0, 1);
	let second = first.rebound(2);
	assert!(first.same_function(second), "a rebind is the same device");
	assert!(first != second, "and it is not the same binding");
	assert!(second.generation == 2);
	assert!(second.bus == 0 && second.dev == 4 && second.func == 0, "the BDF is what survives a rebind");
}

#[test]
fn two_identical_controllers_are_two_identities() {
	// Two functions of one kind differ only in where they are plugged in, which is exactly what the
	// BDF is for. Binding by kind alone cannot tell them apart, and a manager that could not would
	// route the second one's providers to the first.
	let left = BindingId::new(0, 2, 0, 1);
	let right = BindingId::new(0, 3, 0, 1);
	assert!(!left.same_function(right), "same kind, same generation, different function");
	assert!(left != right);
}

#[test]
fn one_function_at_one_generation_is_one_binding_however_it_is_reached() {
	// The identity has no row number in it, so two paths that reach the same function agree without
	// anyone having to map one table's index onto another's.
	let reached_one_way = BindingId::new(0, 9, 0, 5);
	let reached_another = BindingId { bus: 0, dev: 9, func: 0, platform: None, generation: 5 };
	assert!(reached_one_way == reached_another);
}

#[test]
fn a_platform_device_is_never_the_function_at_the_zero_address() {
	// A DEVICE THE FIRMWARE DESCRIBES HAS NO BUS ADDRESS, and its binding's address fields are zero - which is
	// the host bridge's on every PC. It is the same device by its platform number and never by an address.
	let bridge = BindingId::new(0, 0, 0, 1);
	let uart = BindingId::platform(7, 1);
	assert!(!uart.same_function(bridge), "a platform device is not function 00:00.0");
	assert!(uart != bridge);
	assert!(!uart.same_function(BindingId::platform(8, 1)), "two platform devices are two devices");
	let rebound = uart.rebound(2);
	assert!(uart.same_function(rebound) && rebound.platform == Some(7), "a rebind keeps the platform number");
	assert!(uart != rebound, "and is another binding");
}

#[test]
fn providers_hand_off_by_address_then_by_platform_number() {
	// The handoff order is a total one over both kinds: every function by its address, then every platform
	// device by its number - so a platform device's publication never sorts among the functions at 00:00.0.
	let entries = [
		Some(ProviderId::new(BindingId::platform(3, 1), 0, 1)),
		Some(ProviderId::new(BindingId::new(0, 5, 0, 1), 1, 1)),
		Some(ProviderId::new(BindingId::platform(1, 1), 2, 1)),
	];
	assert_eq!(next_handoff_slot(&entries, |_| true, |id| *id), Some(1), "the function first");
	assert_eq!(next_handoff_slot(&entries, |id| id.binding.platform.is_some(), |id| *id), Some(2), "then the lower platform number");
}

#[test]
fn a_reused_provider_slot_is_not_the_provider_that_left_it() {
	// The whole reason a slot carries a generation: a catalogue with a fixed number of slots reuses
	// them, and a consumer holding an id for a withdrawn provider must not find itself talking to
	// whatever took its place.
	let binding = BindingId::new(0, 2, 0, 1);
	let first = ProviderId::new(binding, 3, 1);
	let second = ProviderId::new(binding, 3, 2);
	assert!(first != second, "the same slot, one publication later, is a different provider");
	assert!(first.binding == second.binding && first.slot == second.slot);
}

#[test]
fn two_bindings_of_one_function_publish_distinguishable_providers() {
	// A driver that crashed and was rebound publishes again. Its providers are NOT the ones it
	// published before, because the binding they belong to is over - and the id says so without
	// anyone having to remember to check.
	let before = ProviderId::new(BindingId::new(0, 5, 0, 1), 0, 1);
	let after = ProviderId::new(BindingId::new(0, 5, 0, 2), 0, 1);
	assert!(before != after);
	assert!(before.binding.same_function(after.binding), "same device, and that is the point: only the binding moved");
}

#[test]
fn a_node_waiting_for_a_dependency_has_no_way_back_to_where_a_bind_begins() {
	// `Unbound` is what INVITES a bind. A node waiting for a provider that then goes away is
	// waiting harder, not waiting less, and putting it back at `Unbound` would start a bind that
	// fails for the reason the node is already recording.
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::DependencyPending, None));
	assert!(!record.move_to(BindingState::Unbound, None), "there is no way back to unbound");
	// The only way out is a bind, and only when EVERY requirement is published.
	assert!(record.move_to(BindingState::Binding, None));
}

#[test]
fn every_way_of_learning_a_requirement_is_missing_reaches_the_same_state() {
	// Five different situations, one state - which is what makes it a state rather than five flags.
	for from in [BindingState::Unbound, BindingState::Binding, BindingState::Backoff, BindingState::Stopping, BindingState::Failed] {
		assert!(from.may_move_to(BindingState::DependencyPending), "{:?} must be able to say a requirement is missing", core::str::from_utf8(from.name()).unwrap_or("?"));
	}
	// And `Online` is not one of them: a node that is UP and loses a requirement has a device to
	// quieten, so it goes through the teardown like any other loss.
	assert!(!BindingState::Online.may_move_to(BindingState::DependencyPending));
	assert!(BindingState::Online.may_move_to(BindingState::Stopping));
}

#[test]
fn a_crash_then_a_withdrawal_then_the_backoff_expiry_does_not_bind_on_a_condition_that_is_gone() {
	// THE WALK THAT THE EVENT-DRIVEN VERSION GETS WRONG.
	//
	// Reacting to a withdrawal EVENT while a node sits in `Backoff` is not enough: a node can arrive
	// in `Backoff` from `Stopping` after a crash, and if the requirement went away DURING that
	// teardown the event is spent. So every backoff expiry asks the question again rather than
	// waiting to be told.
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	assert!(record.move_to(BindingState::Online, None));
	assert!(record.move_to(BindingState::Stopping, Some(FailureCause::DriverExited)));
	assert!(record.move_to(BindingState::Backoff, Some(FailureCause::DriverExited)));
	// The expiry re-reads `requires` and finds one gone.
	assert!(record.move_to(BindingState::DependencyPending, None));
	assert!(record.state == BindingState::DependencyPending);
}

#[test]
fn withdrawing_one_provider_is_not_the_driver_failing() {
	// DRIVER READINESS AND PROVIDER READINESS ARE DIFFERENT FACTS, and so are driver failure and
	// provider failure. A controller whose child goes away withdraws that child's provider; it does
	// not report itself failed, and nothing about its binding moves.
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	assert!(record.move_to(BindingState::Online, None));

	let mut queue = BindingQueue::new();
	assert!(queue.push(BindingEvent::Withdrawn { generation: 1, token: 2 }));
	assert!(queue.pop(1) == Some(BindingEvent::Withdrawn { generation: 1, token: 2 }));
	// The record is untouched: a withdrawal is not a transition, which is why it is not in the
	// table. A state machine that moved here would tear down a healthy controller because one of
	// its children left.
	assert!(record.state == BindingState::Online);
	assert!(record.failure.is_none());
}

#[test]
fn a_provider_offered_after_ready_belongs_to_the_same_binding() {
	// A controller reports in and THEN enumerates its bus, so its children's providers arrive after
	// the handshake is over. They carry the same generation, because it is the same binding - which
	// is what lets the manager publish them without any second handshake.
	let mut queue = BindingQueue::new();
	assert!(queue.push(BindingEvent::Ready { generation: 4 }));
	assert!(queue.push(BindingEvent::Offered { generation: 4 }));
	assert!(queue.pop(4) == Some(BindingEvent::Ready { generation: 4 }));
	assert!(queue.pop(4) == Some(BindingEvent::Offered { generation: 4 }), "a late offer is this binding's offer");
}

// ------------------------------------------------------- the catalogue's properties
//
// The catalogue itself lives in DeviceManager, which is a `no_std` binary nobody can drive on a
// host - the same wall M3 and M7 both ran into. What CAN be driven here is the identity arithmetic
// every one of its answers rests on, and that is where the defects would be: a slot reused without
// its generation moving, a provider from a binding that is over mistaken for its replacement, two
// controllers of one kind collapsing into one entry.

#[test]
fn a_provider_added_after_publication_is_a_different_provider_from_one_withdrawn_before_it() {
	// ADDED AND REMOVED AT RUN TIME, which is what a catalogue is for and what four named locals
	// could not express: the second disk's entry is not the first disk's entry with a new handle in
	// it, and a consumer holding an id for the one that left cannot find itself talking to the one
	// that arrived.
	let binding = BindingId::new(0, 6, 0, 1);
	let withdrawn = ProviderId::new(binding, 0, 1);
	let added = ProviderId::new(binding, 0, 2);
	assert!(withdrawn != added, "the slot was reused and the generation says so");

	// And a subscriber that arrives AFTER the second publication is answered with the second, not
	// with a stale first: they are distinguishable by value, so a snapshot cannot return the wrong
	// one by accident.
	let snapshot = [added];
	assert!(!snapshot.contains(&withdrawn));
	assert!(snapshot.contains(&added));
}

#[test]
fn two_controllers_of_one_kind_are_two_entries_and_removing_one_leaves_the_other() {
	// The case the four named locals got wrong by construction: two disks are two providers, and
	// which is which is a property of WHERE they are, not of which driver finished first.
	let first = ProviderId::new(BindingId::new(0, 2, 0, 1), 0, 1);
	let second = ProviderId::new(BindingId::new(0, 6, 0, 1), 1, 2);
	let mut published: [Option<ProviderId>; 2] = [Some(first), Some(second)];
	assert!(published[0] != published[1]);

	// Removing one leaves the other exactly as it was.
	published[0] = None;
	assert!(published[0].is_none());
	assert!(published[1] == Some(second), "withdrawing one provider does not disturb the others");
}

#[test]
fn a_provider_belongs_to_a_binding_and_not_to_a_device() {
	// A driver that crashed and was rebound publishes again; the providers it published BEFORE are
	// not the ones it publishes now, because the binding they belonged to is over. Without the
	// generation on the binding the two would be indistinguishable, and a teardown would withdraw
	// its own replacement's entries.
	let before = ProviderId::new(BindingId::new(0, 9, 0, 1), 0, 1);
	let after = ProviderId::new(BindingId::new(0, 9, 0, 2), 0, 2);
	assert!(before.binding != after.binding, "different bindings");
	assert!(before.binding.same_function(after.binding), "same device");
}

// ------------------------------------------------------- the stop intent

#[test]
fn a_confirmed_teardown_lands_where_the_intent_says_and_not_where_a_fault_would() {
	// THE CASE THE INTENT EXISTS FOR. P02M0162's table sends a confirmed teardown on to `Backoff`
	// and then back to `Binding`, which is right for a driver that died and exactly wrong for one
	// that was asked to stop: the operator stops it and it starts again.
	assert!(StopIntent::Fault.confirmed_lands_at(true) == Some(BindingState::Backoff));
	assert!(StopIntent::Fault.confirmed_lands_at(false) == Some(BindingState::Failed), "no attempts left");
	assert!(StopIntent::DependencyLost.confirmed_lands_at(true) == Some(BindingState::DependencyPending));
	assert!(StopIntent::DependencyLost.confirmed_lands_at(false) == Some(BindingState::DependencyPending), "a lost dependency is not spent by attempts");
	assert!(StopIntent::OperatorDisable.confirmed_lands_at(true) == Some(BindingState::Disabled), "an operator's stop lands disabled, never back at a bind");
	// A shutdown describes NO next state: the manager is going away, so there is no next binding for
	// a state to be about, and entering one nobody will read is a state nobody wrote down.
	assert!(StopIntent::Shutdown.confirmed_lands_at(true).is_none());
	assert!(StopIntent::Shutdown.confirmed_lands_at(false).is_none());
}

#[test]
fn every_intent_reaches_a_state_the_table_allows_from_stopping() {
	// A verdict the table refuses is a node stuck in `Stopping` for ever, which is the shape a
	// state machine defect takes when the two halves are written apart.
	for intent in [StopIntent::Fault, StopIntent::DependencyLost, StopIntent::OperatorDisable] {
		for attempts_left in [true, false] {
			let Some(landed) = intent.confirmed_lands_at(attempts_left) else { continue };
			assert!(BindingState::Stopping.may_move_to(landed), "{:?} is not reachable from stopping", core::str::from_utf8(landed.name()).unwrap_or("?"));
		}
	}
}

#[test]
fn an_unconfirmed_teardown_ignores_the_intent_entirely() {
	// What is unknown is whether the DEVICE is still live, and no intent changes that. Walked
	// rather than asserted about a value: every intent's node ends in the same place.
	for intent in [StopIntent::Fault, StopIntent::DependencyLost, StopIntent::OperatorDisable, StopIntent::Shutdown] {
		let mut record = BindingRecord::new();
		assert!(record.move_to(BindingState::Binding, None));
		assert!(record.move_to(BindingState::Online, None));
		assert!(record.move_to(BindingState::Stopping, Some(FailureCause::DriverExited)));
		// The teardown did not confirm. The intent is not consulted.
		assert!(record.move_to(BindingState::Quarantined, Some(FailureCause::TeardownUnconfirmed)));
		assert!(record.state == BindingState::Quarantined, "{:?} still ends quarantined", core::str::from_utf8(intent.name()).unwrap_or("?"));
	}
}

// ------------------------------------------------------- the races that are reachable
//
// REACHABLE IN THIS TREE, which is what makes it a table and not a wish. A cartesian product of
// every event against every other is a way of never finishing; a named list is a plan.
//
// A DEVICE REMOVED MID-BIND IS NOT ON IT. The scan runs once and no removal event exists, so that
// test could only pass by first inventing the mechanism it tests.

#[test]
fn a_ready_that_arrives_after_the_deadline_does_not_undo_the_timeout() {
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	let timeout = BindingEvent::TimedOut { generation: 31 };
	let ready = BindingEvent::Ready { generation: 31 };
	let decision = reduce_event(record.state, timeout);
	assert!(decision == EventDecision::Admitted { event: timeout, next_state: Some(BindingState::Stopping), cause: Some(FailureCause::HandshakeTimeout), planned_stop: false });
	let EventDecision::Admitted { next_state: Some(next), cause, .. } = decision else { panic!("timeout must end this attempt") };
	assert!(record.move_to(next, cause));
	assert!(reduce_event(record.state, ready) == EventDecision::Refused);
	assert!(record.state == BindingState::Stopping);
	assert!(record.failure == Some(FailureCause::HandshakeTimeout));
	// AND WHAT THE TIMED-OUT ATTEMPT HELD IS GONE, which is the half a state comparison cannot make.
	// The table refusing the late `READY` says nothing about the device, the child or the handles -
	// and "at most one claim owner, no leaked process, handle or counter" is what M7 asks after each
	// race. Driven through the same ledger the fault cases use, so this is the real teardown.
	assert_baseline_after_teardown(&mut attempt_that_reached(0x1000), "a READY after its deadline");
}

#[test]
fn a_crash_between_publish_and_subscribe_withdraws_what_was_published() {
	// A driver that reached `Online` published; a consumer had not yet asked. The binding ending
	// must take the publication with it, or a subscriber arriving next finds a provider whose
	// server is gone - which is a failure nobody can attribute.
	let published = ProviderId::new(BindingId::new(0, 3, 0, 1), 0, 1);
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	assert!(record.move_to(BindingState::Online, None));
	assert!(record.move_to(BindingState::Stopping, Some(FailureCause::DriverExited)));
	// Whatever the catalogue does next, the id it withdraws is THIS binding's - and the next
	// binding's providers are distinguishable from it by the generation.
	let after_rebind = ProviderId::new(BindingId::new(0, 3, 0, 2), 0, 2);
	assert!(published != after_rebind);
	assert!(published.binding.same_function(after_rebind.binding));
	// AND THE BINDING THAT PUBLISHED IT LEAVES NOTHING BEHIND. A stale provider is one half of what
	// M7 asks after this race; the other half is the transaction, and comparing two identities said
	// nothing about it.
	assert_baseline_after_teardown(&mut attempt_that_reached(0x2000), "a crash between publish and subscribe");

	// AND THE CATALOGUE DECISION IS DRIVEN, which "whatever the catalogue does next" was not.
	//
	// The sequence M7 names, in order: a driver publishes, its binding ends before any consumer has
	// subscribed, the device is bound again, and a subscriber arrives. What must be reachable is the
	// REPLACEMENT and nothing else - a subscriber that finds the first generation finds a provider
	// whose server is gone, which is the failure nobody can attribute.
	const KIND: u16 = 7;
	let mut catalogue: Publications<4> = Publications::new();
	assert!(catalogue.publish(published, KIND).is_some(), "the driver published before anyone asked");
	assert!(catalogue.reachable(KIND) == Some(published), "and it is reachable while its binding is live");

	assert_eq!(catalogue.withdraw_binding(published.binding), 1, "the binding's end withdraws what it published");
	assert!(catalogue.reachable(KIND).is_none(), "so a consumer arriving now finds nothing, rather than a server that is gone");
	assert_eq!(catalogue.live(), 0, "and the catalogue is empty, not merely unreachable");

	assert!(catalogue.publish(after_rebind, KIND).is_some(), "the device is bound again and publishes");
	assert!(catalogue.reachable(KIND) == Some(after_rebind), "and the subscriber reaches the REPLACEMENT");
	// THE OLD GENERATION IS NOT REACHABLE BY ITS OWN IDENTITY EITHER. Withdrawing by the previous
	// binding must not take the new one with it - same bus address, different generation.
	assert_eq!(catalogue.withdraw_binding(published.binding), 0, "the previous binding has nothing left to withdraw");
	assert!(catalogue.reachable(KIND) == Some(after_rebind), "and the replacement is untouched by it");

	// AND EVERY PROVIDER THE WITHDRAWAL REMOVES IS HANDED BACK, which is the half the production
	// catalogue got wrong and this model could not see.
	//
	// DeviceManager closes a channel and announces the withdrawal to subscribers PER PROVIDER, over
	// the items the withdrawal collected - and collecting them used to be the caller's, into a `Vec`
	// whose short-allocation path silently kept nothing. Every provider was then removed and closed
	// and no withdrawal was announced, so every subscriber kept metadata for providers that no longer
	// exist. `withdraw_slots_into` is the transfer, here, driven: what comes back must be exactly
	// what was emptied, one to one, and a removal that reports fewer is the defect.
	let function = BindingId::new(0, 9, 0, 5);
	let three = [ProviderId::new(function, 0, 1), ProviderId::new(function, 1, 1), ProviderId::new(function, 2, 1)];
	// One provider of ANOTHER binding, which must survive - a withdrawal that hands back too much is
	// as wrong as one that hands back too little.
	let other = ProviderId::new(BindingId::new(0, 9, 1, 5), 3, 1);
	let mut slots: [Option<ProviderId>; 4] = [Some(three[0]), Some(other), Some(three[1]), Some(three[2])];
	let mut out: [Option<ProviderId>; 4] = [None; 4];
	let gone = super::withdraw_slots_into(&mut slots, function, |id| *id, &mut out).expect("the buffer is as long as the catalogue");
	assert_eq!(gone, 3, "the binding published three and its end withdraws three");
	assert_eq!(out[..gone].iter().flatten().count(), gone, "every slot the withdrawal emptied came back to the caller - one that did not would be closed and never announced");
	for id in three {
		assert!(out[..gone].iter().flatten().any(|held| *held == id), "the withdrawal handed back every provider it emptied");
	}
	assert!(out[gone..].iter().all(Option::is_none), "and nothing past the count was written");
	assert_eq!(slots.iter().flatten().count(), 1, "the other binding's publication is untouched");
	assert!(slots.iter().flatten().all(|held| *held == other), "and it is the one that belongs to the other binding");

	// A BUFFER THAT CANNOT RECEIVE WHAT IS ABOUT TO BE REMOVED REMOVES NOTHING. The alternative is
	// the defect itself: providers emptied with nowhere to carry them to the announcement.
	let mut small: [Option<ProviderId>; 1] = [None];
	let mut again: [Option<ProviderId>; 4] = [Some(three[0]), Some(other), Some(three[1]), Some(three[2])];
	assert!(super::withdraw_slots_into(&mut again, function, |id| *id, &mut small).is_none(), "a short buffer is refused");
	assert_eq!(again.iter().flatten().count(), 4, "and nothing was removed on the refused path");

	// AND WHAT EACH EMPTIED SLOT IS THEN OWED, WHICH IS THE HALF NOTHING REACHED (added 2026-09-02).
	//
	// Everything above proves the SELECTION and the TRANSFER. The two effects that make a withdrawal
	// mean anything - the channel closed and the withdrawal announced - lived in a loop in
	// DeviceManager, so deleting either from that loop's body left this whole test green while a
	// consumer held a channel whose server was gone or a subscriber kept metadata for a publication
	// that no longer exists. `apply_withdrawal` is that loop, and this drives it.
	struct Recorder {
		closed: [Option<ProviderId>; 4],
		announced: [Option<ProviderId>; 4],
		closes: usize,
		announcements: usize,
		// EVERY CLOSE COMES BEFORE ITS OWN ANNOUNCEMENT, recorded as it happens rather than compared
		// afterwards: a consumer told its provider is gone must not then find the channel open.
		order_held: bool,
	}
	impl Recorder {
		fn new() -> Recorder {
			Recorder { closed: [None; 4], announced: [None; 4], closes: 0, announcements: 0, order_held: true }
		}
		fn closed_contains(&self, id: ProviderId) -> bool {
			self.closed.iter().flatten().any(|held| *held == id)
		}
		fn announced_contains(&self, id: ProviderId) -> bool {
			self.announced.iter().flatten().any(|held| *held == id)
		}
	}
	impl super::Withdrawn<ProviderId> for Recorder {
		fn close_channel(&mut self, provider: &ProviderId) {
			self.closed[self.closes] = Some(*provider);
			self.closes += 1;
		}
		fn announce_gone(&mut self, provider: &ProviderId) {
			self.order_held &= self.closes > 0 && self.closed[self.closes - 1] == Some(*provider);
			self.announced[self.announcements] = Some(*provider);
			self.announcements += 1;
		}
	}
	let mut recorder = Recorder::new();
	let applied = super::apply_withdrawal(&out, &mut recorder);
	assert_eq!(applied, gone, "every slot the withdrawal emptied got its effects - one that did not is a provider closed and never announced, or announced and never closed");
	assert_eq!(recorder.closes, gone, "each emptied publication's channel is closed exactly once");
	assert_eq!(recorder.announcements, gone, "and each withdrawal is announced exactly once");
	assert!(recorder.order_held, "the channel is closed BEFORE the withdrawal is announced");
	for id in three {
		assert!(recorder.closed_contains(id), "the channel of every withdrawn provider was closed");
		assert!(recorder.announced_contains(id), "and every withdrawn provider's disappearance was announced");
	}
	assert!(!recorder.announced_contains(other), "the other binding's live publication was neither closed nor announced");

	// AND AN EMPTY WITHDRAWAL OWES NOTHING. A binding with nothing published must not announce a
	// disappearance nobody published, which would tell a subscriber a provider it never saw is gone.
	let mut quiet = Recorder::new();
	let nothing: [Option<ProviderId>; 4] = [None; 4];
	assert_eq!(super::apply_withdrawal(&nothing, &mut quiet), 0, "an empty withdrawal applies nothing");
	assert!(quiet.closes == 0 && quiet.announcements == 0, "and says nothing to anybody");
}

#[test]
fn a_watchdog_expiry_racing_a_clean_exit_reaches_one_verdict_and_not_two() {
	// Both events are about the same binding and both are queued; the queue is what makes them
	// ORDERED rather than simultaneous. Whichever is first decides, and the second finds a record
	// that has already moved - refused by the table, not by a flag somebody has to remember to set.
	let mut queue = BindingQueue::new();
	assert!(queue.push(BindingEvent::Wedged { generation: 1 }));
	assert!(queue.push(BindingEvent::Exited { generation: 1 }));
	assert!(queue.pop(1) == Some(BindingEvent::Wedged { generation: 1 }), "first in, first out");

	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	assert!(record.move_to(BindingState::Online, None));
	assert!(record.move_to(BindingState::Stopping, Some(FailureCause::HandshakeTimeout)));
	// The exit arrives second and finds a node already stopping. `Stopping -> Stopping` is not in
	// the table, so it changes nothing and the verdict stays the one that was reached first.
	assert!(!record.move_to(BindingState::Stopping, Some(FailureCause::DriverExited)));
	assert!(record.failure == Some(FailureCause::HandshakeTimeout), "the first verdict stands");
	// ONE VERDICT IS ALSO ONE TEARDOWN. Two events about one binding must not run two rollbacks -
	// the second would close handles the first already gave back and release a claim twice.
	let mut held = attempt_that_reached(0x3000);
	assert_baseline_after_teardown(&mut held, "a watchdog expiry racing a clean exit");
	// The second event arrives and finds a ledger with nothing in it: the rollback is idempotent
	// because it is empty, not because somebody remembered a flag.
	let mut ledger = free_ledger();
	let mut again = held.begin_teardown(&mut ledger);
	assert_eq!(ledger.closed_n, 0, "a second teardown of the same attempt closes nothing");
	assert_eq!(ledger.released_n, 0, "and releases nothing");
	assert_eq!(again.settle(&mut ledger, 0, 100), Some(Settled::Free));
	assert_eq!(ledger.domains_n, 0, "and kills no Domain a second time");
}

#[test]
fn a_manager_restart_with_drivers_still_live_cannot_mistake_them_for_a_fresh_binding() {
	// The reconstruction's race. A new manager arrives while the old drivers are still being torn
	// down; every event still coming from them carries the OLD generation, and the node it would
	// belong to holds a new one or none at all.
	let mut queue = BindingQueue::new();
	assert!(queue.push(BindingEvent::Ready { generation: 1 }));
	assert!(queue.push(BindingEvent::Offered { generation: 1 }));
	// A node with no binding - which is what a fresh manager's node looks like - drains them all.
	assert!(queue.pop(0).is_none());
	assert!(queue.is_empty(), "nothing from the previous manager's binding survives to be acted on");
	// AND THE OLD BINDING'S RESOURCES ARE GIVEN BACK BY WHOEVER TEARS IT DOWN. Draining the events
	// is what stops a new manager ACTING on them; it is not what returns the device, and a test that
	// stopped at the drain would have said the race was safe while a claim was still held.
	assert_baseline_after_teardown(&mut attempt_that_reached(0x4000), "a manager restart with drivers still live");
}

#[test]
fn a_stopped_that_arrives_after_the_deadline_does_not_turn_a_forced_teardown_back_into_a_clean_one() {
	// THE ONE THE MILESTONE NAMES EXPLICITLY. Once the forced path has been entered the outcome is
	// decided; a late answer is recorded as late and changes nothing, because the alternative is a
	// report that says a driver flushed when the manager had already stopped waiting.
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	assert!(record.move_to(BindingState::Online, None));
	// The stop deadline expired: the teardown is forced, and it did not confirm.
	assert!(record.move_to(BindingState::Stopping, Some(FailureCause::HandshakeTimeout)));
	assert!(record.move_to(BindingState::Quarantined, Some(FailureCause::TeardownUnconfirmed)));
	// `STOPPED` arrives now. There is no edge out of quarantine at all, so it cannot be read as a
	// clean flush - and the cause the record carries still says what actually happened.
	assert!(!record.move_to(BindingState::Backoff, Some(FailureCause::DriverExited)));
	assert!(!record.move_to(BindingState::Failed, Some(FailureCause::DriverExited)));
	assert!(record.failure == Some(FailureCause::TeardownUnconfirmed), "the report still says the teardown was not confirmed");
	// AND AN UNCONFIRMED TEARDOWN STILL GIVES BACK EVERY HANDLE - what it does NOT give back is the
	// DEVICE. That distinction is the whole of `Quarantined`: the frames, vectors and grants stay
	// charged because something may still be writing to them, and the manager's own handles are not
	// among them. A test that only read the record could not tell the two apart.
	let mut held = attempt_that_reached(0x5000);
	let mut ledger = Ledger::new(None);
	let mut pending = held.begin_teardown(&mut ledger);
	assert_eq!(pending.settle(&mut ledger, 100, 100), Some(Settled::Unconfirmed), "the deadline passed with no confirmation");
	assert!(ledger.closed_once(0x5000 + 1), "the process handle is closed even so");
	assert!(ledger.closed_once(0x5000 + 2), "and the manager's end of the bootstrap channel");
	assert_eq!(&ledger.domains[..ledger.domains_n], &[0x5000], "and the Domain is killed exactly once");
}

// THE THREE BEHAVIOURS THE DEFINITION OF DONE ASKS FOR, COMPOSED RATHER THAN CHECKED ONE RULE AT A
// TIME.
//
// The test below drives each rule on its own, and that is not the same claim: what the milestone
// asks is that a live `select` SURVIVES until the next bind, that a retry through a still-missing
// requirement lands with EXACTLY ONE attempt, and that policy on a quarantined node changes nothing.
// Each of those is a sequence of two or three rules meeting, and every one of them has been wrong at
// a seam rather than inside a rule: the cursor comparison `select` relied on worked only for a
// higher index, and the park that follows a retry reset the counter the retry had just set.
#[test]
fn a_selection_and_a_granted_attempt_survive_the_sequences_that_used_to_spend_them() {
	use super::{Admission, BindingState, RetryVerdict, admission, admit_attempt, cursor_after_an_attempt, cursor_for_a_retry, decide_retry, selected_candidate};
	let names: [&[u8]; 3] = [b"virtio_gpu", b"vga", b"bochs"];

	// A LIVE `select` LEAVES THE RUNNING BINDING RUNNING AND TAKES EFFECT AT THE NEXT BIND.
	//
	// Entry 0 is running; the operator selects entry 1, which moves the cursor and raises the flag.
	// Nothing about the record changes - `select` is not in the disable path at all - and when the
	// running binding ends, the cursor stays where the operator put it instead of advancing past
	// what ran. That is the whole of "at the next bind", and the comparison this replaced advanced
	// past a selection of entry 0 or of the entry that was running.
	let chosen = selected_candidate(&names, b"vga").expect("a declared candidate");
	let (running, mut cursor, mut pending) = (0usize, chosen, true);
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	assert!(record.move_to(BindingState::Online, None));
	assert!(record.state == BindingState::Online, "a selection does not disturb the binding that is running");
	cursor = cursor_after_an_attempt(running, cursor, pending);
	assert_eq!(cursor, chosen, "the entry the operator chose is where the next bind starts, not the one after what ran");

	// AND IT IS SPENT BY THE BIND IT ASKED FOR, NOT BY THE ONE AFTER IT. `begin_bind` clears the
	// flag when an attempt starts from that entry, so if THAT attempt fails the list advances like
	// any other - a selection that held the cursor for ever would loop the node on one candidate.
	pending = false;
	cursor = cursor_after_an_attempt(chosen, cursor, pending);
	assert_eq!(cursor, chosen + 1, "once the selected candidate has had its bind, the cursor advances like any other");

	// A RETRY THROUGH A STILL-MISSING REQUIREMENT LANDS IN `DependencyPending` WITH EXACTLY ONE
	// ATTEMPT.
	//
	// The node has exhausted its list and is `Failed`. The retry is granted and rewinds the cursor to
	// the operator's choice; the bind it asks for finds a requirement missing and parks. NOTHING RAN,
	// so the grant is still there when the requirement arrives - and it is still one: the park must
	// not turn the operator's single attempt into the automatic ones.
	let mut exhausted = BindingRecord::new();
	assert!(exhausted.move_to(BindingState::Binding, None));
	assert!(exhausted.move_to(BindingState::Failed, Some(FailureCause::DriverMissing)));
	assert_eq!(decide_retry(exhausted.state, false), RetryVerdict::Grant, "a failed binding is what retry is for");
	assert_eq!(cursor_for_a_retry(names.len(), names.len(), Some(chosen)), chosen, "the rewind goes to the operator's choice");
	assert!(exhausted.move_to(BindingState::DependencyPending, None), "the bind the retry asked for finds the requirement missing and parks");
	assert_eq!(admit_attempt(admission(Some(true), false, false), 100, 0, 0), Some(Admission::Operator), "the park did not spend the operator's attempt");
	assert_eq!(admission(Some(false), false, true), None, "and there is exactly one, which is what the operator asked for");
	// AND THE REQUIREMENT ARRIVING IS THE ONLY WAY OUT, onto the one edge the table leaves open.
	assert!(BindingState::DependencyPending.may_move_to(BindingState::Binding));
	assert!(!BindingState::DependencyPending.may_move_to(BindingState::Unbound), "a node waiting for a provider does not go back to where a bind begins");

	// AND ON A QUARANTINED NODE, THE TWO HALVES SEPARATELY. `retry` is refused with that reason -
	// not with a generic busy - and the other three verbs change neither the state nor anything the
	// node is holding, because a quarantine exists exactly where nothing confirmed the device quiet.
	assert_eq!(decide_retry(BindingState::Quarantined, false), RetryVerdict::Quarantined, "and it says which refusal it is");
	let mut quarantined = BindingRecord::new();
	assert!(quarantined.move_to(BindingState::Binding, None));
	assert!(quarantined.move_to(BindingState::Stopping, None));
	assert!(quarantined.move_to(BindingState::Quarantined, None));
	// A `select` on it is a cursor move and nothing else, and `disable`/`enable` reach the record
	// through `disable_action`, which answers `RecordItDirectly` - onto an edge the table does not
	// have, so the move is refused and the state stands.
	let held = cursor_after_an_attempt(0, chosen, true);
	assert_eq!(held, chosen, "a selection is recorded on a quarantined node like any other");
	assert_eq!(crate::disable_action(BindingState::Quarantined, false, false), crate::DisableAction::RecordItDirectly);
	assert!(!BindingState::Quarantined.may_move_to(BindingState::Disabled), "and there is no edge out of quarantine for it to take");
	assert!(!BindingState::Quarantined.may_move_to(BindingState::Unbound), "nor one for an enable");
	assert!(quarantined.state == BindingState::Quarantined, "so the state and everything charged against it stand for this boot");
}

// AN OPERATOR'S `retry` AND `select`, AS RULES RATHER THAN AS A BINARY NOBODY CAN DRIVE.
//
// The `select`, the one-shot `retry` and the quarantine refusal are all required to be under test,
// and until now the only production exercise of any policy verb was a development check that
// disables and re-enables one GPU. What the tests here covered was the transition TABLE - which is a
// different question from what a verb decides to do to a node.
//
// It matters because both of these have been wrong, and both were found by reading rather than by a
// failing test: a retry after exhaustion once handed back the WHOLE automatic budget, because it
// subtracted from a counter that `Step::NextCandidate` had already reset to zero; and a retry once
// rewound the cursor to the registry order rather than to the operator's stored choice.
#[test]
fn an_operator_retry_grants_exactly_one_attempt_and_a_quarantine_refuses_it() {
	use super::{BindingState, RetryVerdict, cursor_for_a_retry, decide_retry, selected_candidate};

	// THE THREE STATES WHERE AN ATTEMPT HAS ENDED WITHOUT A BINDING, and nothing else.
	for (state, name) in [(BindingState::Failed, "Failed"), (BindingState::Backoff, "Backoff"), (BindingState::Unbound, "Unbound")] {
		assert_eq!(decide_retry(state, false), RetryVerdict::Grant, "{name} is a binding that ended without a driver, which is what retry is for");
	}
	// QUARANTINE IS OUT OF REACH FOR THIS BOOT, and it is its OWN answer rather than a busy one: the
	// resources are charged and out of circulation because nothing confirmed the device was quiet,
	// and an operator saying otherwise does not make it so.
	assert_eq!(decide_retry(BindingState::Quarantined, false), RetryVerdict::Quarantined, "a quarantined node refuses a retry, and says which refusal it is");
	// AND EVERY OTHER STATE IS BUSY - a binding in flight, running, stopping, waiting on a provider,
	// or deliberately turned off. A retry on an online node used to open a fresh incident and ask the
	// loop to start a candidate for a device that already had a driver running.
	for (state, name) in [
		(BindingState::Online, "Online"),
		(BindingState::Binding, "Binding"),
		(BindingState::Stopping, "Stopping"),
		(BindingState::DependencyPending, "DependencyPending"),
		(BindingState::Disabled, "Disabled"),
	] {
		assert_eq!(decide_retry(state, false), RetryVerdict::Busy, "{name} has a binding to speak of, so retry is not the verb");
	}
	// THE DEVICE THAT HOLDS THE SYSTEM VOLUME TAKES NO POLICY AT ALL, whatever state it is in.
	assert_eq!(decide_retry(BindingState::Failed, true), RetryVerdict::Refused, "a protected node refuses policy before its state is even consulted");
	assert_eq!(decide_retry(BindingState::Quarantined, true), RetryVerdict::Refused, "and the refusal outranks the quarantine answer");

	// THE CURSOR IS REWOUND ONLY WHEN THERE IS NOTHING LEFT TO TRY. A cursor past the end is how a
	// node records "every candidate has been tried", and a retry that left it there asks the standing
	// loop to start nothing at all - which is the one outcome a policy verb may not produce.
	assert_eq!(cursor_for_a_retry(2, 2, None), 0, "an exhausted cursor rewinds to the registry order when nothing was selected");
	assert_eq!(cursor_for_a_retry(2, 2, Some(1)), 1, "and to the operator's own choice where there is one");
	// A CURSOR THAT IS STILL INSIDE THE LIST IS LEFT ALONE - the node has candidates it has not
	// tried, and rewinding would re-run one it already spent.
	assert_eq!(cursor_for_a_retry(1, 3, Some(0)), 1, "a cursor with entries left is not disturbed by a retry");
	// AND A NODE WITH NO CANDIDATES AT ALL DOES NOT INDEX PAST NOTHING.
	assert_eq!(cursor_for_a_retry(0, 0, None), 0, "a node with no candidates rewinds to zero rather than staying past the end");

	// POLICY NARROWS AND NEVER WIDENS. An artifact the image never declared for this device is
	// refused rather than obeyed, which is the whole point of bounding a preference by the list.
	let names: [&[u8]; 3] = [b"virtio_gpu", b"vga", b"bochs"];
	assert_eq!(selected_candidate(&names, b"vga"), Some(1), "a declared candidate selects its own position");
	assert_eq!(selected_candidate(&names, b"bochs"), Some(2));
	assert_eq!(selected_candidate(&names, b"nvidia"), None, "an artifact this device never declared is not selectable");
	assert_eq!(selected_candidate(&names, b"vg"), None, "and neither is a prefix of one");
	assert_eq!(selected_candidate(&[], b"virtio_gpu"), None, "a device with no candidates selects nothing");
	// AND THE ANSWER IS A CURSOR THE RETRY CAN USE: selecting entry 1 and then exhausting the list
	// brings a retry back to entry 1, which is the operator's choice surviving the exhaustion.
	let chosen = selected_candidate(&names, b"vga").expect("declared");
	assert_eq!(cursor_for_a_retry(names.len(), names.len(), Some(chosen)), chosen, "the selection outlives the exhaustion that follows it");
}

// ONE ATTEMPT THAT REACHED THE FAR SIDE OF A BIND, for a race test to tear down. The numbers are a
// base plus an offset so a failure names which handle was left behind rather than "a handle".
fn attempt_that_reached(base: u64) -> Holdings {
	let mut held = Holdings::new();
	held.domain = base;
	held.process = base + 1;
	held.channel = base + 2;
	held.claim = base + 3;
	held
}

// M7'S POST-RACE BASELINE, asked of the ledger rather than of a state name: at most one claim owner
// (the release happens exactly once), no leaked process, handle or counter (every handle closed
// exactly once), and the Domain killed once, last.
fn assert_baseline_after_teardown(held: &mut Holdings, race: &str) {
	let mut ledger = free_ledger();
	let mut pending = held.begin_teardown(&mut ledger);
	// NOTHING SETTLES ON THE KILL ALONE. The claim answered terminally, so the half that is still
	// outstanding is the child - and that it has to ARRIVE is the property, not a formality: without
	// this line the assertion below fails, which is the teardown refusing to call itself done.
	assert_eq!(pending.settle(&mut ledger, 0, 100), None, "{race}: the exit has not arrived yet");
	pending.note(super::BindingEvent::Exited { generation: 1 });
	assert_eq!(pending.settle(&mut ledger, 0, 100), Some(Settled::Free), "{race}: the device comes back");
	assert_eq!(ledger.released_n, 1, "{race}: the claim is released exactly once - one owner, one release");
	assert!(ledger.closed_once(ledger.released[0]), "{race}: and its handle is closed exactly once");
	assert_eq!(&ledger.killed[..ledger.killed_n], &[held_process(ledger.released[0])], "{race}: the child is signalled once");
	assert_eq!(ledger.domains_n, 1, "{race}: the Domain is killed exactly once");
	// NOTHING IS LEFT NAMED. A ledger that still names a handle is one a second rollback would close
	// twice, and one that named a claim would be a second owner of a device already given back.
	assert_eq!(held.process, 0, "{race}: no process left in the ledger");
	assert_eq!(held.claim, 0, "{race}: no claim left in the ledger");
	assert_eq!(held.domain, 0, "{race}: no Domain left in the ledger");
	assert_eq!(held.resources().len(), 0, "{race}: no resource left in the ledger");
}

// The process handle that goes with a claim handle in `attempt_that_reached`.
fn held_process(claim: u64) -> u64 {
	claim - 2
}

// ------------------------------------------------------- the operator's four verbs

#[test]
fn a_disable_on_a_running_binding_goes_through_the_teardown_and_a_stopped_one_does_not() {
	// The distinction the table is for: there is either a device to quieten or there is not, and a
	// disable that skipped the teardown on a running binding would leave a driver holding hardware
	// nobody is supervising.
	let mut running = BindingRecord::new();
	assert!(running.move_to(BindingState::Binding, None));
	assert!(running.move_to(BindingState::Online, None));
	assert!(!running.move_to(BindingState::Disabled, None), "a running binding has a device to give back first");
	assert!(running.move_to(BindingState::Stopping, None));
	assert!(running.move_to(BindingState::Disabled, None), "and lands disabled once that confirmed");

	// Nothing to tear down: straight there, from every state that has no claim in hand.
	for from in [BindingState::Unbound, BindingState::Backoff, BindingState::Failed, BindingState::DependencyPending] {
		assert!(from.may_move_to(BindingState::Disabled), "a node that holds nothing is disabled directly");
	}
}

#[test]
fn quarantined_is_out_of_reach_of_every_verb_for_this_boot() {
	// Its resources are charged and out of circulation precisely because nothing confirmed the
	// device was quiet, and an operator saying so does not make it so. `disable`, `enable` and
	// `select` are still ACCEPTED as policy - they are about the NEXT bind - but none of them moves
	// this node, and the table is what makes that true rather than a check somebody wrote once.
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	assert!(record.move_to(BindingState::Stopping, Some(FailureCause::DriverExited)));
	assert!(record.move_to(BindingState::Quarantined, Some(FailureCause::TeardownUnconfirmed)));
	for to in EVERY_STATE {
		assert!(!record.state.may_move_to(to), "quarantine has no exit, including for an operator");
	}
}

#[test]
fn hung_and_handshake_timeout_are_two_causes_because_a_reader_acts_on_them_differently() {
	// They were one cause until this milestone had to RENDER them, and "it did not answer" cannot be
	// acted on without knowing whether the driver had ever been up: one is a driver that never
	// started, the other is one that stopped.
	assert!(FailureCause::Hung != FailureCause::HandshakeTimeout);
	assert!(FailureCause::Hung.name() == b"hung");
	assert!(FailureCause::HandshakeTimeout.name() == b"handshake-timeout");
	// Both retryable, and for the same reason: nothing about a driver going quiet says the DEVICE
	// is unusable.
	assert!(FailureCause::Hung.retryable());
	assert!(FailureCause::HandshakeTimeout.retryable());
}

#[test]
fn every_state_and_every_cause_has_exactly_one_name() {
	// One vocabulary, so `lsdev`, the System Graph and the boot log cannot each invent their own.
	// Distinctness is the property: two states sharing a name is a surface that cannot tell them
	// apart, which is what the constant `Running` in the graph was.
	let mut seen: [&[u8]; 9] = [b""; 9];
	for (at, state) in EVERY_STATE.iter().enumerate() {
		let name = state.name();
		assert!(!name.is_empty());
		for earlier in seen.iter().take(at) {
			assert!(*earlier != name, "two states share a name");
		}
		seen[at] = name;
	}
	let causes = [
		FailureCause::DriverMissing,
		FailureCause::ProtocolMismatch,
		FailureCause::ClaimRefused,
		FailureCause::IommuRequired,
		FailureCause::ResourceExhausted,
		FailureCause::SpawnFailed,
		FailureCause::HandshakeTimeout,
		FailureCause::DriverExited,
		FailureCause::DriverReported(DriverFailureCode::InternalError),
		FailureCause::TeardownUnconfirmed,
		FailureCause::Hung,
		FailureCause::ConnectionRefused,
	];
	let mut names: [&[u8]; 12] = [b""; 12];
	for (at, cause) in causes.iter().enumerate() {
		let name = cause.name();
		assert!(!name.is_empty());
		for earlier in names.iter().take(at) {
			assert!(*earlier != name, "two causes share a name");
		}
		names[at] = name;
	}
}

#[test]
fn the_first_incident_is_clamped_by_the_boot_and_a_later_one_is_not() {
	// THE FIRST really does compete with the boot: the kernel's recovery ladder reboots the machine
	// when its window runs out, so a bind that outlasts it is a bind nothing will see the end of.
	let window = 300;
	let share = 3; // a third of the window for one device's bring-up
	// Opening at tick 10 with the boot's deadline at 50: the boot's is sooner, so it wins.
	assert!(IncidentWindow::deadline(window, share, 50, 10) == 50);
	// Opening at tick 10 with the boot's deadline at 500: this incident's own slice is sooner.
	assert!(IncidentWindow::deadline(window, share, 500, 10) == 110);
}

#[test]
fn a_late_initial_bind_reserves_teardown_from_its_clamped_window() {
	// The TCG traffic boot reached its first wait at tick 3174 with deadline 3411 and a reserve
	// of 333: its spendable deadline was already 3078. The reserve had used the nominal 1000-tick
	// incident slice even though the boot had granted less. A late bind must split what it got.
	let opened = 3174;
	let deadline = IncidentWindow::deadline(3000, 3, 3411, opened);
	let reserve = IncidentWindow::teardown_reserve(deadline, opened, 3);
	assert_eq!(deadline, 3411, "the existing absolute boot deadline remains binding");
	assert_eq!(reserve, 79, "teardown keeps its existing one-third share of the granted time");
	assert!(deadline - reserve > opened, "a live clamped incident must retain its handshake share");
	let old_reserve = (3000 / 3) / 3;
	assert!(deadline - old_reserve <= opened, "the historical reserve arithmetic expires this bind before its first wait");

	// An unclamped incident and a later recovery keep exactly the existing full-slice reserve.
	for boot_deadline in [0, 400, 10_000] {
		let deadline = IncidentWindow::deadline(3000, 3, boot_deadline, opened);
		assert_eq!(deadline, opened + 1000);
		assert_eq!(IncidentWindow::teardown_reserve(deadline, opened, 3), 333);
	}
}

#[test]
fn a_recovery_inside_the_boot_window_gets_its_own_slice() {
	// MEASURED ON riscv64, 2026-11-08: the boot's deadline at tick 40209, a suspend to RAM resumed at 39156, and the
	// drivers that did not come back from it rebound at about 39250 - against what was left of the boot.
	let (window, share, boot_deadline, now) = (40_000, 3, 40_209, 39_250);
	assert_eq!(IncidentWindow::opened(Chain::BringUp, window, share, boot_deadline, now), boot_deadline, "a bring-up still competes with the boot");
	let recovery = IncidentWindow::opened(Chain::Recovery, window, share, boot_deadline, now);
	assert_eq!(recovery, now + window / share, "a recovery is of a device the boot already had, and its slice is its own");
	assert_eq!(IncidentWindow::teardown_reserve(recovery, now, share), window / share / share);
	// And once the boot's deadline is behind, the two chains agree.
	assert_eq!(IncidentWindow::opened(Chain::BringUp, window, share, boot_deadline, 50_000), IncidentWindow::opened(Chain::Recovery, window, share, boot_deadline, 50_000));
}

#[test]
fn a_recovery_long_after_the_boot_is_not_born_already_expired() {
	// THE DEFECT THIS ARITHMETIC EXISTS TO PREVENT, and it was live until 2026-08-27: the clamp was
	// unconditional, so an hour after boot every recovery got a deadline in the PAST and every bind
	// failed instantly for arithmetic about a boot that had finished long ago.
	let window = 300;
	let share = 3;
	let boot_deadline = 400; // long gone
	let now = 360_000; // an hour later at 100 ticks a second
	let deadline = IncidentWindow::deadline(window, share, boot_deadline, now);
	assert!(deadline > now, "a recovery must get time it can actually spend");
	assert!(deadline == now + 100, "and its full slice, because nothing is competing with it any more");
}

#[test]
fn a_boot_that_published_no_window_bounds_nothing_by_it() {
	// Zero is "not published", and the manager then falls back to its per-attempt deadline - which
	// is what it did before a window existed, so an old supervisor still starts a new manager.
	assert!(IncidentWindow::deadline(0, 3, 500, 10) == 0);
	assert!(IncidentWindow::deadline(300, 0, 500, 10) == 0);
}

// ------------------------------------------------------------- M7's resource-invariant fault cases
//
// EVERY ONE OF THESE IS A BIND THAT FAILED, AND WHAT IT MAY NOT COST.
//
// The fault cases here used to walk a `BindingRecord` through abstract states: they never
// instantiated the transaction, never failed it at a step, and never asked what was still held - so
// two handles that a real rollback leaked (the driver's end of the bootstrap channel, and every
// resource acquired and not yet sent) were invisible to a suite that passed. The ledger is testable
// now, and a `Closes` that RECORDS rather than acts is what makes "closed exactly once, in this
// order, and nothing left" a thing a machine checks rather than a sentence in a comment.

use super::{Closes, Holdings, Settled};

// What a rollback did, in the order it did it. FIXED ARRAYS, because this crate is `no_std` and a
// test that needed a heap would be a test that could not run where the code does.
const LEDGER_MAX: usize = 16;

struct Ledger {
	killed: [u64; LEDGER_MAX],
	killed_n: usize,
	closed: [u64; LEDGER_MAX],
	closed_n: usize,
	released: [u64; LEDGER_MAX],
	released_n: usize,
	domains: [u64; LEDGER_MAX],
	domains_n: usize,
	// What the release answers. `None` is a release still running - the answer arrives on the claim
	// handle - which is the case the deadline exists for.
	release_answer: Option<u32>,
}

impl Ledger {
	fn new(release_answer: Option<u32>) -> Self {
		Self { killed: [0; LEDGER_MAX], killed_n: 0, closed: [0; LEDGER_MAX], closed_n: 0, released: [0; LEDGER_MAX], released_n: 0, domains: [0; LEDGER_MAX], domains_n: 0, release_answer }
	}
	fn closed_once(&self, handle: u64) -> bool {
		self.closed[..self.closed_n].iter().filter(|&&h| h == handle).count() == 1
	}
	fn closed_any(&self, handle: u64) -> bool {
		self.closed[..self.closed_n].contains(&handle)
	}
	// WHERE IN THE SEQUENCE a handle was closed, so ORDER can be asserted and not just membership.
	fn closed_at(&self, handle: u64) -> Option<usize> {
		self.closed[..self.closed_n].iter().position(|&h| h == handle)
	}
}

impl Closes for Ledger {
	fn kill(&mut self, process: u64) {
		self.killed[self.killed_n] = process;
		self.killed_n += 1;
	}
	fn close(&mut self, handle: u64) {
		self.closed[self.closed_n] = handle;
		self.closed_n += 1;
	}
	fn release(&mut self, claim: u64) -> Option<u32> {
		self.released[self.released_n] = claim;
		self.released_n += 1;
		self.release_answer
	}
	fn kill_domain(&mut self, domain: u64) {
		self.domains[self.domains_n] = domain;
		self.domains_n += 1;
	}
}

fn free_ledger() -> Ledger {
	Ledger::new(Some(super::CLAIM_FREE))
}

#[test]
fn a_bind_that_fails_before_the_claim_leaves_nothing_and_takes_no_device() {
	// THE CLAIM STEP. Nothing has been taken, so nothing is released and nothing is quarantined -
	// but a Domain may already exist, and a Domain nobody kills is a subtree charged to this manager
	// for ever.
	let mut held = Holdings::new();
	held.domain = 0x10;
	held.channel = 0x11;
	held.driver_side = 0x12;
	let mut ledger = free_ledger();
	let mut pending = held.begin_teardown(&mut ledger);
	assert_eq!(ledger.released_n, 0, "a transaction that took no device releases none");
	assert!(ledger.closed_once(0x11) && ledger.closed_once(0x12), "both ends of the bootstrap channel are given back");
	let settled = pending.settle(&mut ledger, 0, 100);
	assert_eq!(settled, Some(Settled::Free), "with no process and no claim there is nothing to wait for");
	assert_eq!(&ledger.domains[..ledger.domains_n], &[0x10], "and the Domain is killed exactly once");
}

#[test]
fn a_spawn_that_fails_gives_back_the_bootstrap_handle_it_was_holding() {
	// THE SPAWN STEP, AND THE HANDLE THE AUDIT FOUND. `spawn_prepared_in` returns with the driver's
	// end of the bootstrap channel still in the caller when it fails, and the rollback had no field
	// by which to close it: one leaked handle and its accounting on an ordinary failure path.
	let mut held = Holdings::claimed(0x23, 1, 0x24);
	held.domain = 0x20;
	held.channel = 0x21;
	held.driver_side = 0x22;
	held.claim = 0x23;
	let mut ledger = free_ledger();
	let mut pending = held.begin_teardown(&mut ledger);
	assert!(ledger.closed_once(0x24), "the MMIO returned by the claim is closed even before spawn succeeds");
	assert!(ledger.closed_once(0x22), "the driver's end of the bootstrap channel is closed exactly once");
	assert_eq!(&ledger.released[..ledger.released_n], &[0x23], "and the device is given back");
	assert_eq!(pending.settle(&mut ledger, 0, 100), Some(Settled::Free), "a confirmed release with no process to wait for settles at once");
	assert_eq!(held.driver_side, 0, "and the ledger no longer names it, so a second rollback closes nothing twice");
}

#[test]
fn a_bind_that_fails_between_resources_closes_every_one_it_had_not_sent() {
	// THE RESOURCE STEP. The MMIO grant, the MSI vector, the key sink, the power connection and the
	// console feed are acquired one at a time and sent one at a time, and a failure anywhere in
	// between leaves some acquired and some already the driver's. A rollback that closed all of them
	// would close what it had given away; one that closed none leaked what it still held.
	let mut held = Holdings::new();
	held.domain = 0x30;
	held.process = 0x31;
	held.channel = 0x32;
	held.claim = 0x33;
	assert!(held.hold(1, 0x40) && held.hold(2, 0x41) && held.hold(3, 0x42));
	held.handed_over(0x40);
	let mut ledger = free_ledger();
	let mut pending = held.begin_teardown(&mut ledger);
	assert!(!ledger.closed_any(0x40), "a resource the driver already has is NOT closed by the sender");
	assert!(ledger.closed_once(0x41) && ledger.closed_once(0x42), "and every one still held is closed exactly once");
	assert_eq!(&ledger.killed[..ledger.killed_n], &[0x31], "the process is killed, and killed once");
	// AND THE ORDER: the manager's own handles go back after the kill and before the release, which
	// is what stops a driver reading one as it dies and what stops the release running under them.
	assert!(ledger.closed_at(0x41) < ledger.closed_at(0x32), "the resources are closed before the channel");
	assert!(pending.process != 0, "and its handle is KEPT - the exit is what confirms it, not the kill");
	assert_eq!(ledger.domains_n, 0, "the Domain is not killed before the confirmations");
	assert_eq!(pending.settle(&mut ledger, 0, 100), None, "and nothing settles while the exit has not arrived");
}

#[test]
fn a_teardown_leaves_the_node_stopping_until_both_confirmations_arrive() {
	// THE HANDSHAKE STEP, AND THE TWO CONFIRMATIONS. A release that is still running answers no
	// terminal state, so BOTH halves are outstanding; the node may not leave `Stopping` on either
	// one alone.
	let mut held = Holdings::new();
	held.domain = 0x50;
	held.process = 0x51;
	held.channel = 0x52;
	held.claim = 0x53;
	let mut ledger = Ledger::new(None);
	let mut pending = held.begin_teardown(&mut ledger);
	assert_eq!(pending.claim, 0x53, "a release that has not answered keeps the claim handle to wait on");
	assert_eq!(pending.settle(&mut ledger, 0, 100), None, "neither confirmation has arrived");
	pending.note(super::BindingEvent::Exited { generation: 1 });
	assert_eq!(pending.settle(&mut ledger, 0, 100), None, "the exit alone is not a teardown");
	pending.note(super::BindingEvent::ClaimSettled { generation: 1, state: super::CLAIM_FREE });
	assert_eq!(pending.settle(&mut ledger, 0, 100), Some(Settled::Free), "both, and the device is back");
	assert!(ledger.closed_once(0x51) && ledger.closed_once(0x53), "and the two handles are closed exactly once, here and not before");
	assert_eq!(&ledger.domains[..ledger.domains_n], &[0x50], "the Domain last of all");
}

#[test]
fn a_confirmation_that_never_comes_ends_at_the_deadline_and_quarantines() {
	// A CHILD THAT IGNORES ITS DEATH. The teardown slice M5 reserves is what this is for: the node
	// does not hold open for ever, and the device does not go back into circulation on the strength
	// of a confirmation nobody received.
	let mut held = Holdings::new();
	held.domain = 0x60;
	held.process = 0x61;
	held.claim = 0x62;
	let mut ledger = Ledger::new(None);
	let mut pending = held.begin_teardown(&mut ledger);
	pending.note(super::BindingEvent::ClaimSettled { generation: 1, state: super::CLAIM_FREE });
	assert_eq!(pending.settle(&mut ledger, 99, 100), None, "before the deadline it is still waiting");
	assert_eq!(pending.settle(&mut ledger, 100, 100), Some(Settled::Unconfirmed), "at it, the teardown is unconfirmed");
	assert!(ledger.closed_once(0x61), "the handles are given back even so - what is quarantined is the DEVICE");
	assert_eq!(&ledger.domains[..ledger.domains_n], &[0x60]);
}

#[test]
fn a_release_that_does_not_reach_free_is_unconfirmed_however_promptly_it_answers() {
	// PROMPT IS NOT THE SAME AS CONFIRMED. A release that answers at once with a state that is not
	// `Free` is a device that is not back, and the node is quarantined for it - which is the rule a
	// teardown that read only "did the syscall return" could not state.
	let mut held = Holdings::new();
	held.claim = 0x70;
	held.domain = 0x71;
	let mut ledger = Ledger::new(Some(3));
	let mut pending = held.begin_teardown(&mut ledger);
	assert_eq!(pending.settle(&mut ledger, 0, 100), Some(Settled::Unconfirmed), "a terminal state that is not Free is not a device given back");
}

// ------------------------------------------------------- M7's heartbeat refusals, actually refused
//
// THE THREE REFUSAL TESTS COMPARED ENUM VARIANTS. `assert_ne!(Opcode::Pong, Opcode::Ping)` and
// `assert_ne!(1, 2)` are true of any program, so they would have passed against a supervisor that
// reset its watchdog on ANY frame with ANY sequence - which is exactly what `rt::heartbeat` did and
// what this milestone exists to have stopped. The decisions are drivable now, so the refusals are
// asserted against the thing that makes them.

use super::{Beat, Heartbeat, answers_in_time, window_closed};

// The cadence the entry's deadline implies. Passed in rather than computed here so the arithmetic
// stays in `driver-protocol`, where it is tested against the deadline bounds.
const PERIOD: u32 = 5;
const DEADLINE: u32 = 10;

fn armed(now: u64) -> Heartbeat {
	let mut beat = Heartbeat::default();
	beat.arm(Some(DEADLINE), now, PERIOD);
	beat
}

#[test]
fn a_pong_carrying_a_sequence_nobody_asked_with_does_not_reset_the_watchdog() {
	let mut beat = armed(0);
	assert_eq!(beat.tick(4), Beat::Idle, "nothing is due before the period is up");
	assert_eq!(beat.tick(5), Beat::Ask(1), "and then one ping goes out");
	beat.asked(5, Some(5));

	// EVERY WAY OF ANSWERING WRONG, and none of them counts.
	assert!(!beat.answered(2, 6, PERIOD), "a sequence that was never asked with");
	assert!(!beat.answered(0, 6, PERIOD), "the sequence before any ping");
	assert!(!beat.answered(1 + 1, 6, PERIOD), "the sequence of the ping that has not been sent yet");
	assert!(beat.awaiting(), "and the ping is still outstanding after every one of them");

	// The right one, once.
	assert!(beat.answered(1, 6, PERIOD), "the number it was asked with");
	assert!(!beat.awaiting(), "which clears it");
	// AND A DUPLICATE OF THE RIGHT ONE IS STILL WRONG. Nothing is outstanding, so there is nothing
	// for it to answer - a driver echoing its last pong for ever must not look supervised.
	assert!(!beat.answered(1, 7, PERIOD), "a duplicate answers a ping that is no longer outstanding");
}

#[test]
fn a_ping_that_is_not_answered_inside_its_deadline_wedges_once_and_not_repeatedly() {
	let mut beat = armed(0);
	assert_eq!(beat.tick(5), Beat::Ask(1));
	beat.asked(5, Some(5));
	assert!(!beat.expire(14), "a poll that found nothing inside the deadline says nothing yet");
	assert_eq!(beat.tick(14), Beat::Idle);
	assert!(beat.expire(15), "one that found nothing at it does");
	assert_eq!(beat.tick(15), Beat::Wedged, "and the driver is wedged");
	beat.expiry_queued();
	// ONCE. A node stays wedged for as long as its teardown takes, and a supervisor that queued the
	// verdict on every pass would queue one per tick of that teardown.
	assert_eq!(beat.tick(16), Beat::Idle, "and it is not re-declared on the next pass");
	// NOR IS IT ASKED AGAIN. Clearing only the outstanding flag left the next ping already due, so
	// the pass after the verdict sent one to a binding that was being torn down.
	assert_eq!(beat.tick(99), Beat::Idle, "a spent watchdog asks nothing more");
	assert_eq!(beat.wake_at(), 0, "and the wait has nothing to come back for");
	// The NEXT binding on this node arms it again, and the schedule starts over.
	beat.arm(Some(DEADLINE), 100, PERIOD);
	assert_eq!(beat.tick(105), Beat::Ask(1), "a fresh binding starts at the first sequence again");
}

#[test]
fn first_pong_receipt_must_precede_expiry_without_a_timer_tick() {
	for received_at in [14, 15, 16] {
		let mut beat = armed(0);
		assert_eq!(beat.tick(5), Beat::Ask(1));
		beat.asked(5, Some(5));
		assert_eq!(beat.answered(1, received_at, PERIOD), received_at < 15);
		if received_at < 15 {
			assert_eq!(beat.tick(16), Beat::Idle);
			assert_eq!(beat.wake_at(), 19);
		} else {
			assert!(!beat.awaiting());
			assert!(beat.expiry_pending());
			assert_eq!(beat.wake_at(), 15);
			assert_eq!(beat.tick(100), Beat::Wedged);
			assert!(!beat.answered(1, 101, PERIOD));
			beat.expiry_queued();
			assert_eq!(beat.tick(102), Beat::Idle);
			assert_eq!(beat.wake_at(), 0);
		}
		beat.arm(Some(DEADLINE), 200, PERIOD);
		assert!(!beat.expire(205), "expiry inspection never schedules a PING");
		assert_eq!(beat.tick(205), Beat::Ask(1));
		beat.asked(205, Some(205));
		assert!(beat.answered(1, 206, PERIOD));
	}
}

// THE CLOCK ALONE IS NOT SILENCE. The supervisor may be hours past the deadline with the answer waiting unread, so the
// schedule goes quiet and stays answerable until somebody brings evidence - and an answer that ARRIVED in time is one
// however late it is read, with the next ping due a period after it came.
#[test]
fn a_clock_past_the_deadline_neither_wedges_nor_asks_again() {
	let mut beat = armed(0);
	assert_eq!(beat.tick(5), Beat::Ask(1));
	beat.asked(5, Some(5));
	for now in [14, 15, 16, 10_000] {
		assert_eq!(beat.tick(now), Beat::Idle, "at {now} nobody has looked");
		assert!(beat.awaiting());
		assert_eq!(beat.wake_at(), 15, "and the wait still comes back for the look");
	}
	assert!(beat.answered(1, 14, PERIOD), "the pong that arrived a tick inside the deadline");
	assert_eq!(beat.wake_at(), 14 + PERIOD as u64);
	assert_eq!(beat.tick(10_000), Beat::Ask(2), "and the beat goes on");
}

// A PONG THAT WAS ON ITS WAY BEFORE THE PING. The number is the next one, which a driver can guess, and by the time both
// are read nothing about the frame looks wrong: only its arrival tells it from an answer.
#[test]
fn a_pong_queued_before_its_ping_was_sent_settles_nothing() {
	for answered in [false, true] {
		let mut beat = armed(0);
		assert_eq!(beat.tick(5), Beat::Ask(1));
		beat.asked(5, Some(5));
		assert!(!beat.answered(1, 4, PERIOD), "it came the tick before the question");
		assert!(beat.awaiting(), "and the question is still open");
		assert_eq!(beat.wake_at(), 15, "on the deadline it had");
		if answered {
			assert!(beat.answered(1, 5, PERIOD), "the answer behind it, in the tick the ping was sent in");
			assert_eq!(beat.missed(), 0);
			assert_eq!(beat.tick(10), Beat::Ask(2));
		} else {
			assert!(beat.expire(15));
			assert_eq!(beat.tick(15), Beat::Wedged);
			beat.expiry_queued();
			assert_eq!(beat.resume(15, PERIOD), 1, "one miss");
		}
	}
	// TICK ZERO IS A TICK: "sent at 0" is not "never sent".
	let mut beat = Heartbeat::default();
	beat.arm(Some(DEADLINE), 0, 0);
	assert_eq!(beat.tick(0), Beat::Ask(1));
	beat.asked(0, Some(0));
	assert!(beat.answered(1, 0, PERIOD));
}

// A PING THE DRIVER'S QUEUE HAD NO ROOM FOR. It was never asked, so no number it says answers - and it is held to the same
// deadline as one that was, because a driver whose queue stays full is not one that is being served.
#[test]
fn a_stalled_ping_is_settled_by_its_deadline_and_by_nothing_the_driver_says() {
	let mut beat = armed(0);
	assert_eq!(beat.tick(5), Beat::Ask(1));
	beat.asked(5, None);
	for arrived in [0, 4, 5, 6, 14] {
		assert!(!beat.answered(1, arrived, PERIOD), "nothing sent at {arrived} answers it");
	}
	assert!(beat.awaiting());
	assert_eq!(beat.wake_at(), 15, "the original deadline, with nobody asking again before it");
	assert!(beat.expire(15));
	beat.expiry_queued();
	assert_eq!(beat.resume(15, PERIOD), 1, "one miss, and the driver is asked again");
	assert_eq!(beat.tick(20), Beat::Ask(2));
	beat.asked(20, Some(20));
	assert!(beat.answered(2, 21, PERIOD), "and this one can be answered");
	assert_eq!(beat.missed(), 1);
}

// WHEN A PING WENT OUT BELONGS TO THAT PING. A sleep, a miss that was forgiven and a new binding each end the question, and
// a tick left behind would let the old driver's last pong answer the new one's first ping.
#[test]
fn a_new_question_does_not_inherit_when_the_last_one_was_sent() {
	for reset in [0, 1, 2] {
		let mut beat = armed(0);
		assert_eq!(beat.tick(5), Beat::Ask(1));
		beat.asked(5, Some(5));
		let next: u32 = match reset {
			0 => {
				beat.restart(6, PERIOD);
				2
			}
			1 => {
				assert!(beat.expire(15));
				beat.expiry_queued();
				beat.resume(15, PERIOD);
				2
			}
			_ => {
				beat.arm(Some(DEADLINE), 15, PERIOD);
				1
			}
		};
		assert_eq!(beat.tick(20), Beat::Ask(next));
		beat.asked(20, None);
		assert!(!beat.answered(next, 21, PERIOD), "reset {reset}: this ping was never delivered");
	}
}

// THE BOUNDARY, ONCE FOR EVERY WINDOW: the deadline itself is late, a deadline of zero is no window, and an answer in the
// tick of the question is an answer.
#[test]
fn a_window_closes_on_evidence_at_its_deadline_and_an_answer_is_inside_it() {
	assert!(!window_closed(100, 99));
	assert!(window_closed(100, 100));
	assert!(window_closed(100, 101));
	assert!(!window_closed(0, u64::MAX), "nothing was asked, so nothing can run out");

	assert!(answers_in_time(Some(99), 100, 99), "asked and answered in one tick");
	assert!(!answers_in_time(Some(99), 100, 98), "on its way before it was asked");
	assert!(!answers_in_time(Some(99), 100, 100), "at the deadline");
	assert!(!answers_in_time(Some(99), 100, 101));
	assert!(!answers_in_time(None, 100, 99), "nobody asked");
	assert!(answers_in_time(Some(0), 100, 0), "the first tick is a tick");
}

#[test]
fn a_watchdog_expiry_stays_pending_until_its_event_is_queued() {
	let mut beat = armed(0);
	assert_eq!(beat.tick(5), Beat::Ask(1));
	beat.asked(5, Some(5));
	assert!(beat.expire(15));
	assert_eq!(beat.tick(15), Beat::Wedged);
	assert_eq!(beat.wake_at(), 15, "the refused verdict must remain runnable");
	assert!(!beat.answered(1, 16, PERIOD), "a reply cannot cancel a pending expiry");
	assert_eq!(beat.tick(16), Beat::Wedged, "retry a verdict the queue has not accepted");
	beat.expiry_queued();
	assert_eq!(beat.tick(17), Beat::Idle);
	assert_eq!(beat.wake_at(), 0);
}

#[test]
fn a_driver_whose_entry_declares_no_deadline_is_never_asked_and_never_wedged() {
	// AN ABSENT DEADLINE IS NOT A ZERO ONE. A supervisor that treated it as zero would declare every
	// unsupervised driver wedged immediately, which is the failure the `supervised` guard prevents.
	let mut beat = Heartbeat::default();
	beat.arm(None, 0, PERIOD);
	assert!(!beat.supervised());
	assert_eq!(beat.wake_at(), 0, "there is nothing to wake for");
	assert_eq!(beat.tick(u64::MAX), Beat::Idle, "and nothing to say, ever");
	assert!(!beat.answered(0, 0, PERIOD), "an answer to a question nobody asked counts for nothing");

	// A deadline of zero is the same thing said the other way, and the manifest refuses it anyway.
	let mut zero = Heartbeat::default();
	zero.arm(Some(0), 0, PERIOD);
	assert!(!zero.supervised());
}

#[test]
fn a_ping_that_could_not_be_sent_is_neither_an_answer_nor_a_wedge() {
	// The channel has gone, which is a driver that ENDED rather than one that is slow: the exit
	// event arrives on its own, and the watchdog must not race it to a verdict of its own.
	let mut beat = armed(0);
	assert_eq!(beat.tick(5), Beat::Ask(1));
	beat.unsendable(5);
	assert!(!beat.awaiting(), "nothing is outstanding, so nothing can expire");
	assert_eq!(beat.tick(6), Beat::Idle);
	assert_eq!(beat.wake_at(), 15, "and the next look is a whole deadline away");
}

#[test]
fn the_wait_comes_back_for_whichever_of_the_two_deadlines_is_next() {
	// `wake_at` is what the manager's central wait is bounded by, so getting it wrong is a watchdog
	// that fires late or a loop that spins.
	let mut beat = armed(100);
	assert_eq!(beat.wake_at(), 105, "with nothing outstanding, the next ping is what to wake for");
	assert_eq!(beat.tick(105), Beat::Ask(1));
	beat.asked(105, Some(105));
	assert_eq!(beat.wake_at(), 115, "with one outstanding, its expiry is");
}

// ------------------------------------------------------- M4's decisive negative case, actually run
//
// THE ORDINARY PCI FUNCTION THAT IS NOT A VIRTIO DEVICE. This is the case the milestone names and
// the one no test drove: the production predicate was private to a binary nothing runs on a host,
// and the host-tested `system_manifest::MatchRule::overlaps` beside it answers a different question
// - whether two RULES could both match something, not whether one rule matches one function.

use super::{Discovered, Match};

// A virtio-blk rule as the registry writes one: virtio-pci transport, virtio type 2.
const VIRTIO_PCI: u8 = 1;
const PLAIN_PCI: u8 = 0;

fn virtio_blk_rule() -> Match {
	Match { transport: Some(VIRTIO_PCI), virtio_type: Some(2), ..Match::default() }
}

#[test]
fn an_ordinary_pci_function_is_not_offered_to_a_virtio_driver_because_of_its_number() {
	// A mass-storage controller that is NOT virtio. Class 0x01, and whatever this system happens to
	// have numbered 2 in its own device-type space - which is the collision the transport check is
	// for. Without that check a rule for "virtio type 2" matches this.
	let ordinary = Discovered { transport: PLAIN_PCI, virtio_type: 2, class: 0x01, subclass: 0x08, vendor: 0x8086, product: 0x0953, bus: 0, dev: 5, func: 0, ..Discovered::default() };
	assert!(!virtio_blk_rule().matches(&ordinary), "a plain PCI function is not a virtio device however its type is numbered");

	// The same function on the virtio transport IS the one the rule is for, so the refusal above is
	// about the transport and not about anything else in this fixture.
	let virtio = Discovered { transport: VIRTIO_PCI, ..ordinary };
	assert!(virtio_blk_rule().matches(&virtio), "and the virtio one matches");
}

#[test]
fn every_predicate_a_rule_states_has_to_hold() {
	// THE CONJUNCTION, one predicate at a time. A matcher that stopped checking any one of these
	// would bind a driver to a function it was not written for, and each is asserted by making the
	// function differ in that field ALONE.
	let rule = Match { transport: Some(VIRTIO_PCI), virtio_type: Some(2), class: Some(0x01), subclass: Some(0x08), prog_if: Some(0x02), vendor: Some(0x1af4), product: Some(0x1042), address: Some((0, 4, 0)), platform: None };
	let exact = Discovered { transport: VIRTIO_PCI, virtio_type: 2, class: 0x01, subclass: 0x08, prog_if: 0x02, vendor: 0x1af4, product: 0x1042, bus: 0, dev: 4, func: 0, ..Discovered::default() };
	assert!(rule.matches(&exact), "the function the rule describes matches it");

	assert!(!rule.matches(&Discovered { transport: PLAIN_PCI, ..exact }), "transport");
	assert!(!rule.matches(&Discovered { virtio_type: 3, ..exact }), "virtio type");
	assert!(!rule.matches(&Discovered { class: 0x02, ..exact }), "class");
	assert!(!rule.matches(&Discovered { subclass: 0x00, ..exact }), "subclass");
	assert!(!rule.matches(&Discovered { prog_if: 0x00, ..exact }), "prog_if");
	assert!(!rule.matches(&Discovered { vendor: 0x8086, ..exact }), "vendor");
	assert!(!rule.matches(&Discovered { product: 0x1000, ..exact }), "product");
	assert!(!rule.matches(&Discovered { dev: 9, ..exact }), "address");
}

#[test]
fn a_predicate_a_rule_does_not_state_is_not_asked() {
	// `None` is "do not ask", not "must be absent" - a generic rule matching on class alone has to
	// match a function that also carries a vendor and a product, or no generic rule ever binds.
	let generic = Match { class: Some(0x0c), subclass: Some(0x03), prog_if: Some(0x30), ..Match::default() };
	let xhci = Discovered { transport: PLAIN_PCI, virtio_type: 0, class: 0x0c, subclass: 0x03, prog_if: 0x30, vendor: 0x8086, product: 0x1e31, bus: 0, dev: 20, func: 0, ..Discovered::default() };
	assert!(generic.matches(&xhci), "a rule that names only the standards identity matches by it");

	// And a rule that states NOTHING matches everything, which is why `system-manifest` refuses one.
	assert!(Match::default().matches(&xhci));
}

#[test]
fn exactly_one_terminal_frame_ends_a_handshake_whichever_of_the_two_it_is() {
	// THE RULE THE MANAGER USED TO HOLD ON ONE SIDE ONLY. `READY` was refused a second time because
	// the table has no `Online -> Online` edge, and `FAILED` was not - it does not move to a fixed
	// state, it computes a cause and goes through the teardown, and the teardown is legitimately
	// reachable from `Online` because a driver can crash after coming up. So `READY` then `FAILED`
	// on one generation took an online binding apart on the strength of a frame the handshake had
	// already ended, while the milestone's rule is that a second terminal frame is refused.
	//
	// It is asked of the STATE now, in one place, so both arms answer the same way.
	assert!(BindingState::Binding.accepts_terminal_frame(), "the handshake is what a terminal frame ends");
	for &state in EVERY_STATE.iter() {
		if state == BindingState::Binding {
			continue;
		}
		assert!(!state.accepts_terminal_frame(), "{:?} accepted a terminal frame outside a handshake", core::str::from_utf8(state.name()));
	}
	// AND `Online` IS THE ONE THAT MATTERS, because it is the state a first terminal frame produces
	// and therefore the only one a SECOND one can arrive in.
	assert!(!BindingState::Online.accepts_terminal_frame(), "a binding that is up has already had its one terminal frame");
	// The two facts are the same fact seen from either side: the only edge into `Online` is from a
	// handshake, so "the handshake can still end" and "this state is `Binding`" cannot come apart.
	for &state in EVERY_STATE.iter() {
		assert_eq!(state.accepts_terminal_frame(), state.may_move_to(BindingState::Online), "{:?} disagrees with the table about whether its handshake is still open", core::str::from_utf8(state.name()));
	}
}

// A TEARDOWN'S CONFIRMATIONS TRAVEL THROUGH THE SAME QUEUE ITS BINDING'S EVENTS DID, and the
// generation the reader asks for is what decides whether they arrive.
//
// This is the composition that failed in production for as long as `Step::Resting` and the planned
// landings existed, and neither half's own tests could see it: the queue was asked for the right
// generation in every test that had one, and `Pending` was fed events by hand. DeviceManager takes
// the binding OUT of the node before the rollback runs, and its reader then asked for generation 0 -
// which this queue answers by draining and returning None, exactly as it is specified to. So
// `note` was never called, `settle` had neither confirmation, and every teardown that had to WAIT
// ran to its deadline and answered `Unconfirmed`. Every planned stop in the system landed
// `Quarantined`: an operator's disable, a dependency loss, and a crash with attempts left.
//
// The rule this pins: while a teardown is outstanding, the reader is still holding a binding's worth
// of state and must ask for THAT binding's generation.
struct CountingCloses(u32);
impl Closes for CountingCloses {
	fn kill(&mut self, _process: u64) {}
	fn close(&mut self, _handle: u64) {
		self.0 += 1;
	}
	fn kill_domain(&mut self, _domain: u64) {}
	fn release(&mut self, _claim: u64) -> Option<u32> {
		None
	}
}

#[test]
fn a_teardowns_confirmations_reach_it_when_the_reader_asks_for_the_binding_it_is_about() {
	const GENERATION: u64 = 7;
	let mut queue = BindingQueue::new();
	let mut pending = Pending { process: 11, claim: 12, domain: 0, exited: false, state: None };
	assert!(queue.push(BindingEvent::Exited { generation: GENERATION }));
	assert!(queue.push(BindingEvent::ClaimSettled { generation: GENERATION, state: CLAIM_FREE }));

	// THE READER THAT HAS TAKEN THE BINDING OUT still asks for the generation the teardown is about.
	while let Some(event) = queue.pop(GENERATION) {
		pending.note(event);
	}
	let mut closes = CountingCloses(0);
	assert_eq!(pending.settle(&mut closes, 0, 1_000), Some(Settled::Free), "both confirmations arrived, so the teardown settles Free well before its deadline");
	assert_eq!(closes.0, 2, "and the process and claim handles it was holding are closed exactly once each");
}

#[test]
fn a_reader_that_asks_for_generation_zero_loses_a_teardowns_confirmations() {
	// THE DEFECT, PINNED AS A PROPERTY OF THE QUEUE rather than of the caller that had it. Nothing
	// here is wrong: a node holding NOTHING has no generation to ask for and its queue drains, which
	// is what keeps a dead binding's last events from reaching the next one. What must never happen
	// is a reader that IS holding something asking with this number - so the behaviour is asserted
	// here, where a future reader meets it beside the test above.
	const GENERATION: u64 = 7;
	let mut queue = BindingQueue::new();
	let mut pending = Pending { process: 11, claim: 12, domain: 0, exited: false, state: None };
	assert!(queue.push(BindingEvent::Exited { generation: GENERATION }));
	assert!(queue.push(BindingEvent::ClaimSettled { generation: GENERATION, state: CLAIM_FREE }));
	while let Some(event) = queue.pop(0) {
		pending.note(event);
	}
	assert!(!pending.exited && pending.state.is_none(), "generation zero drains the queue, which is what it is for");
	let mut closes = CountingCloses(0);
	assert_eq!(pending.settle(&mut closes, 0, 1_000), None, "and with no confirmation the teardown can only wait");
	assert_eq!(pending.settle(&mut closes, 1_000, 1_000), Some(Settled::Unconfirmed), "until its deadline, where it lands Quarantined - which is what the whole system did");
}

// P02M0177: the queue already generated the timeout before READY was consumed.
// check-driver-event-dispatch.py restores the missing timeout guard in a source copy
// and requires this exact regression to fail (the defect repaired by ad3e28c7).
#[test]
fn a_queued_timeout_cannot_disconnect_an_already_ready_driver() {
	let ready = BindingEvent::Ready { generation: 31 };
	let timeout = BindingEvent::TimedOut { generation: 31 };
	let mut record = BindingRecord::new();
	assert!(record.move_to(BindingState::Binding, None));
	let decision = reduce_event(record.state, ready);
	assert!(decision == EventDecision::Admitted { event: ready, next_state: Some(BindingState::Online), cause: None, planned_stop: false });
	let EventDecision::Admitted { next_state: Some(next), cause, .. } = decision else { panic!("READY must come online") };
	assert!(record.move_to(next, cause));
	assert!(reduce_event(record.state, timeout) == EventDecision::Refused);
	assert!(record.state == BindingState::Online);
	assert!(record.failure.is_none());
}

#[test]
fn ending_events_keep_their_causes_and_only_stopped_is_a_clean_stop() {
	let code = DriverFailureCode::DeviceNotResponding;
	for (event, cause, planned_stop) in [
		(BindingEvent::Failed { generation: 31, code }, FailureCause::DriverReported(code), false),
		(BindingEvent::Stopped { generation: 31 }, FailureCause::Stopped, true),
		(BindingEvent::Exited { generation: 31 }, FailureCause::DriverExited, false),
		(BindingEvent::Closed { generation: 31 }, FailureCause::DriverExited, false),
		(BindingEvent::TimedOut { generation: 31 }, FailureCause::HandshakeTimeout, false),
		(BindingEvent::Wedged { generation: 31 }, FailureCause::Hung, false),
	] {
		assert!(reduce_event(BindingState::Binding, event) == EventDecision::Admitted { event, next_state: Some(BindingState::Stopping), cause: Some(cause), planned_stop });
	}
	assert!(reduce_event(BindingState::Stopping, BindingEvent::Stopped { generation: 31 }) == EventDecision::Admitted { event: BindingEvent::Stopped { generation: 31 }, next_state: None, cause: Some(FailureCause::Stopped), planned_stop: true });
}

#[test]
fn a_missed_heartbeat_marks_an_online_driver_and_tears_down_any_other() {
	let wedged = BindingEvent::Wedged { generation: 31 };
	assert!(reduce_event(BindingState::Online, wedged) == EventDecision::Admitted { event: wedged, next_state: None, cause: None, planned_stop: false }, "online: marked and left running, no transition and no cause");
	assert!(reduce_event(BindingState::Suspended, wedged) == EventDecision::Admitted { event: wedged, next_state: Some(BindingState::Stopping), cause: Some(FailureCause::Hung), planned_stop: false }, "a resume nobody answered is torn down");
	assert!(reduce_event(BindingState::Stopping, wedged) == EventDecision::Admitted { event: wedged, next_state: None, cause: Some(FailureCause::Hung), planned_stop: false }, "a planned stop past its deadline is torn down, hung");
}

#[test]
fn disk_probes_and_role_handoff_name_the_same_provider_at_every_index() {
	// Publication order differs from bus order; two children on one controller also
	// prove that equal bus addresses retain their publication-slot tie break.
	let provider = |bus, dev, slot| ProviderId::new(BindingId::new(bus, dev, 0, 31), slot, 7);
	let mut entries = [Some((provider(1, 8, 0), true)), Some((provider(0, 6, 1), true)), None, Some((provider(0, 2, 3), true)), Some((provider(0, 6, 4), true))];
	let mut probes = [0, 1, 3, 4];
	sort_probe_slots(&mut probes, &entries, |entry| entry.0);
	assert_eq!(probes, [3, 1, 4, 0]);
	for probe_slot in probes {
		let handoff_slot = next_handoff_slot(&entries, |entry| entry.1, |entry| entry.0).expect("each probe has a role connection");
		assert!(entries[probe_slot].unwrap().0 == entries[handoff_slot].unwrap().0);
		entries[handoff_slot].as_mut().unwrap().1 = false;
	}
	assert_eq!(next_handoff_slot(&entries, |entry| entry.1, |entry| entry.0), None);
	// The gate removes the production probe sort and requires this test to fail.
}

#[test]
fn fallback_candidates_share_one_attempt_and_time_budget() {
	use crate::{Admission, admission, admit_attempt};
	// The count is one for the node: what the policy says about it is the same whichever candidate is asked for.
	assert_eq!(admit_attempt(admission(None, false, true), 60, 300, 50), Some(Admission::Automatic));
	assert_eq!(admit_attempt(admission(None, false, false), 80, 300, 50), None, "another candidate cannot restore an exhausted node");
	for whose in [admission(None, false, true), admission(None, true, false), admission(Some(true), false, false)] {
		assert!(admit_attempt(whose, 249, 300, 50).is_some());
		assert_eq!(admit_attempt(whose, 250, 300, 50), None, "the teardown reserve cannot be spent by another candidate");
		assert!(admit_attempt(whose, u64::MAX, 0, 50).is_some(), "a chain with no deadline ends on none");
	}
}

#[test]
fn unrelated_timer_wakes_do_not_extend_or_expire_a_handshake() {
	let deadline = 210;
	for now in [30, 70, 130, 209] {
		assert!(!crate::handshake_expired(BindingState::Binding, deadline, now));
	}
	assert!(crate::handshake_expired(BindingState::Binding, deadline, 210));
	assert!(crate::handshake_expired(BindingState::Binding, deadline, 500));
	assert!(!crate::handshake_expired(BindingState::Online, deadline, 500));
	assert!(!crate::handshake_expired(BindingState::Stopping, deadline, 500));
}

#[test]
fn every_failure_between_the_claim_and_spawn_closes_the_mmio_handle() {
	for acquired in 0..3 {
		let mut held = Holdings::claimed(0x10, 1, 0x11);
		if acquired >= 1 {
			held.channel = 0x12;
			held.driver_side = 0x13;
		}
		if acquired >= 2 {
			held.domain = 0x14;
		}
		let mut ledger = free_ledger();
		let mut pending = held.begin_teardown(&mut ledger);
		assert!(ledger.closed_once(0x11));
		assert_eq!(pending.settle(&mut ledger, 0, 100), Some(Settled::Free));
		assert_eq!(&ledger.released[..ledger.released_n], &[0x10]);
		let mut second = held.begin_teardown(&mut ledger);
		assert_eq!(second.settle(&mut ledger, 0, 100), Some(Settled::Free));
		assert!(ledger.closed_once(0x11));
	}
}

#[test]
fn a_device_that_leaves_the_bus_is_removed_and_not_failed() {
	// `Removed` says the device is GONE AND NOTHING IS OWED, which is a different fact from `Failed`
	// - where the device is still there and something about the binding did not work - and from
	// `Quarantined`, where nobody knows whether the resources are free.
	// `assert!(matches!(..))` and not `assert_eq!`: `BindingState` deliberately has no `Debug` - its
	// names are read by people, in a boot log - so a test compares rather than formats.
	assert!(matches!(StopIntent::DeviceRemoved.confirmed_lands_at(true), Some(BindingState::Removed)));
	// AND NO ATTEMPTS ARE LEFT WHEN THERE IS NOTHING TO BIND TO. A retry budget is about a device
	// that is still on the bus; this intent is about one that is not, so the budget is not read.
	assert!(matches!(StopIntent::DeviceRemoved.confirmed_lands_at(false), Some(BindingState::Removed)), "the attempt budget does not decide this one");
	assert!(!matches!(StopIntent::Fault.confirmed_lands_at(true), Some(BindingState::Removed)), "a fault is not a removal");
}

#[test]
fn a_removal_is_reached_only_through_a_stop() {
	// The item's own words are "coordinate safe driver stop before resource removal". A binding whose
	// driver was never told to stop has resources nobody has confirmed are free, which is
	// `Quarantined`'s question rather than this one's.
	assert!(BindingState::Stopping.may_move_to(BindingState::Removed));
	assert!(!BindingState::Online.may_move_to(BindingState::Removed), "a live driver is stopped first");
	assert!(!BindingState::Binding.may_move_to(BindingState::Removed));
	assert!(!BindingState::Unbound.may_move_to(BindingState::Removed));
	assert!(!BindingState::Backoff.may_move_to(BindingState::Removed));
}

#[test]
fn removed_is_terminal_for_its_binding_and_a_new_arrival_is_a_new_one() {
	// TERMINAL AND REPLUGGABLE ARE NOT A CONTRADICTION. The slot outlives the device as a tombstone:
	// nothing leaves `Removed`, and a device plugged into that slot afterwards opens a NEW binding -
	// whose claim mints the next generation, so a message stamped with the old one is refused by
	// arithmetic rather than by anyone remembering.
	for to in [
		BindingState::Unbound,
		BindingState::Binding,
		BindingState::Online,
		BindingState::Backoff,
		BindingState::Failed,
		BindingState::Stopping,
		BindingState::DependencyPending,
		BindingState::Disabled,
		BindingState::Quarantined,
	] {
		assert!(!BindingState::Removed.may_move_to(to), "nothing leaves Removed, and {} is not an exception", core::str::from_utf8(to.name()).unwrap_or("?"));
	}
}

#[test]
fn an_unconfirmed_removal_is_quarantined_because_nobody_knows_what_is_owed() {
	// The distinction that makes `Removed` worth a state at all. A CONFIRMED teardown under this
	// intent says the resources are free; an unconfirmed one says nothing about them, and the frames
	// may still be live under a device that is no longer there to ask. `confirmed_lands_at` is the
	// only way to `Removed`, and an unconfirmed teardown never calls it.
	assert!(BindingState::Stopping.may_move_to(BindingState::Quarantined), "which is where an unconfirmed teardown lands, whatever the intent was");
	assert_eq!(StopIntent::DeviceRemoved.name(), b"the device was removed from the bus".as_slice());
}

#[test]
fn a_device_that_reported_a_fatal_error_is_quarantined_even_when_the_teardown_is_confirmed() {
	// THE ONE INTENT WHOSE CONFIRMED TEARDOWN STILL LANDS AT `Quarantined`, and that is what makes it
	// a separate intent rather than a spelling of `Fault`. A confirmation says the DRIVER released its
	// resources; it says nothing about the DEVICE, and the device is the thing that stopped being
	// described by anything - a function that reported a malformed TLP may have completed a
	// transaction wrongly, or be about to.
	assert!(matches!(StopIntent::DeviceFaulted.confirmed_lands_at(true), Some(BindingState::Quarantined)));
	assert!(matches!(StopIntent::DeviceFaulted.confirmed_lands_at(false), Some(BindingState::Quarantined)), "the attempt budget does not decide this one either");

	// AND IT IS NEITHER OF THE TWO IT COULD BE MISTAKEN FOR. `Failed` would let a retry bind the same
	// broken function; `Removed` would say the device is gone, and it is still in the machine.
	assert!(!matches!(StopIntent::DeviceFaulted.confirmed_lands_at(true), Some(BindingState::Failed)));
	assert!(!matches!(StopIntent::DeviceFaulted.confirmed_lands_at(true), Some(BindingState::Removed)));
	assert!(!matches!(StopIntent::Fault.confirmed_lands_at(true), Some(BindingState::Quarantined)), "an ordinary fault is not a quarantine");

	// AND IT IS REACHED THROUGH `Stopping` LIKE EVERY OTHER TEARDOWN, because the driver still holds
	// resources somebody has to release: the device being untrustworthy does not make its mappings
	// disappear.
	assert!(BindingState::Stopping.may_move_to(BindingState::Quarantined));
	assert!(!BindingState::Online.may_move_to(BindingState::Quarantined), "a live driver is stopped first");
	assert_eq!(StopIntent::DeviceFaulted.name(), b"the device reported a fatal error".as_slice());
}

// ------------------------------------------- A miss a supervisor chose not to tear the driver down for
//
// THE DEFAULT IS A TEARDOWN AND IT STAYS THE DEFAULT. What these cover is the other answer, which
// one kind of driver needs: the provider the system volume itself stands on. Tearing that one down
// for a missed beat takes the volume with it, and the bytes needed to bring it back are on the
// volume that is gone - so the supervisor marks it and leaves it running. `resume` is what makes
// "left running" mean "still supervised" rather than "never asked again".

// The watchdog after one deadline has passed with a ping outstanding, and the verdict taken.
fn wedged(now: u64) -> Heartbeat {
	let mut beat = armed(0);
	assert_eq!(beat.tick(PERIOD as u64), Beat::Ask(1));
	beat.asked(PERIOD as u64, Some(PERIOD as u64));
	assert!(beat.expire(now), "the deadline passed with the ping unanswered");
	assert_eq!(beat.tick(now), Beat::Wedged);
	beat.expiry_queued();
	beat
}

// THE GUARANTEE THAT MUST NOT WEAKEN, asserted first and on its own. A supervisor that DID act on
// the verdict must not have it revived by anything - a late reply, another tick, the passage of any
// amount of time. `resume` is a second entry point and not a change to this one.
#[test]
fn an_expiry_nobody_resumed_is_still_final() {
	let mut beat = wedged(20);
	for now in [21u64, 30, 100, 10_000] {
		assert_eq!(beat.tick(now), Beat::Idle, "a spent watchdog asks nothing at {now}");
	}
	assert!(!beat.answered(1, 30, PERIOD), "and a late answer does not revive it");
	assert_eq!(beat.wake_at(), 0, "so it asks the wait for nothing");
}

// And the other answer: the driver was left running, so it goes on being asked.
#[test]
fn a_watchdog_resumed_after_a_miss_asks_again() {
	let mut beat = wedged(20);
	assert_eq!(beat.resume(20, PERIOD), 1, "the first miss");
	assert_eq!(beat.tick(20 + PERIOD as u64 - 1), Beat::Idle, "and nothing is due before the period is up");
	assert_eq!(beat.tick(20 + PERIOD as u64), Beat::Ask(2), "then the next ping goes out, under the next sequence");
	beat.asked(20 + PERIOD as u64, Some(20 + PERIOD as u64));
	// AND THE DRIVER CAN STILL ANSWER, which is the point of leaving it running: a provider that
	// was merely slow under load is supervised again rather than marked and abandoned.
	assert!(beat.answered(2, 21 + PERIOD as u64, PERIOD), "the number it was asked with");
	assert!(!beat.awaiting());
}

// "It missed once under load" and "it has missed four hundred times" are the same state without a
// count, and they are not the same driver.
#[test]
fn a_resumed_watchdog_counts_every_miss() {
	let mut beat = armed(0);
	assert_eq!(beat.missed(), 0, "a fresh binding has missed nothing");
	let mut now = 0u64;
	for expected in 1..=4u32 {
		now += PERIOD as u64;
		assert_eq!(beat.tick(now), Beat::Ask(expected), "a ping per period");
		beat.asked(now, Some(now));
		now += DEADLINE as u64;
		assert!(beat.expire(now));
		assert_eq!(beat.tick(now), Beat::Wedged);
		beat.expiry_queued();
		assert_eq!(beat.resume(now, PERIOD), expected, "every miss is counted, not just the first");
	}
	assert_eq!(beat.missed(), 4);
}

// The count belongs to the BINDING. A driver that was restarted and is answering is not carrying
// the previous process's record, and a supervisor reading one would mark a healthy driver.
#[test]
fn arming_a_new_binding_forgets_what_the_previous_one_missed() {
	let mut beat = wedged(20);
	assert_eq!(beat.resume(20, PERIOD), 1);
	beat.arm(Some(DEADLINE), 100, PERIOD);
	assert_eq!(beat.missed(), 0, "a new binding starts its own record");
	assert_eq!(beat.tick(100 + PERIOD as u64), Beat::Ask(1), "and its own schedule");
}

// A driver its entry does not supervise has no deadline to miss, and `resume` must not invent a
// schedule for it - a ping to a driver that never agreed to answer one is a wedge report waiting
// to happen.
#[test]
fn resuming_an_unsupervised_watchdog_schedules_nothing() {
	let mut beat = Heartbeat::default();
	beat.arm(None, 0, PERIOD);
	assert!(!beat.supervised());
	assert_eq!(beat.resume(0, PERIOD), 1, "the count is still kept");
	assert_eq!(beat.tick(1_000), Beat::Idle, "and nothing is ever asked");
	assert_eq!(beat.wake_at(), 0);
}

// THE KINDS NOBODY OPENS WHOLE, driven through their counts the way DeviceManager's catalogue keeps them: the
// offered endpoint closed at publication and never counted, a scoped mint counted and refused past the
// declared bound, a `DISCONNECT` refunding one, and the catalogue's `open` refused.
#[test]
fn a_bus_provider_is_reached_only_through_counted_scoped_connections() {
	use driver_protocol::provider::{BLOCK, GPIO_LINES, I2C_BUS};
	for (kind, declared) in [(I2C_BUS, 8u16), (GPIO_LINES, 16u16)] {
		assert!(scoped_only(kind));
		assert!(!keeps_offered_endpoint(kind), "the offered endpoint is closed at publication");
		assert!(!openable(kind), "and `open` refuses the kind");
		// PUBLISHED: nothing counted, since the offered endpoint was closed rather than kept.
		let mut consumers: u16 = 0;
		// MINTED UP TO THE DECLARATION, each one counted.
		for _ in 0..declared {
			assert!(admits_scoped(kind, consumers, declared));
			consumers += 1;
		}
		assert!(!admits_scoped(kind, consumers, declared), "refused past the declared bound");
		// A DISCONNECT gives one place back.
		consumers -= 1;
		assert!(admits_scoped(kind, consumers, declared));
	}
	// EVERY OTHER KIND keeps its offered endpoint, is opened by the catalogue, and is never minted scoped.
	assert!(!scoped_only(BLOCK) && keeps_offered_endpoint(BLOCK) && openable(BLOCK));
	assert!(!admits_scoped(BLOCK, 0, 4));
}

// A PLATFORM DEVICE IS MATCHED BY ANY ID IT ANSWERS TO, and by nothing PCI: a node's `compatible` list is
// a list of names for one device, and a merged row carries a table's signature beside a namespace node's
// hardware id.
#[test]
fn a_platform_rule_matches_any_id_the_device_answers_to_and_its_kind_counts() {
	let mut tpm = Discovered { transport: TRANSPORT_PLATFORM, ..Discovered::default() };
	tpm.add_platform_id(PLATFORM_ID_TABLE, b"TPM2");
	tpm.add_platform_id(PLATFORM_ID_HID, b"MSFT0101");
	let by_table = Match { transport: Some(TRANSPORT_PLATFORM), platform: PlatformId::new(PLATFORM_ID_TABLE, b"TPM2"), ..Match::default() };
	let by_hid = Match { transport: Some(TRANSPORT_PLATFORM), platform: PlatformId::new(PLATFORM_ID_HID, b"MSFT0101"), ..Match::default() };
	assert!(by_table.matches(&tpm) && by_hid.matches(&tpm), "either of the ids the merged row carries");
	let same_text_other_kind = Match { transport: Some(TRANSPORT_PLATFORM), platform: PlatformId::new(PLATFORM_ID_CID, b"MSFT0101"), ..Match::default() };
	assert!(!same_text_other_kind.matches(&tpm), "a hardware id is not a compatible id with the same spelling");
	let mut node = Discovered { transport: TRANSPORT_PLATFORM, ..Discovered::default() };
	node.add_platform_id(PLATFORM_ID_COMPATIBLE, b"tcg,tpm-tis-mmio");
	node.add_platform_id(PLATFORM_ID_COMPATIBLE, b"tcg,tpm_tis");
	let second = Match { transport: Some(TRANSPORT_PLATFORM), platform: PlatformId::new(PLATFORM_ID_COMPATIBLE, b"tcg,tpm_tis"), ..Match::default() };
	assert!(second.matches(&node), "the second string of a compatible list is still the device's");
	// And a platform rule never matches a PCI function, whatever its numbers.
	let pci = Discovered { transport: VIRTIO_PCI, virtio_type: 2, ..Discovered::default() };
	assert!(!by_table.matches(&pci));
	// The const form a generated registry uses is the same id.
	assert_eq!(PlatformId::from_bytes(PLATFORM_ID_TABLE, b"TPM2"), PlatformId::new(PLATFORM_ID_TABLE, b"TPM2").unwrap());
	assert_eq!(PlatformId::new(PLATFORM_ID_HID, &[b'x'; 47]), None, "past the bound");
}

// A SLEEP SUSPENDS AN ONLINE BINDING AND NOTHING ELSE, and a suspended one goes back online or through the teardown.
#[test]
fn a_binding_is_suspended_only_from_online_and_leaves_only_for_online_or_the_teardown() {
	assert!(BindingState::Online.may_move_to(BindingState::Suspended));
	assert!(BindingState::Suspended.may_move_to(BindingState::Online));
	assert!(BindingState::Suspended.may_move_to(BindingState::Stopping), "a device that did not come back is torn down");
	for from in [
		BindingState::Unbound,
		BindingState::Binding,
		BindingState::Stopping,
		BindingState::Backoff,
		BindingState::Failed,
		BindingState::Quarantined,
		BindingState::Disabled,
		BindingState::DependencyPending,
		BindingState::Removed,
	] {
		assert!(!from.may_move_to(BindingState::Suspended), "{} cannot be suspended", core::str::from_utf8(from.name()).unwrap_or("?"));
	}
	for to in [
		BindingState::Unbound,
		BindingState::Binding,
		BindingState::Backoff,
		BindingState::Failed,
		BindingState::Quarantined,
		BindingState::Disabled,
		BindingState::Removed,
	] {
		assert!(!BindingState::Suspended.may_move_to(to), "a suspended binding does not go to {}", core::str::from_utf8(to.name()).unwrap_or("?"));
	}
}

// THE SLEEP'S ANSWERS MOVE THE BINDING ONLY IN THE STATE THEIR QUESTION WAS ASKED IN: `SUSPENDED` from `Online`, a
// refusal leaving it there, `RESUMED` from `Suspended` - back to `Online`, or through the teardown as a retryable
// failure for a device that did not come back.
#[test]
fn the_sleep_answers_move_a_binding_only_where_they_were_asked() {
	use driver_protocol::{SuspendOutcome, Suspended};
	let done = BindingEvent::Suspended { generation: 7, answer: Suspended { outcome: SuspendOutcome::Done, awake_by_ms: 0 } };
	let armed = BindingEvent::Suspended { generation: 7, answer: Suspended { outcome: SuspendOutcome::DoneWakeArmed, awake_by_ms: 0 } };
	let refused = BindingEvent::Suspended { generation: 7, answer: Suspended { outcome: SuspendOutcome::Refused(DriverFailureCode::DeviceNotResponding), awake_by_ms: 0 } };
	for event in [done, armed] {
		assert!(reduce_event(BindingState::Online, event) == EventDecision::Admitted { event, next_state: Some(BindingState::Suspended), cause: None, planned_stop: false });
	}
	assert!(reduce_event(BindingState::Online, refused) == EventDecision::Admitted { event: refused, next_state: None, cause: None, planned_stop: false }, "a refusal fails the suspend and leaves the driver online");
	for state in [BindingState::Binding, BindingState::Stopping, BindingState::Suspended] {
		assert!(reduce_event(state, done) == EventDecision::Refused, "a SUSPENDED outside Online is refused");
	}
	let back = BindingEvent::Resumed { generation: 7, back: true };
	let lost = BindingEvent::Resumed { generation: 7, back: false };
	assert!(reduce_event(BindingState::Suspended, back) == EventDecision::Admitted { event: back, next_state: Some(BindingState::Online), cause: None, planned_stop: false });
	let cause = FailureCause::DriverReported(DriverFailureCode::DeviceNotResponding);
	assert!(reduce_event(BindingState::Suspended, lost) == EventDecision::Admitted { event: lost, next_state: Some(BindingState::Stopping), cause: Some(cause), planned_stop: false });
	assert!(cause.retryable(), "a device that did not come back is rebound");
	assert!(reduce_event(BindingState::Online, back) == EventDecision::Refused, "a RESUMED outside Suspended is refused");
	assert_eq!(done.generation(), 7);
	assert_eq!(lost.generation(), 7);
	// A suspended binding is asked to stop at a shutdown like an online one: its control path is live.
	assert!(shutdown_step(BindingState::Suspended, true, false) == ShutdownStep::AskItToStop);
	// And a crash while suspended is a crash: the teardown takes it.
	assert!(reduce_event(BindingState::Suspended, BindingEvent::Exited { generation: 7 }) == EventDecision::Admitted { event: BindingEvent::Exited { generation: 7 }, next_state: Some(BindingState::Stopping), cause: Some(FailureCause::DriverExited), planned_stop: false });
}

// THE WATCHDOG AFTER A SLEEP starts again a whole period away and counts nothing: a PING outstanding when the binding
// suspended is forgotten rather than expired against the sleep.
#[test]
fn a_watchdog_restarted_after_a_sleep_forgets_the_outstanding_ping_and_counts_no_miss() {
	let mut beat = Heartbeat::default();
	beat.arm(Some(100), 0, 50);
	let Beat::Ask(_) = beat.tick(50) else { panic!("a ping is due at the period") };
	beat.asked(50, Some(50));
	assert!(beat.awaiting());
	// The sleep: nothing ticks it, and the outstanding ping's deadline passes long before the resume.
	beat.restart(10_000, 50);
	assert!(!beat.awaiting(), "the outstanding ping is forgotten");
	assert_eq!(beat.missed(), 0, "a sleep is not a miss");
	assert!(!beat.expire(10_001), "nothing expires against the sleep");
	assert!(beat.tick(10_001) == Beat::Idle, "the next ping is a whole period away");
	assert!(matches!(beat.tick(10_050), Beat::Ask(_)));
	// An unsupervised watchdog stays unsupervised.
	let mut none = Heartbeat::default();
	none.restart(10, 50);
	assert!(!none.supervised());
}

// The body of a message, as the manager reads it: what follows the tag.
fn root_body(message: &[u8]) -> &[u8] {
	message.strip_prefix(SystemRoot::TAG).expect("both messages go under the one tag")
}

#[test]
fn the_system_root_is_the_device_behind_the_probe_and_no_other() {
	// Two controllers of one driver, a third of another, and a platform device - and the volume is
	// on the third position, behind a position whose probe could not be minted.
	let probes = [BindingId::new(0, 4, 0, 11), BindingId::new(0, 5, 0, 12), BindingId::new(0, 9, 0, 13), BindingId::platform(7, 14)];
	let mut root = SystemRoot::default();
	for &id in &probes {
		assert!(root.protects(true, id), "until somebody says, every device that could hold the volume is protected");
		assert!(!root.protects(false, id), "and a driver loaded from the volume never held it");
	}
	root.resolve(root_body(&SystemRoot::disk_message(2)), &probes);
	assert!(root == SystemRoot::Disk(probes[2]));
	assert!(root.protects(true, probes[2]));
	assert!(!root.protects(true, probes[0]) && !root.protects(true, probes[1]) && !root.protects(true, probes[3]), "a sibling of the same driver is an ordinary device");
	// A REBIND MINTS A NEW GENERATION AND IS STILL THAT DISK; a device that takes the array slot the
	// disk had is not.
	assert!(root.protects(true, probes[2].rebound(99)));
	assert!(!root.protects(true, BindingId::new(0, 10, 0, 13)), "the generation is not the identity");
	// ONCE FOR THE BOOT. A later message cannot move the protection or lift it.
	for later in [&SystemRoot::disk_message(0)[..], &SystemRoot::memory_message()[..]] {
		root.resolve(root_body(later), &probes);
		assert!(root == SystemRoot::Disk(probes[2]), "a later message cannot retarget the decision");
	}
	// A platform device is named by its number and never by an address.
	let mut platform = SystemRoot::Unknown;
	platform.resolve(root_body(&SystemRoot::disk_message(3)), &probes);
	assert!(platform.protects(true, BindingId::platform(7, 30)) && !platform.protects(true, BindingId::platform(8, 14)) && !platform.protects(true, BindingId::new(0, 0, 0, 14)));
}

#[test]
fn a_memory_root_protects_no_disk_and_a_malformed_message_clears_nothing() {
	let probes = [BindingId::new(0, 4, 0, 11), BindingId::new(0, 5, 0, 12)];
	let mut memory = SystemRoot::Unknown;
	memory.resolve(root_body(&SystemRoot::memory_message()), &probes);
	assert!(memory == SystemRoot::Memory);
	assert!(probes.iter().all(|&id| !memory.protects(true, id)), "a volume in memory is on no disk");

	let out_of_range = SystemRoot::disk_message(2);
	let furthest = SystemRoot::disk_message(u32::MAX);
	let disk = SystemRoot::disk_message(0);
	let mut longer = disk.to_vec();
	longer.push(0);
	let mut memory_with_index = SystemRoot::memory_message().to_vec();
	memory_with_index.extend_from_slice(&[0; 4]);
	for body in [&[][..], &[0][..], &[3][..], &[1][..], root_body(&disk[..10]), root_body(&longer), root_body(&memory_with_index), root_body(&out_of_range), root_body(&furthest)] {
		let mut root = SystemRoot::Unknown;
		root.resolve(body, &probes);
		assert!(root == SystemRoot::Unknown, "a message that names nothing leaves the root unknown: {body:?}");
	}
	// A HAND-OFF WITH NO PROBES has no position an index could name.
	let mut root = SystemRoot::Unknown;
	root.resolve(root_body(&disk), &[]);
	assert!(root == SystemRoot::Unknown);
	// AND A MALFORMED MESSAGE DOES NOT SPEND THE ONE ANSWER.
	root.resolve(root_body(&disk), &probes);
	assert!(root == SystemRoot::Disk(probes[0]));
}

#[test]
fn the_probe_position_names_the_same_device_whatever_order_the_disks_published_in() {
	// The two publication orders of one machine. The positions are the sorted hand-off's, so the same
	// message protects the same device in both.
	let first = ProviderId::new(BindingId::new(0, 4, 0, 1), 0, 7);
	let second = ProviderId::new(BindingId::new(0, 9, 0, 2), 1, 7);
	for published in [[first, second], [second, first]] {
		let entries = published.map(Some);
		let mut slots = [0, 1];
		sort_probe_slots(&mut slots, &entries, |&id| id);
		let identities = slots.map(|slot| entries[slot].unwrap().binding);
		let mut root = SystemRoot::Unknown;
		root.resolve(root_body(&SystemRoot::disk_message(1)), &identities);
		assert!(root == SystemRoot::Disk(second.binding), "position one is the higher address, whoever published first");
	}
}
