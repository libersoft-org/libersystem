//! What a service is given at its start, and what it owes after its report: neither is over before all of it is.

use super::*;

/// Where `tag` is among the roles of `name`, which each come in one message.
fn slot(name: &str, tag: &[u8]) -> usize {
	ROLES[at(name)].iter().position(|role| role.tag == tag).unwrap()
}

/// From its next start on `name` is given its roles one at a time, and stops reading so that `tag` is the one that waits.
fn holds_back(name: &str, tag: &[u8]) {
	let takes = slot(name, tag) - 1;
	world(|w| w.once(name, Script { takes, ..Script::default() }));
}

/// Every connection made while this runs has room for one message.
fn narrow(bed: &mut Bed, name: &str) {
	world(|w| w.k.depth = 1);
	bed.wait_until(1_500, name, State::Starting);
	world(|w| w.k.depth = 64);
}

/// Whether the font catalogue's operator end is still there to be handed on.
fn font_admin(bed: &Bed) -> bool {
	bed.kept.end_of(b"font_catalogue", CAP_ADMIN) != 0
}

// ---- whose connection it is -------------------------------------------------------------

// A MINT'S ANSWER SAYS NOTHING BUT THAT IT IS ONE, so a root that connections are asked for on is nobody else's to ask
// anything on: a program that ended with a question out there would leave its answer to be taken for the next connection,
// and every one after that would be the one before it. PermissionManager is given the journal's root by design, and what the
// shell holds beside its volume is of roots nothing is asked on once it is up.
#[test]
fn no_service_asks_on_a_root_connections_are_minted_from() {
	let bed = up();
	let names: Vec<&str> = MANIFEST.iter().map(|row| roles::text(row.name)).collect();
	let minted: Vec<(&str, _)> = names.iter().filter(|name| times(&format!("{name} mint SERVE")) > 0).filter_map(|name| Some((*name, world(|w| w.k.other_end(bed.kept.end_of(name.as_bytes(), CAP_SERVE)))?))).collect();
	assert!(minted.len() > 10, "{minted:?}");
	let mut shared: Vec<String> = Vec::new();
	for name in names {
		let held = world(|w| w.pid(name).map_or(Vec::new(), |_| w.of(name).roles.clone()));
		let excepted = |tag: &str| (name == "permission_manager" && tag == "LOG") || (name == "shell" && tag != "STORAGE");
		for (tag, handle) in held.into_iter().filter(|(tag, handle)| *handle != 0 && !excepted(tag)) {
			let end = world(|w| w.k.other_end(handle));
			shared.extend(minted.iter().filter(|(_, root)| Some(*root) == end).map(|(root, _)| format!("{name} asks {root} in its {tag}")));
		}
	}
	assert!(shared.is_empty(), "{shared:?}");
}

// ---- DeviceService, over again ----------------------------------------------------------

// ITS SECOND START IS GIVEN EVERY ROLE ITS FIRST WAS, and one that stops taking them ends at the deadline with nothing of it
// in use.
#[test]
fn a_replacement_that_does_not_take_its_roles_is_not_published() {
	let mut bed = up();
	let given = world(|w| w.of("device_service").roles.iter().map(|(tag, _)| tag.clone()).collect::<Vec<_>>());
	holds_back("device_service", b"BINDINGS");
	world(|w| w.crash("device_service"));
	bed.wait_until(5, "device_service", State::Waiting);
	narrow(&mut bed, "device_service");
	bed.pass_time(1_400);
	assert_eq!((bed.state("device_service") == State::Starting, bed.kept.end_of(b"device_service", CAP_SERVE)), (true, 0));
	bed.wait_until(200, "device_service", State::Waiting);
	assert_eq!((bed.kept.end_of(b"device_service", CAP_SERVE), times("up device_service"), said("supervisor: device_service restarted")), (0, 1, 0));
	assert_eq!(status_of(&bed, "device_service").restarts, 0);
	bed.wait_until(500, "device_service", State::Ready);
	assert_eq!(world(|w| w.of("device_service").roles.iter().map(|(tag, _)| tag.clone()).collect::<Vec<_>>()), given);
	assert_eq!((times("up device_service"), status_of(&bed, "device_service").restarts), (2, 1));
}

// IT REFUSES ONE OF THEM, in the words it has for that: not published either, and not asked for again where it would only
// refuse it again.
#[test]
fn a_replacement_that_refuses_a_role_is_not_published() {
	let mut bed = up();
	world(|w| {
		w.once("device_service", Script::reports(Report::Fails(Class::Permanent, "SERVE: invalid rights")));
		w.crash("device_service");
	});
	bed.wait_until(300, "device_service", State::Failed);
	assert_eq!((bed.kept.end_of(b"device_service", CAP_SERVE), times("launch device_service")), (0, 2));
	assert!(bed.set.rows[at("device_service")].reason.contains("SERVE: invalid rights"), "{}", bed.set.rows[at("device_service")].reason);
	assert_eq!(status_of(&bed, "device_service").spent, 1);
}

// NO CONNECTION TO THE DRIVERS' TABLE TO BE HAD: the service comes up and is told so by the empty role.
#[test]
fn a_service_comes_up_without_a_connection_it_can_be_without() {
	let mut bed = up();
	world(|w| {
		w.of("device_manager").answers("mint SERVE", How::Refused(Error::Again));
		w.crash("device_service");
	});
	bed.wait_until(5, "device_service", State::Waiting);
	bed.wait_until(300, "device_service", State::Ready);
	assert_eq!(world(|w| w.of("device_service").role("BINDINGS")), 0);
	assert_eq!(said("device_service: BINDINGS goes to it without a connection"), 1);
}

// ---- the one end that is given away -----------------------------------------------------

#[test]
fn the_font_catalogues_end_waits_with_its_message() {
	holds_back("permission_manager", CAP_FONTADMIN);
	let mut bed = boot();
	bed.wait_until(500, "font_catalogue", State::Ready);
	narrow(&mut bed, "permission_manager");
	bed.pass_time(300);
	assert!(bed.is("permission_manager", State::Starting));
	assert_eq!(world(|w| w.of("permission_manager").role("FONTADMIN")), 0);
	assert!(!font_admin(&bed), "it can be handed to somebody else meanwhile");
	// ROOM AT LAST: it gets it, whole.
	world(|w| w.reads_on("permission_manager"));
	bed.wait_until(300, "permission_manager", State::Ready);
	assert!(world(|w| w.of("permission_manager").role("FONTADMIN")) != 0);
	assert!(!font_admin(&bed));
}

// GIVEN UP BEFORE IT WAS TAKEN: closed with the start, and the next attempt - there is none for a program that is given what
// can be given once - does not hold a dead one.
#[test]
fn the_font_catalogues_end_goes_with_a_start_given_up() {
	holds_back("permission_manager", CAP_FONTADMIN);
	let mut bed = boot();
	bed.wait_until(500, "font_catalogue", State::Ready);
	narrow(&mut bed, "permission_manager");
	bed.pass_time(100);
	let holds = || {
		world(|w| {
			let (pid, end) = (w.pid("font_catalogue").unwrap(), w.of("font_catalogue").role("ADMIN"));
			w.k.holds(pid, end)
		})
	};
	assert!(holds());
	world(|w| w.crash("display_service"));
	bed.wait_for(10, |bed| !bed.is("permission_manager", State::Starting));
	bed.pass_time(20);
	assert!(!font_admin(&bed));
	assert_eq!(world(|w| w.processes("permission_manager")), 0);
	// THE CATALOGUE SAW ITS OPERATOR GO, and closed its own end.
	assert!(!holds());
	bed.pass_time(5_000);
	assert_eq!(times("up permission_manager"), 0);
}

// NO CATALOGUE, NO GRANT: PermissionManager comes up without it where the catalogue gave none.
#[test]
fn permission_manager_comes_up_without_the_optional_grant() {
	let mut bed = boot();
	bed.wait_until(500, "font_catalogue", State::Ready);
	let taken = bed.kept.take_end_of(b"font_catalogue", CAP_ADMIN);
	bed.retire(taken);
	assert_eq!(times("launch permission_manager"), 0);
	bed.wait_until(500, "permission_manager", State::Ready);
	assert_eq!(world(|w| w.of("permission_manager").role("FONTADMIN")), 0);
	assert_eq!(times("up permission_manager"), 1);
}

// ---- what follows a report --------------------------------------------------------------

// THE SECOND OF NINE PROOFS AND THEN NOTHING: it is not up, nothing is started on it, and it ends at its own deadline -
// which the proofs that did come have not moved.
#[test]
fn a_service_that_does_not_finish_its_proofs_is_not_up() {
	world(|w| w.once("permission_manager", Script::asked("proofs", How::Never)));
	let mut bed = boot();
	bed.wait_for(500, |_| times("up permission_manager") == 1);
	let launched = last("launch permission_manager");
	bed.pass_time(1_400);
	assert_eq!((bed.state("permission_manager") == State::Starting, bed.kept.end_of(b"permission_manager", CAP_SERVE), times("launch shell")), (true, 0, 0));
	bed.wait_for(200, |bed| !bed.is("permission_manager", State::Starting));
	assert!(clock() <= launched + 1_510, "its bound moved to {}", clock() - launched);
	assert_eq!(status_of(&bed, "permission_manager").last_failure, "it had not finished starting when its time ran out");
	assert_eq!((world(|w| w.processes("permission_manager")), times("launch shell")), (0, 0));
}

// ALL NINE, THE LAST SEVEN OF THEM LATE: up then, and not before.
#[test]
fn a_service_is_up_when_the_last_proof_is_in() {
	world(|w| w.once("permission_manager", Script::asked("proofs", How::In(400))));
	let mut bed = boot();
	bed.wait_for(500, |_| times("up permission_manager") == 1);
	bed.pass_time(390);
	assert_eq!((bed.state("permission_manager") == State::Starting, times("launch shell")), (true, 0));
	bed.wait_until(20, "permission_manager", State::Ready);
	bed.wait_until(50, "shell", State::Ready);
}
