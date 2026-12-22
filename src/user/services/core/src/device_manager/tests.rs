use super::*;
use driver_binding::Admission;
use service_logic::driver_settings::DriverSettings;
use service_logic::restart_policy::{Attempts, Kind, Policy};

// Development boot exercises the real catalogue and the real kernel handle table. The provider
// has no consumer, so its offered endpoint remains the catalogue's responsibility at withdrawal.
// A recorder in a host test cannot establish that this syscall closes the actual endpoint.
pub fn unopened_provider_withdrawal() {
	let (server, offered) = channel().expect("withdrawal fixture channel");
	let binding = BindingId::new(0, 0, 0, 1);
	let mut catalogue = Catalogue::new();
	catalogue.entries.push(Some(Provider { id: ProviderId::new(binding, 0, 1), kind: driver_protocol::provider::BLOCK, token: 1, handle: offered, consumers: 0, name: [0; driver_protocol::MAX_PROVIDER_NAME], name_len: 0 }));
	let mut bytes = [0; 128];
	assert!(matches!(try_recv(server, &mut bytes), Polled::Empty));
	assert_eq!(catalogue.withdraw_binding(binding), 1);
	assert!(catalogue.entries.iter().all(Option::is_none));
	let closed = matches!(try_recv(server, &mut bytes), Polled::Closed);
	if !closed {
		debug_write(b"DeviceManager: unopened provider withdrawal failed to close its real channel\n");
	}
	assert!(closed, "an unopened provider's real endpoint must close when its binding ends");
	assert_eq!(catalogue.withdraw_binding(binding), 0, "duplicate withdrawal owns nothing");
	let (subscriber, stream) = channel().expect("late subscriber channel");
	assert!(catalogue.subscribe_stream(driver_protocol::provider::BLOCK, subscriber));
	assert!(matches!(try_recv(stream, &mut bytes), Polled::Empty), "a late subscriber sees no stale publication");
	// A late subscriber gets no stale publication. Reusing the slot under the next binding
	// does not let another withdrawal of the old binding close the replacement's endpoint.
	let (replacement_server, replacement_offered) = channel().expect("replacement fixture channel");
	let replacement = binding.rebound(2);
	catalogue.entries[0] = Some(Provider { id: ProviderId::new(replacement, 0, 2), kind: driver_protocol::provider::BLOCK, token: 1, handle: replacement_offered, consumers: 0, name: [0; driver_protocol::MAX_PROVIDER_NAME], name_len: 0 });
	assert_eq!(catalogue.withdraw_binding(binding), 0);
	assert!(matches!(try_recv(replacement_server, &mut bytes), Polled::Empty));
	assert_eq!(catalogue.withdraw_binding(replacement), 1);
	assert!(matches!(try_recv(replacement_server, &mut bytes), Polled::Closed));
	let PolledCaps::Message { len, handles } = try_recv_caps(stream, &mut bytes) else { panic!("withdrawal announcement missing") };
	assert!(handles.is_empty());
	let mut frame_handles = wire::Handles::new();
	let gone = proto::system::provider_catalogue::subscribe_read(&bytes[..len], &mut frame_handles).expect("withdrawal frame");
	assert!(!gone.live && gone.binding_generation == replacement.generation);
	catalogue.close_subscriptions();
	close(stream);
	close(server);
	close(replacement_server);
	debug_write(b"DeviceManager: unopened provider withdrawal closed its real channel\n");
}

// A BUS PROVIDER'S OFFERED ENDPOINT IS CLOSED AT PUBLICATION AND NEVER COUNTED, which the host-tested rule in
// `driver-binding` cannot show: that is about numbers, and this is about the real handle. An `i2c-bus` and a
// `gpio-lines` provider go through the real `publish_all` with real channels, and the far end of each offered
// endpoint is found closed, each entry holding no handle and counting no consumer - and the catalogue's `open`
// refuses both, since a bus is only ever reached through a connection scoped to one address or one line.
pub fn scoped_bus_publication() {
	static BUS: Entry = Entry { name: b"bus-publication-fixture", artifact: b"", bootstrap: false, priority: 0, requires: &[], provides: &[(driver_protocol::provider::I2C_BUS, 1, 8), (driver_protocol::provider::GPIO_LINES, 1, 16)], heartbeat_deadline: None, suspend_deadline: None, rules: &[] };
	let binding = BindingId::new(0, 0, 0, 1);
	let mut catalogue = Catalogue::new();
	let mut offers = Offers::new();
	let (i2c_far, i2c_offered) = channel().expect("i2c-bus fixture channel");
	let (gpio_far, gpio_offered) = channel().expect("gpio-lines fixture channel");
	assert!(offers.push(driver_protocol::provider::I2C_BUS, 0, &[], i2c_offered));
	assert!(offers.push(driver_protocol::provider::GPIO_LINES, 1, &[], gpio_offered));
	assert_eq!(catalogue.publish_all(binding, &BUS, &mut offers), 2, "both bus providers are published");
	let mut bytes = [0; 128];
	for far in [i2c_far, gpio_far] {
		let closed = matches!(try_recv(far, &mut bytes), Polled::Closed);
		if !closed {
			debug_write(b"DeviceManager: a bus provider's offered endpoint was kept at publication\n");
		}
		assert!(closed, "a bus provider's offered endpoint is closed at publication: it would reach the whole controller");
		close(far);
	}
	for provider in catalogue.entries.iter().flatten() {
		assert_eq!(provider.handle, 0, "the offered endpoint is not kept");
		assert_eq!(outstanding(provider), 0, "and not counted against `consumers`");
	}
	let infos: Vec<proto::system::ProviderInfo> = catalogue.entries.iter().flatten().map(|provider| provider_info_wire(provider, true)).collect();
	{
		let nodes: [Node; 0] = [];
		let both = Scope::of(&[driver_protocol::provider::I2C_BUS, driver_protocol::provider::GPIO_LINES]).expect("two kinds are a subset");
		let mut view = CatalogueView { catalogue: &mut catalogue, nodes: &nodes, scope: both };
		use proto::system::provider_catalogue::Service;
		for info in infos {
			assert_eq!(view.open(info), Err(proto::system::Error::Denied), "a bus is never opened whole, whatever the connection's scope admits");
		}
	}
	assert_eq!(catalogue.withdraw_binding(binding), 2);
	debug_write(b"DeviceManager: a bus provider's offered endpoint was closed at publication and counted nothing\n");
}

// Real waitable handles drive the production shutdown composition. The ready endpoint represents
// a process-exit event without spawning another driver or touching a real device in this fixture.
pub fn pending_shutdown_outcomes() {
	for ready in [true, false] {
		let (event, peer) = channel().expect("shutdown fixture channel");
		if ready {
			assert!(try_send(peer, b"exited", 0));
		}
		let mut node = Node::new(0, &DeviceInfo::default(), Vec::new());
		node.id = node.id.rebound(1);
		node.record.move_to(BindingState::Binding, None);
		node.record.move_to(BindingState::Stopping, None);
		let deadline = clock().saturating_add(1);
		node.teardown = Some(Teardown { pending: driver_binding::Pending { process: event, claim: 0, domain: 0, exited: false, state: Some(driver_binding::CLAIM_FREE) }, deadline, landed: None, cause: FailureCause::Stopped, retrying: false, planned_stop: true, intent: driver_binding::StopIntent::Shutdown, began_at: 0, quiet: false });
		let mut catalogue = Catalogue::new();
		let mut bytes = [0; 128];
		settle_shutdown_node(&mut node, &mut catalogue, &mut bytes, deadline);
		assert!(node.teardown.is_none());
		assert!(node.record.state == if ready { BindingState::Stopping } else { BindingState::Quarantined });
		assert!(matches!(try_recv(peer, &mut bytes), Polled::Closed));
		close(peer);
	}
	planned_stop_deadlines();
	debug_write(b"DeviceManager: pending shutdown confirmations and timeout classified\n");
}

// Exercise real STOPPED decoding before and after expiry through both supervision callers.
//
// AND WITH THE DRIVER GONE BEFORE ITS ANSWER IS READ, which is what a real driver does: it sends
// STOPPED and exits, so one drain reads the frame and then the closed channel. That closure is the
// teardown's consequence, not a second outcome - read as one, it captured every clean stop as a
// `driver-exited` incident and overwrote a forced stop's `hung` with the same.
//
// EVERY CASE IS A CONVERSATION THAT HAPPENED: the `STOP` goes out through the helper every planned stop uses and is taken
// off the driver's end before that end answers, because an answer to a question that was never delivered certifies
// nothing. And no case is forced by a clock of its own making - the supervision paths run as they do in the loops, and
// what they find on the channel is what decides.
//
// A TIMELY ANSWER IS LEFT UNREAD UNTIL ITS DEADLINE HAS PASSED, which is the case this exists for: a manager busy elsewhere
// reads late, and the driver answered in time. The waiting is done here, outside the paths under test.
fn planned_stop_deadlines() {
	// WHOSE BOUND ENDS THE STOP. Ordinary supervision has the node's own deadline; a shutdown has the earlier of that and
	// its overall one, so both orders are here - and in each the later of the two is still ahead when the answer is queued.
	const FAR: u64 = 6000;
	#[derive(Clone, Copy, PartialEq, Eq)]
	enum Bound {
		Supervision,
		ShutdownNodeFirst,
		ShutdownOverallFirst,
	}
	for bound in [Bound::Supervision, Bound::ShutdownNodeFirst, Bound::ShutdownOverallFirst] {
		for (timely, exits) in [(true, false), (true, true), (false, false), (false, true)] {
			let mut confirmed = false;
			// A TIMELY SETUP THE CLOCK RAN PAST IS NOT A TIMELY CASE, so it is thrown away and set up again - a slow machine
			// can lose a tick anywhere - and a machine that loses every one of these has not shown the case at all.
			for _ in 0..32 {
				let (control, driver) = channel().expect("stop deadline fixture channel");
				let mut node = Node::new(0, &DeviceInfo::default(), Vec::new());
				node.id = node.id.rebound(1);
				assert!(node.record.move_to(BindingState::Binding, None));
				node.binding = Some(Binding { domain: 0, process: 0, channel: control, claim: 0, key: ClaimKey::default() });
				node.stop_intent = driver_binding::StopIntent::OperatorDisable;
				assert!(node.record.move_to(BindingState::Stopping, None));
				let mut bytes = [0; 128];
				assert!(send_stop(&mut node), "the synthetic driver's queue has room for its STOP");
				let Polled::Message { len, .. } = try_recv(driver, &mut bytes) else { panic!("the STOP reached the driver's end") };
				assert!(driver_protocol::Header::decode(&bytes[..len]).is_ok_and(|header| header.opcode == driver_protocol::Opcode::Stop), "and it is a STOP");

				// The deadlines, before the answer.
				let deadline = clock().saturating_add(if timely { 3 } else { 1 });
				let later = deadline.saturating_add(FAR);
				let overall = match bound {
					Bound::Supervision => 0,
					Bound::ShutdownNodeFirst => later,
					Bound::ShutdownOverallFirst => deadline,
				};
				node.stop_deadline = if bound == Bound::ShutdownOverallFirst { later } else { deadline };
				if !timely {
					sleep_until(deadline);
					assert!(clock() >= deadline, "a late answer is sent after the deadline and not near it");
				}
				assert!(send_frame(driver, driver_protocol::Opcode::Stopped, node.id.generation, &[], 0, 0));
				let sent_by = clock();
				if exits {
					close(driver);
				}
				assert!(sent_by < later, "the later bound was still ahead when the answer was queued");
				if timely {
					if sent_by >= deadline {
						close(control);
						if !exits {
							close(driver);
						}
						continue;
					}
					sleep_until(deadline.saturating_add(1));
					assert!(clock() > deadline, "the answer is read after the deadline it met");
				}
				confirmed = true;

				let mut catalogue = Catalogue::new();
				if bound == Bound::Supervision {
					// The loops' own order: the channels are read, then the events reduced. Bounded, because every case here is
					// decided by what is already on the channel.
					for _ in 0..4 {
						tick_heartbeats(core::slice::from_mut(&mut node), &mut bytes);
						let _ = advance(&mut node, b"stop-deadline-fixture", &mut catalogue);
					}
				} else {
					settle_shutdown_node(&mut node, &mut catalogue, &mut bytes, overall);
				}
				let closure_recorded = node.incident_report.as_ref().is_some_and(|report| report.cause == FailureCause::DriverExited);
				if closure_recorded {
					debug_write(b"DeviceManager: a driver's channel closing after its stop was recorded as an incident\n");
				}
				assert!(!closure_recorded, "the channel of a binding its teardown has taken closing is not a second outcome");
				assert!(node.binding.is_none() && node.teardown.is_none());
				assert!(node.record.state == BindingState::Disabled);
				assert_eq!(node.stop_deadline, 0);
				let forced = node.incident_report.as_ref().is_some_and(|report| report.cause == FailureCause::Hung);
				if forced == timely {
					debug_write(b"DeviceManager: STOPPED deadline ordering misclassified a planned stop\n");
				}
				assert_eq!(forced, !timely, "a STOPPED that arrived in time certifies a clean stop however late it is read, and a late one never does");
				assert_eq!(node.incident_report.is_none(), timely);
				if !exits {
					assert!(matches!(try_recv(driver, &mut bytes), Polled::Closed));
					close(driver);
				}
				break;
			}
			if !confirmed {
				debug_write(b"DeviceManager: the clock ran past every timely STOPPED this fixture set up\n");
			}
			assert!(confirmed, "each case has to have been seen, the timely ones above all");
		}
	}
}

// ONE BIND OF A FIXTURE'S NODE AS FAR AS ITS CLAIM: what it was admitted on, or None for one that was refused. Its holdings
// are empty, which keeps the fixture away from real devices while still taking the manager's own paths.
fn claim_next(node: &mut Node) -> Option<Admission> {
	let admitted = node.admit_bind_attempt(clock())?;
	node.claim_admitted();
	node.retry_at = 0;
	node.id = node.id.rebound(node.id.generation + 1);
	node.running = (node.candidate < node.candidates.len()).then_some(node.candidate);
	node.binding = Some(Binding { domain: 0, process: 0, channel: 0, claim: 0, key: ClaimKey::default() });
	assert!(node.record.move_to(BindingState::Binding, None));
	Some(admitted)
}

// Its driver came up.
fn come_up(node: &mut Node, catalogue: &mut Catalogue) {
	assert!(node.push(BindingEvent::Ready { generation: node.id.generation }));
	let _ = advance(node, b"restart-fixture", catalogue);
	assert!(node.record.state == BindingState::Online);
}

// Its driver ended: the fault, and then the teardown that has nothing to wait for.
fn fall_over(node: &mut Node, catalogue: &mut Catalogue) -> Step {
	assert!(node.push(BindingEvent::Exited { generation: node.id.generation }));
	let _ = advance(node, b"restart-fixture", catalogue);
	let step = advance(node, b"restart-fixture", catalogue);
	assert!(node.teardown.is_none() && node.binding.is_none());
	step
}

// Its device did not come back from a sleep, said the way a driver says it.
fn lose_to_a_sleep(node: &mut Node, catalogue: &mut Catalogue) -> Step {
	assert!(node.record.move_to(BindingState::Suspended, None));
	assert!(node.push(BindingEvent::Resumed { generation: node.id.generation, back: false }));
	let _ = advance(node, b"restart-fixture", catalogue);
	let step = advance(node, b"restart-fixture", catalogue);
	assert!(node.teardown.is_none() && node.binding.is_none());
	step
}

// Exercise the production Node admission, READY/fault reducer and live policy actions.
pub fn boot_attempt_budget() {
	let shipped = Kind::Driver.shipped();
	let Attempts::Finite(most) = shipped.attempts else { panic!("the shipped policy of a driver has a limit") };
	let mut node = Node::new(0, &DeviceInfo::default(), Vec::new());
	let mut catalogue = Catalogue::new();
	for spent in 1..=most {
		node.incident = Incident { opened: true, deadline: 0, teardown_reserve: 0 };
		assert!(claim_next(&mut node) == Some(Admission::Automatic));
		come_up(&mut node, &mut catalogue);
		if node.spent(clock()) != spent {
			debug_write(b"DeviceManager: READY refunded the automatic-attempt budget\n");
		}
		assert_eq!(node.spent(clock()), spent, "READY alone does not end a run of failures");
		assert!(!node.incident.opened);
		// The online fault must replace an expired deadline, without replacing the count.
		node.incident = Incident { opened: true, deadline: 1, teardown_reserve: 0 };
		assert!(node.push(BindingEvent::Exited { generation: node.id.generation }));
		let _ = advance(&mut node, b"budget-fixture", &mut catalogue);
		assert_eq!(node.spent(clock()), spent, "an online fault opens time, not automatic attempts");
		assert!(node.incident.opened && (node.incident.deadline == 0 || node.incident.deadline > 1));
		let _ = advance(&mut node, b"budget-fixture", &mut catalogue);
		assert!(node.teardown.is_none());
		assert!(node.record.state == if spent < most { BindingState::Backoff } else { BindingState::Failed });
		if spent < most {
			assert_eq!(node.retry_at, node.retries.streak.failed_at().expect("a failure is counted") + shipped.wait_ticks(spent), "each wait is the policy's, from the failure on");
		}
	}
	assert_eq!(node.record.attempts, most);
	assert!(node.allowance(clock()).is_none());
	assert!(node.admit_bind_attempt(clock()).is_none());
	apply_policy(core::slice::from_mut(&mut node), 0, proto::system::PolicyVerb::Disable, "", &mut catalogue);
	apply_policy(core::slice::from_mut(&mut node), 0, proto::system::PolicyVerb::Enable, "", &mut catalogue);
	assert_eq!(node.spent(clock()), most, "disable/enable cannot replenish the budget");
	assert!(node.allowance(clock()).is_none());

	for already_spent in [0, 1, most] {
		let mut node = Node::new(0, &DeviceInfo::default(), Vec::new());
		for _ in 0..already_spent {
			node.retries.streak.charge();
		}
		assert!(node.record.record_failure(FailureCause::DriverMissing));
		apply_policy(core::slice::from_mut(&mut node), 0, proto::system::PolicyVerb::Retry, "", &mut catalogue);
		apply_policy(core::slice::from_mut(&mut node), 0, proto::system::PolicyVerb::Disable, "", &mut catalogue);
		assert!(!node.retry_pending && !node.retry_once && !node.restart_requested, "disable cancels a pending operator request");
		apply_policy(core::slice::from_mut(&mut node), 0, proto::system::PolicyVerb::Enable, "", &mut catalogue);
		assert_eq!(node.spent(clock()), already_spent);
		assert!(!node.retry_once && !node.retry_pending, "enable cannot revive a cancelled allowance");
		assert_eq!(node.allowance(clock()).is_some(), already_spent < most);
		assert!(node.record.record_failure(FailureCause::DriverMissing));
		apply_policy(core::slice::from_mut(&mut node), 0, proto::system::PolicyVerb::Retry, "", &mut catalogue);
		assert_eq!(node.spent(clock()), already_spent, "an operator grant must preserve automatic spending");
		assert!(node.retry_once && node.retry_pending && node.allowance(clock()) == Some(Admission::Operator));
		node.incident = Incident { opened: true, deadline: 300, teardown_reserve: 50 };
		assert!(node.admit_bind_attempt(250).is_none(), "an operator cannot spend the teardown reserve");
		assert!(node.retry_pending);
		let admitted = node.admit_bind_attempt(20).expect("an operator's attempt is admitted whatever the count says");
		assert!(admitted == Admission::Operator);
		node.refund_unclaimed_attempt(admitted);
		assert!(node.retry_pending && !node.finish_operator_attempt(), "a refused claim cannot spend the operator grant");
		assert_eq!(node.spent(clock()), already_spent);
		spend_candidate(&mut node);
		assert!(node.allowance(clock()).is_some(), "an unstarted candidate cannot spend the operator grant");
		assert!(node.admit_bind_attempt(30) == Some(Admission::Operator));
		node.claim_admitted();
		assert_eq!(node.spent(clock()), already_spent);
		assert_eq!(node.record.attempts, 1);
		assert!(!node.retry_pending && node.retry_once);
		assert!(node.allowance(clock()).is_none() && node.admit_bind_attempt(40).is_none(), "the operator grant cannot admit a second attempt");
		// A retryable failure before READY must stop even when automatic spending is still 0/1.
		node.incident = Incident { opened: true, deadline: 0, teardown_reserve: 0 };
		node.id = node.id.rebound(1);
		node.binding = Some(Binding { domain: 0, process: 0, channel: 0, claim: 0, key: ClaimKey::default() });
		assert!(node.record.move_to(BindingState::Binding, None));
		assert!(matches!(fall_over(&mut node, &mut catalogue), Step::NextCandidate));
		assert!(node.record.state == BindingState::Failed, "a failed operator attempt cannot enter automatic Backoff");
		assert!(node.finish_operator_attempt(), "the completed operator attempt stops automatic fallback");
		assert!(!node.finish_operator_attempt());
		assert_eq!(node.spent(clock()), already_spent);
	}
	debug_write(b"DeviceManager: boot attempt budget and one-shot operator retry verified\n");
}

// A DEVICE THAT DOES NOT COME BACK FROM A SLEEP IS BOUND AGAIN ON THE SLEEP'S ACCOUNT, through the suspend, the driver's
// answer, the teardown and the admission a real one goes through - and what comes after that one bind is on the policy's.
pub fn sleep_rebinds() {
	let entry = policed_entry();
	let mut catalogue = Catalogue::new();

	// EVERY SLEEP OF A LONG BOOT, with the count at its limit: the bind that follows is admitted and charged nothing.
	let mut rules = Rules::new();
	let mut node = governed(&mut rules, entry, Policy { attempts: Attempts::Finite(1), ..Kind::Driver.shipped() });
	assert!(claim_next(&mut node) == Some(Admission::Automatic));
	for _ in 0..5 {
		come_up(&mut node, &mut catalogue);
		assert!(matches!(lose_to_a_sleep(&mut node, &mut catalogue), Step::Again), "the bind after a sleep is not the count's to refuse");
		assert!(node.record.state == BindingState::Backoff && node.retry_at != 0);
		// A CLAIM THAT IS REFUSED LEAVES THE GRANT where it was, and takes nothing from the count.
		let admitted = node.admit_bind_attempt(clock()).expect("the grant admits");
		assert!(admitted == Admission::FreeRebind);
		node.refund_unclaimed_attempt(admitted);
		assert_eq!(node.spent(clock()), 1);
		assert!(claim_next(&mut node) == Some(Admission::FreeRebind));
		assert_eq!(node.spent(clock()), 1, "it is charged to nobody");
		assert!(node.allowance(clock()).is_none(), "and there is one of it");
	}
	// IT FAILS BEFORE IT IS UP, and what is asked then is what the policy has left: nothing.
	assert!(matches!(fall_over(&mut node, &mut catalogue), Step::NextCandidate));
	assert!(node.record.state == BindingState::Failed);

	// WITH A LIMIT OF ONE, WELL FOR LONG ENOUGH: the free bind leaves the count at nothing spent, so the failure of that
	// bind has exactly one more after it.
	let mut rules = Rules::new();
	let mut node = governed(&mut rules, entry, Kind::Driver.shipped());
	// No interval an operator can ask for is this short, and none can be waited for here.
	node.retries.policies = alloc::vec![Policy { attempts: Attempts::Finite(1), reset_after: 0, ..Kind::Driver.shipped() }];
	assert!(claim_next(&mut node) == Some(Admission::Automatic));
	come_up(&mut node, &mut catalogue);
	assert_eq!(node.spent(clock()), 0, "it has been well for as long as its policy asks");
	assert!(matches!(lose_to_a_sleep(&mut node, &mut catalogue), Step::Again));
	assert_eq!(node.spent(clock()), 0);
	assert!(claim_next(&mut node) == Some(Admission::FreeRebind));
	assert_eq!(node.spent(clock()), 0);
	assert!(matches!(fall_over(&mut node, &mut catalogue), Step::Again), "the policy's one attempt is still there");
	assert!(claim_next(&mut node) == Some(Admission::Automatic));
	assert_eq!(node.spent(clock()), 1);
	assert!(matches!(fall_over(&mut node, &mut catalogue), Step::NextCandidate));
	assert!(node.record.state == BindingState::Failed);

	// THREE SPENT, AND THE LIMIT LOWERED TO ONE WHILE IT RUNS: the sleep's bind is admitted above the limit, the count
	// stays where it was, and nothing follows a failure of it.
	let mut rules = Rules::new();
	let mut node = governed(&mut rules, entry, Policy { attempts: Attempts::Finite(3), ..Kind::Driver.shipped() });
	for _ in 0..2 {
		assert!(claim_next(&mut node) == Some(Admission::Automatic));
		assert!(matches!(fall_over(&mut node, &mut catalogue), Step::Again));
	}
	assert!(claim_next(&mut node) == Some(Admission::Automatic));
	come_up(&mut node, &mut catalogue);
	assert!(send_policy(&mut rules, core::slice::from_mut(&mut node), 2, entry, Policy { attempts: Attempts::Finite(1), ..Kind::Driver.shipped() }));
	assert!(node.record.state == BindingState::Online, "a driver that is up is not what the new limit is about");
	assert!(matches!(lose_to_a_sleep(&mut node, &mut catalogue), Step::Again));
	assert!(send_policy(&mut rules, core::slice::from_mut(&mut node), 3, entry, Policy { attempts: Attempts::Finite(1), delay: 5000, max_delay: 5000, ..Kind::Driver.shipped() }));
	assert!(node.record.state == BindingState::Backoff, "a sleep's bind is not the policy's to take");
	assert!(claim_next(&mut node) == Some(Admission::FreeRebind));
	assert_eq!(node.spent(clock()), 3);
	assert!(matches!(fall_over(&mut node, &mut catalogue), Step::NextCandidate));
	assert!(node.record.state == BindingState::Failed && node.allowance(clock()).is_none());

	// A DISABLE TAKES THE GRANT AWAY, and so does a teardown that does not confirm.
	let mut rules = Rules::new();
	let mut node = governed(&mut rules, entry, Policy { attempts: Attempts::Finite(1), ..Kind::Driver.shipped() });
	assert!(claim_next(&mut node) == Some(Admission::Automatic));
	come_up(&mut node, &mut catalogue);
	assert!(matches!(lose_to_a_sleep(&mut node, &mut catalogue), Step::Again));
	apply_policy(core::slice::from_mut(&mut node), 0, proto::system::PolicyVerb::Disable, "", &mut catalogue);
	assert!(node.record.state == BindingState::Disabled && node.allowance(clock()).is_none());

	let mut node = governed(&mut rules, entry, Policy { attempts: Attempts::Finite(1), ..Kind::Driver.shipped() });
	assert!(claim_next(&mut node) == Some(Admission::Automatic));
	come_up(&mut node, &mut catalogue);
	assert!(node.record.move_to(BindingState::Suspended, None));
	assert!(node.push(BindingEvent::Resumed { generation: node.id.generation, back: false }));
	let _ = advance(&mut node, b"restart-fixture", &mut catalogue);
	let (silent, peer) = channel().expect("a process that does not end");
	if let Some(teardown) = node.teardown.as_mut() {
		teardown.pending.process = silent;
		teardown.pending.exited = false;
		teardown.deadline = 1;
	}
	assert!(matches!(advance(&mut node, b"restart-fixture", &mut catalogue), Step::Done));
	close(peer);
	assert!(node.record.state == BindingState::Quarantined && node.allowance(clock()).is_none() && node.retry_due() == 0, "a device that may still be live is not bound again");
	debug_write(b"DeviceManager: a sleep's rebind is free once, whatever the count is\n");
}

// WHAT A CHANGED SETTING DOES TO A DEVICE THAT IS WAITING, sent the way the supervisor sends it.
pub fn restart_settings() {
	let entry = policed_entry();
	let mut catalogue = Catalogue::new();
	let slow = Policy { attempts: Attempts::Finite(3), delay: 1000, backoff: 1, max_delay: 1000, ..Kind::Driver.shipped() };
	let mut rules = Rules::new();
	let mut node = governed(&mut rules, entry, slow);
	for _ in 0..2 {
		assert!(claim_next(&mut node) == Some(Admission::Automatic));
		assert!(matches!(fall_over(&mut node, &mut catalogue), Step::Again));
	}
	let failed_at = node.retries.streak.failed_at().expect("two failures are counted");
	assert_eq!(node.retry_at, failed_at + slow.wait_ticks(2));

	// THE WAIT MOVES, counted from the failure and not from the change.
	assert!(send_policy(&mut rules, core::slice::from_mut(&mut node), 2, entry, Policy { delay: 3000, max_delay: 3000, ..slow }));
	assert_eq!(node.retry_at, failed_at + 3 * TICKS_PER_SECOND);
	// THE SAME REVISION AGAIN IS ANSWERED AND CHANGES NOTHING, an older one is not answered, and neither is one cut short.
	assert!(send_policy(&mut rules, core::slice::from_mut(&mut node), 2, entry, slow));
	assert!(!send_policy(&mut rules, core::slice::from_mut(&mut node), 1, entry, slow));
	let whole = DriverSettings { revision: 9, default: slow, named: Vec::new() }.encode();
	assert!(rules.install(&whole[..whole.len() - 1], core::slice::from_mut(&mut node)).is_none());
	assert_eq!(node.retry_at, failed_at + 3 * TICKS_PER_SECOND);

	// A CHAIN WITHOUT THE TIME FOR THE WAIT ENDS AND THE WAIT DOES NOT: the tick and the count are kept, and the standing
	// loop opens a chain of its own for the bind.
	node.incident = Incident { opened: true, deadline: clock() + 1, teardown_reserve: 0 };
	assert!(send_policy(&mut rules, core::slice::from_mut(&mut node), 3, entry, slow));
	assert!(!node.incident.opened && node.record.state == BindingState::Backoff);
	assert_eq!(node.retry_due(), failed_at + slow.wait_ticks(2));
	assert_eq!(node.retry_due_in_this_pass(), 0, "no bring-up pass is held open for it");
	assert_eq!(node.spent(clock()), 2);
	node.open_for_a_retry();
	assert!(node.incident.opened && node.incident.allows_backoff(0) && node.retry_due_in_this_pass() != 0);

	// THE LIMIT GOES BELOW WHAT IS SPENT, and the wait is over: the device has failed, once.
	assert!(send_policy(&mut rules, core::slice::from_mut(&mut node), 4, entry, Policy { attempts: Attempts::Finite(2), ..slow }));
	assert!(node.record.state == BindingState::Failed && node.retry_due() == 0 && !node.restart_requested);
	// AND RAISING IT AGAIN BRINGS NOTHING BACK BY ITSELF.
	assert!(send_policy(&mut rules, core::slice::from_mut(&mut node), 5, entry, slow));
	assert!(node.record.state == BindingState::Failed && node.retry_due() == 0);

	// A DEVICE THE SYSTEM VOLUME MAY BE ON HAS THE SHIPPED RULES until it is known not to be.
	let disk = DRIVER_REGISTRY.iter().find(|entry| entry.bootstrap).expect("a driver binds before the volume");
	let mut rules = Rules::new();
	let mut node = governed(&mut rules, disk, slow);
	assert!(node.policy() == Kind::Driver.shipped() && !node.retries.exemption.is_empty());
	rules.resolve_root(&driver_binding::SystemRoot::memory_message()[driver_binding::SystemRoot::TAG.len()..], &[], core::slice::from_mut(&mut node));
	assert!(node.policy() == slow && node.retries.exemption.is_empty());
	debug_write(b"DeviceManager: changed restart settings move, end and leave a wait as they say\n");
}

// A driver of this build whose devices take the settings whatever disk the system volume is on.
fn policed_entry() -> &'static Entry {
	DRIVER_REGISTRY.iter().find(|entry| !entry.bootstrap && entry.requires.is_empty()).expect("a driver that binds after the volume")
}

// A new node of `entry` under `policy`, which reaches it as the first set of settings.
fn governed(rules: &mut Rules, entry: &'static Entry, policy: Policy) -> Node {
	let mut node = Node::new(0, &DeviceInfo::default(), alloc::vec![entry]);
	assert!(send_policy(rules, core::slice::from_mut(&mut node), 1, entry, policy));
	node
}

// Whether a set of settings that gives `entry` this policy was answered.
fn send_policy(rules: &mut Rules, nodes: &mut [Node], revision: u64, entry: &Entry, policy: Policy) -> bool {
	let named = alloc::vec![(alloc::string::String::from(core::str::from_utf8(entry.name).expect("a driver's name")), policy)];
	let answer = rules.install(&DriverSettings { revision, default: Kind::Driver.shipped(), named }.encode(), nodes);
	rules.govern(nodes);
	answer.is_some_and(|answer| service_logic::driver_settings::applied_revision(&answer) == Some(revision))
}

// THE KIND SUBSET IS ENFORCED BY THE SERVER AND NOT BY THE CALLER'S RESTRAINT.
//
// The scope decision itself is held by host tests in `service_logic::catalogue_scope`; what cannot
// be judged there is whether this program CONSULTS it, and on which of the two operations that
// reach a provider. A connection minted for one kind must be refused on every other, and the kind
// it is checked against must be the PUBLICATION'S rather than the one the request names - a caller
// that could be believed about its own kind could name a different one.
pub fn catalogue_scope_denial() {
	let binding = BindingId::new(0, 0, 0, 1);
	let mut catalogue = Catalogue::new();
	catalogue.entries.push(Some(Provider { id: ProviderId::new(binding, 0, 1), kind: driver_protocol::provider::BLOCK, token: 1, handle: 0, consumers: 0, name: [0; driver_protocol::MAX_PROVIDER_NAME], name_len: 0 }));
	catalogue.entries.push(Some(Provider { id: ProviderId::new(binding, 1, 1), kind: driver_protocol::provider::NET, token: 2, handle: 0, consumers: 0, name: [0; driver_protocol::MAX_PROVIDER_NAME], name_len: 0 }));
	let info = |kind: proto::system::ProviderKind, slot: u32| proto::system::ProviderInfo { kind, bus: 0, dev: 0, func: 0, binding_generation: 1, slot, provider_generation: 1, live: true, name: alloc::string::String::new(), platform: None };
	let nodes: [Node; 0] = [];
	{
		// Minted for the network and nothing else.
		let net_only = Scope::of(&[driver_protocol::provider::NET]).expect("one kind is a subset");
		let mut view = CatalogueView { catalogue: &mut catalogue, nodes: &nodes, scope: net_only };
		use proto::system::provider_catalogue::Service;
		assert_eq!(view.open(info(proto::system::ProviderKind::Block, 0)), Err(proto::system::Error::Denied), "a connection minted for the network may not open a disk");
		// THE ALLOWED KIND GETS PAST THE SUBSET, and then fails for the reason this fixture has no
		// node - which is a DIFFERENT refusal, and that is the whole point of asserting it: a scope
		// check that refused everything would pass a test that only looked for a refusal.
		assert_eq!(view.open(info(proto::system::ProviderKind::Net, 1)), Err(proto::system::Error::NotFound), "the allowed kind reaches the binding lookup");
		// A STALE GENERATION IS REFUSED ON AN ALLOWED KIND TOO. The subset says which providers a
		// consumer may reach; it says nothing about which ones still exist.
		let mut stale = info(proto::system::ProviderKind::Net, 1);
		stale.provider_generation = 2;
		assert_eq!(view.open(stale), Err(proto::system::Error::NotFound), "a consumer holding a stale provider-info names a publication that is gone");
	}
	{
		// The inventory connection - what the catalogue's own root answers CONNECT with - reaches
		// no provider at all, which is what makes "read the binding snapshot" an authority of its
		// own rather than the whole vocabulary handed over for want of a smaller word.
		let mut view = CatalogueView { catalogue: &mut catalogue, nodes: &nodes, scope: Scope::inventory() };
		use proto::system::provider_catalogue::Service;
		assert_eq!(view.open(info(proto::system::ProviderKind::Block, 0)), Err(proto::system::Error::Denied));
		assert_eq!(view.open(info(proto::system::ProviderKind::Net, 1)), Err(proto::system::Error::Denied));
		assert_eq!(view.bindings().len(), 0, "and the snapshot it exists for is still answered");
	}
	debug_write(b"DeviceManager: a catalogue connection is refused every kind it was not minted for\n");
}

// THE LARGEST BINDING SNAPSHOT THERE IS, asked for and answered over a real connection: a full table of the driver with the
// longest name, each device with a policy of its own.
pub fn full_binding_snapshot() {
	let longest = DRIVER_REGISTRY.iter().max_by_key(|entry| entry.name.len()).expect("this build has drivers");
	let mut rules = Rules::new();
	let mut nodes: Vec<Node> = Vec::new();
	for at in 0..MAX_NODES_IN_FLIGHT {
		nodes.push(Node::new(at as u64, &DeviceInfo::default(), alloc::vec![longest]));
	}
	assert!(send_policy(&mut rules, &mut nodes, 1, longest, Policy { attempts: Attempts::Finite(u32::MAX), delay: 86_399_990, backoff: 100, max_delay: 86_399_990, reset_after: 86_399_999, ..Kind::Driver.shipped() }));
	let mut catalogue = Catalogue::new();
	let mut clients = CatalogueClients::new();
	let (server, client) = channel().expect("binding snapshot channel");
	let request = [&proto::system::provider_catalogue::OP_BINDINGS.to_le_bytes()[..], &7u32.to_le_bytes()].concat();
	assert!(try_send(client, &request, 0));
	let mut bytes = [0; 128];
	assert!(serve_catalogue_once(server, false, Scope::inventory(), &mut clients, &mut catalogue, &nodes, &mut bytes), "the largest snapshot is answered");
	let mut answer = alloc::vec![0u8; restarts::SNAPSHOT_BYTES];
	let Polled::Message { len, .. } = try_recv(client, &mut answer) else { panic!("the snapshot reached its reader") };
	assert!(len > 4096 && len <= restarts::SNAPSHOT_BYTES);
	assert_eq!(answer[4..6], (MAX_NODES_IN_FLIGHT as u16).to_le_bytes(), "every device is in it");
	close(server);
	close(client);
	debug_write(b"DeviceManager: the binding snapshot of a full table is answered whole\n");
}

// THE TABLE THE WHOLE MANIFEST SHARES, AT ITS BOUND. `system-manifest` checks that every row minting
// from the catalogue's roots, with a replacement each across a restart, fits these slots; this is the
// table itself, with real channels, refusing the connection past the last and taking one again once a
// slot is given back. A refusal is a refusal, not a connection with nothing on the other end.
pub fn catalogue_cap_refusal() {
	let mut clients = CatalogueClients::new();
	let power = Scope::of(&[driver_protocol::provider::POWER_SOURCE]).expect("one kind is a subset");
	let mut held: Vec<u64> = Vec::new();
	for _ in 0..MAX_CATALOGUE_CLIENTS {
		held.push(channel_pair_for_catalogue(&mut clients, power).expect("the table admits a client up to its bound"));
	}
	assert!(channel_pair_for_catalogue(&mut clients, power).is_none(), "the client past the bound is refused");
	assert_eq!(clients.live().len(), MAX_CATALOGUE_CLIENTS, "and refusing it took no slot");
	clients.retire(0);
	held.push(channel_pair_for_catalogue(&mut clients, power).expect("a slot given back is a slot again"));
	assert_eq!(clients.scope_at(MAX_CATALOGUE_CLIENTS - 1).bits(), power.bits(), "and the new client carries its own scope");
	while !clients.live().is_empty() {
		clients.retire(0);
	}
	for handle in held {
		close(handle);
	}
	debug_write(b"DeviceManager: the catalogue refuses the client past its bound and admits one once a slot is given back\n");
}
