#!/usr/bin/env python3
"""ServiceManager itself, whole, against a kernel and services on the host that fail in every way it has to survive.

NOTHING OF SERVICEMANAGER IS COPIED OR STUBBED. The program is compiled as it is, with the real runtime, the real generated
interfaces and the tables the real manifest generates; only the one function a syscall goes through is replaced, by a call
into the kernel `service-supervision/kernel.rs` plays, and the services around it are `service-supervision/world.rs`. So a
start that never reports, a grant that is late, a journal nobody reads and a process that will not die each happen here in
milliseconds, at a tick the scenario chooses - and a guest shows none of them on demand.

EVERY SCENARIO IS A PROCESS OF ITS OWN: the program keeps some of its state in statics, as a program that runs once may.

    check-service-supervision.py              every scenario, and every mutation refused
    check-service-supervision.py NAME...      the scenarios whose names contain one of these, and no mutation
"""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import os
import resource
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SRC = ROOT / "src"
HERE = Path(__file__).with_name("service-supervision")
PROGRAM = SRC / "user/services/core/src/service_manager.rs"
# One scenario that has not ended by then never will: the clock in it is the kernel's own, and moves only when it must. AND
# ONE THAT GOES ROUND AND ROUND writes down each round, so it is stopped at so much memory as well.
SCENARIO_SECONDS = 60
SCENARIO_BYTES = 4 << 30

# WHERE THE RUNTIME LEAVES THE PROCESS under its own host-test seam, and what is put there.
SEAM = """pub unsafe fn syscall(_number: u64, _a0: u64, _a1: u64, _a2: u64, _a3: u64) -> u64 {
	ERR_UNSUPPORTED as u64
}"""
SEAMED = """pub unsafe fn syscall(number: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
	unsafe extern "Rust" {
		fn supervision_syscall(number: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64;
	}
	unsafe { supervision_syscall(number, a0, a1, a2, a3) }
}"""

CARGO = """[package]
name = "services"
edition = "2024"
build = "build.rs"
autobins = false
autotests = false

[lib]
path = "src/lib.rs"
test = false
doctest = false

[[test]]
name = "supervision"
path = "src/service_manager.rs"

[features]
default = []
development = []

[dependencies]
abi = { path = "../../../abi" }
driver-binding = { path = "../../libs/driver/binding" }
driver-protocol = { path = "../../libs/driver/protocol" }
ipc-client = { path = "../../libs/ipc/ipc-client" }
proto = { path = "../../../proto" }
rt = { path = "../../runtime/rt", features = ["host-tests"] }
service-logic = { path = "../logic" }
wire = { path = "../../../wire" }

[build-dependencies]
system-manifest = { path = "../../../tools/system-manifest" }

[lints.rust]
unexpected_cfgs = "allow"

[profile.dev]
opt-level = 1
debug = "line-tables-only"
"""


def replaced(text, old, new):
    if text.count(old) != 1:
        raise SystemExit(f"service-supervision: the source no longer has exactly one of:\n{old}")
    return text.replace(old, new)


def mirror(real, made, but):
    """`made` becomes `real` by links, except for what is named in `but`, which the caller makes."""
    made.mkdir(parents=True)
    for entry in real.iterdir():
        if entry.name not in but and entry.name not in ("target", "Cargo.lock", ".cargo"):
            (made / entry.name).symlink_to(entry)


def lay_out(tree):
    """THE SOURCE TREE BY LINKS, so every path in every manifest and build script means what it means there."""
    (tree / "product.conf").parent.mkdir(parents=True, exist_ok=True)
    (tree / "product.conf").symlink_to(ROOT / "product.conf")
    mirror(SRC, tree / "src", {"user"})
    user = tree / "src/user"
    mirror(SRC / "user", user, {"runtime", "services"})
    mirror(SRC / "user/runtime", user / "runtime", {"rt"})
    mirror(SRC / "user/runtime/rt", user / "runtime/rt", {"src"})
    mirror(SRC / "user/runtime/rt/src", user / "runtime/rt/src", {"lib.rs"})
    runtime = (SRC / "user/runtime/rt/src/lib.rs").read_text()
    (user / "runtime/rt/src/lib.rs").write_text(replaced(runtime, SEAM, SEAMED))
    mirror(SRC / "user/services", user / "services", {"core"})
    core = user / "services/core"
    mirror(SRC / "user/services/core", core, {"src", "Cargo.toml"})
    (core / "Cargo.toml").write_text(CARGO)
    # THE PROGRAM'S OWN LOCK, copied: cargo takes out what this smaller package does not need and resolves nothing anew.
    (core / "Cargo.lock").write_text((SRC / "user/services/core/Cargo.lock").read_text())
    (core / "src").mkdir()
    for shared in ("lib.rs", "capability_names.rs"):
        (core / "src" / shared).symlink_to(SRC / "user/services/core/src" / shared)
    return core


def put(core, mutation=None):
    """The program, with one mutation if one is asked for, and the modules it is tested through."""
    texts = {PROGRAM: PROGRAM.read_text()}
    for module in sorted((PROGRAM.parent / "service_manager").glob("*.rs")):
        texts[module] = module.read_text()
    if mutation:
        _, file, old, new, _ = mutation
        path = PROGRAM if file == "service_manager.rs" else PROGRAM.parent / "service_manager" / file
        texts[path] = replaced(texts[path], old, new)
    main = replaced(replaced(texts[PROGRAM], "#![no_std]\n", ""), "#![no_main]\n", "#![allow(dead_code)]\n")
    for module in ("kernel", "world", "tests"):
        main += f'\n#[path = "{HERE / module}.rs"]\nmod {module};\n'
    texts[PROGRAM] = main
    for path, text in texts.items():
        made = core / "src" / path.relative_to(PROGRAM.parent)
        made.parent.mkdir(exist_ok=True)
        # WRITTEN ONLY WHERE IT CHANGED, so a mutation rebuilds one crate and an unchanged file none.
        if not made.exists() or made.read_text() != text:
            made.write_text(text)


def build(core, target, test):
    """The test program, or None with what the compiler said."""
    env = dict(os.environ, CARGO_TARGET_DIR=str(target), CARGO_NET_OFFLINE="true")
    env.pop("RUSTFLAGS", None)
    command = ["cargo", "+nightly-2026-06-16", "test", "--offline", "--quiet", "--no-run", "--test", test, "--message-format=short"]
    result = subprocess.run(command, cwd=core, env=env, capture_output=True, text=True)
    if result.returncode:
        return None, result.stderr
    made = [path for path in (target / "debug/deps").glob(f"{test}-*") if not path.suffix and os.access(path, os.X_OK)]
    return max(made, key=lambda path: path.stat().st_mtime), result.stderr


def scenarios(program):
    listed = subprocess.run([program, "--list", "--format=terse"], capture_output=True, text=True, check=True).stdout
    return [line.removesuffix(": test") for line in listed.splitlines() if line.endswith(": test")]


def run(program, name):
    """Whether one scenario passed, and what it said."""
    limit = lambda: resource.setrlimit(resource.RLIMIT_AS, (SCENARIO_BYTES, SCENARIO_BYTES))
    try:
        result = subprocess.run([program, "--exact", name, "--test-threads=1", "--nocapture"], capture_output=True, text=True, errors="replace", timeout=SCENARIO_SECONDS, preexec_fn=limit)
    except subprocess.TimeoutExpired:
        return name, False, f"it had not ended after {SCENARIO_SECONDS} s"
    return name, result.returncode == 0, result.stdout + result.stderr


def run_all(program, names):
    with ThreadPoolExecutor(max_workers=min(8, os.cpu_count() or 1)) as pool:
        return list(pool.map(lambda name: run(program, name), names))


def exercise(gate, test, core, target, put, mutations, wanted):
    """Every scenario of `test`, or those `wanted`; and then every mutation - what is wrong first, the scenario that must
    fail last - which `put` makes."""
    put(core)
    program, said = build(core, target, test)
    if program is None:
        sys.exit(f"{gate}: the program does not build under test\n{said}")
    if said.strip():
        print(said)
    names = [name for name in scenarios(program) if not wanted or any(part in name for part in wanted)]
    if not names:
        sys.exit(f"{gate}: no scenario to run")
    failed = [(name, said) for name, passed, said in run_all(program, names) if not passed]
    for name, said in failed:
        print(f"---- {name}\n{said[-12000:]}")
    if failed:
        sys.exit(f"{gate}: {len(failed)} of {len(names)} scenarios FAILED: {', '.join(name for name, _ in failed)}")
    print(f"{gate}: {len(names)} scenarios passed")
    if wanted:
        return
    for mutation in mutations:
        what, caught_by = mutation[0], mutation[-1]
        put(core, mutation)
        program, said = build(core, target, test)
        if program is None:
            sys.exit(f"{gate}: the mutation '{what}' does not build\n{said}")
        if run(program, f"tests::{caught_by}")[1]:
            sys.exit(f"{gate}: '{caught_by}' passed with the program changed so that {what}")
        print(f"{gate}: refused: {what}", flush=True)
    put(core)
    print(f"{gate}: PASS - {len(names)} scenarios, {len(mutations)} mutations refused")


# WHAT EACH SCENARIO IS THERE TO CATCH: one change to the program that breaks one promise, and the scenario that must fail.
MUTATIONS = [
    # ---- starts
    ("a limited launch is made without its limits", "start.rs", "match given.or_else(|| service_limits(name)) {", "match given {", "starts::a_limited_launch_keeps_its_limits"),
    ("a child whose release nobody answered for is taken for one that never ran", "start.rs", "(Step::Release, Ended::Unanswered) => {\n\t\t\t\tattempt.running = true;", "(Step::Release, Ended::Unanswered) => {\n\t\t\t\tattempt.running = false;", "starts::a_release_nobody_answered_is_ended_by_its_task"),
    ("a service is started over one that has not ended", "stop.rs", "pending: row.state == state && row.reap.is_none(),", "pending: row.state == state,", "starts::nothing_is_started_over_what_has_not_ended"),
    ("a start waits without a bound", "start.rs", "if now >= attempt.deadline {", "if now >= attempt.deadline && false {", "starts::roles_that_are_not_taken_end_the_start"),
    ("the end of the boot ends the only start there is", "start.rs", "let deadline = if stop::repeatable(idx) {", "let deadline = if true {", "starts::the_end_of_the_boot_does_not_end_a_start_that_is_the_only_one"),
    ("a directory refused for one service is refused for all three", "phase.rs", "self.scopes.refuse(scope);", "self.reservations.over = true;", "starts::a_directory_that_is_refused_fails_its_service_alone"),
    ("a service without its directory is given the whole volume", "roles.rs", '0 => Fill::Fails(StartFailure::permanent(alloc::format!("{}: no client of {} could be opened", text(tag), scope.path()))),', '0 => connect(tag, self.kept.end_of(b"storage_service", CAP_SERVE), Some(CLIENT_RIGHTS), false),', "starts::a_directory_that_is_refused_fails_its_service_alone"),
    # ---- the manager and the probe
    ("a manager without a Domain is started in this program's own", "start.rs", 'if created <= 0 {\n\t\t\t\treturn Err(StartFailure::transient("no Domain could be made for it and its drivers"));\n\t\t\t}\n\t\t\tattempt.domain = created as u64;', "attempt.domain = if created > 0 { created as u64 } else { 0 };", "manager::without_a_domain_the_manager_is_not_started"),
    ("a subtree that could not be killed is forgotten", "stop.rs", "reap.again = now.saturating_add(DOMAIN_RETRY_TICKS);", "reap.domain = 0;", "manager::no_manager_is_started_over_a_subtree_that_was_not_killed"),
    ("anything is taken for a report", "start.rs", 'let Report::Online { text, rest } = read_report(&bytes, program_of(idx)) else {\n\t\t\t\t\tio::close_all(&handles);\n\t\t\t\t\treturn Err((StartFailure::transient("what it sent for a report is not one"), Reason::BootstrapRefused));\n\t\t\t\t};', "let (text, rest) = if let Report::Online { text, rest } = read_report(&bytes, program_of(idx)) { (text, rest) } else { (&bytes[..], &[][..]) };", "manager::a_silent_canary_is_tried_again_and_restarts_nothing"),
    ("the probe restarts the machine", "stop.rs", "if then == Then::Reboot && idx != PROBE {", "if then == Then::Reboot {", "manager::a_canary_that_stays_down_never_restarts_the_machine"),
    # ---- what a start is given and owes
    ("a service that asks for a connection of its own is given the root", "roles.rs", "if role.kinds.is_empty() { connect(role.tag, root, Some(CLIENT_RIGHTS), !role.required) }", "if role.kinds.is_empty() && root != 0 { copied(role.tag, root, CLIENT_RIGHTS) }", "deliveries::no_service_asks_on_a_root_connections_are_minted_from"),
    ("the replacement of a service is up as it has reported nothing", "start.rs", "if attempt.slot == roles_of(idx).len() {", 'if attempt.slot == roles_of(idx).len() || (attempt.why != Why::First && attempt.slot != 0 && name_of(idx) == b"device_service") {', "deliveries::a_replacement_that_does_not_take_its_roles_is_not_published"),
    ("the font catalogue's end is lent and not given", "roles.rs", 'one(tag, self.kept.take_end_of(b"font_catalogue", CAP_ADMIN))', 'one(tag, self.kept.end_of(b"font_catalogue", CAP_ADMIN))', "deliveries::the_font_catalogues_end_waits_with_its_message"),
    ("two proofs are as good as nine", "start.rs", 'b"permission_manager" => 9,', 'b"permission_manager" => 2,', "deliveries::a_service_that_does_not_finish_its_proofs_is_not_up"),
    # ---- the disks
    ("a disk that is turned off is given to a volume", "phase.rs", "&self.formats, &answers.excluded,", "&self.formats, &alloc::vec![false; self.formats.len()],", "routing::a_disk_that_is_turned_off_goes_nowhere"),
    ("without an answer the disks are kept", "phase.rs", "io::close_all(&core::mem::take(&mut self.offered));", "", "routing::without_the_answer_no_disk_goes_anywhere"),
    ("a short table is taken for a whole one", "phase.rs", "if table.len() != probed {", "if table.len() > probed {", "routing::a_table_of_the_wrong_length_is_refused"),
    ("a format nobody knows is taken for one", "phase.rs", "if table.iter().any(|format| *format > FORMAT_SERVED) {", "if false {", "routing::a_table_with_an_unknown_format_is_refused"),
    ("two disks may hold the system volume", "phase.rs", "if served > usize::from(!in_memory) {", "if served > 9 {", "routing::a_table_with_two_system_volumes_is_refused"),
    # ---- names
    ("whoever asks for a name is given it", "broker.rs", "if !cap_grants(name_of(idx)).contains(&name) {", "if !cap_grants(name_of(idx)).contains(&name) && false {", "resolves::a_name_is_resolved_to_the_instance_that_runs_now"),
    ("a name asked for as its service crashed is not waited for", "broker.rs", "if !matches!(ended, Ended::Answered { .. }) && clock() < self.resolves[at].deadline {", "if !matches!(ended, Ended::Answered { .. }) && clock() < self.resolves[at].deadline && false {", "resolves::a_name_is_resolved_to_the_instance_that_runs_now"),
    ("a name is waited for from attempt to attempt", "broker.rs", "} else if now < resolve.deadline && self.is_being_replaced(target) {", "} else if self.is_being_replaced(target) {", "resolves::a_question_is_not_held_from_attempt_to_attempt"),
    ("a service an operator stopped is waited for", "broker.rs", "State::Waiting => row.retry,", "State::Waiting | State::Stopped => true,", "resolves::those_waiting_are_told_when_it_will_not_come_back"),
    ("a connection is handed to whoever has gone", "stop.rs", "\t\tself.drop_requester(channel);\n", "", "resolves::a_connection_for_somebody_who_went_is_closed"),
    ("a program may take every place in the wait", "doors.rs", ">= LAUNCHES {", ">= 100 * LAUNCHES {", "resolves::a_door_is_taken_for_each_launch_and_given_back"),
    # ---- an operator's stop, and the power
    ("a stop nobody confirmed is a stop", "stop.rs", "if done { b\"STOPPED\\n\".to_vec() }", "if done || late { b\"STOPPED\\n\".to_vec() }", "stops::a_stop_that_is_not_confirmed_is_incomplete"),
    ("a stop is answered twice", "stop.rs", "job.told = true;", "job.told = done;", "stops::a_stop_that_is_not_confirmed_is_incomplete"),
    ("an operator starts what has not ended", "stop.rs", "State::Stopped | State::Failed) && row.reap.is_none()", "State::Stopped | State::Failed | State::Stopping)", "stops::a_stop_that_is_not_confirmed_is_incomplete"),
    ("a service between two attempts comes up after its stop", "stop.rs", "} else if self.set.rows[idx].state == State::Waiting {\n\t\t\t\tself.set.rows[idx].state = State::Stopping;\n\t\t\t\tif self.set.rows[idx].reap.is_none() {\n\t\t\t\t\tself.stopped(idx);\n\t\t\t\t}\n\t\t\t}", "}", "stops::what_is_on_its_way_up_is_stopped_too"),
    ("a machine that goes down leaves what was being started", "stop.rs", "if self.cancel_start(idx).is_some() || self.set.rows[idx].retry {", "if self.set.rows[idx].retry {", "stops::the_machine_goes_down_with_starts_under_way"),
    # ---- the sleep
    ("a retry is made in the middle of a sleep", "stop.rs", "sleeping: self.sleeper.running(),", "sleeping: false,", "sleeps::nothing_is_started_until_the_machine_is_awake"),
    ("a late word is the next question's", "sleep.rs", "query.exchange.channel() == channel && query.exchange.is_answered_by(bytes)", "query.exchange.channel() == channel", "sleeps::a_late_word_answers_nobody_elses_question"),
    ("a question outlives whoever asked it", "sleep.rs", "\tsleeper.query.take_if(|query| query.caller == near);\n", "", "sleeps::a_question_goes_with_whoever_asked_it"),
    ("a sleep is accepted without the platform's service", "sleep.rs", "if self.needs_acpi() && !self.acpi.ready {", "if self.needs_acpi() && !self.acpi.ready && false {", "sleeps::a_machine_with_acpi_is_prepared_first"),
    ("a platform nobody prepared is slept on", "sleep.rs", "\t\t\t\t\tif self.needs_acpi() {\n\t\t\t\t\t\treturn self.fail_now(", "\t\t\t\t\tif self.needs_acpi() && false {\n\t\t\t\t\t\treturn self.fail_now(", "sleeps::a_platform_lost_on_the_way_stops_the_sleep"),
    # ---- the journal
    ("a second connection is asked for while one is owed", "journal.rs", "if now >= until => self.journal.mint = Mint::Owed,", "if now >= until => self.journal.mint = Mint::Idle { from: now + MINT_RETRY_TICKS },", "recording::a_late_connection_is_not_used"),
    ("a connection with an answer owed on it is written on", "journal.rs", "\t\t\t\tlet connection = core::mem::take(&mut self.journal.connection);\n\t\t\t\tself.retire(connection);\n\t\t\t\tself.mark(b\"journal\", \"lost\");\n", "\t\t\t\tself.mark(b\"journal\", \"lost\");\n", "recording::a_write_acknowledged_too_late_is_not_made_again"),
    ("a record waits for as long as it takes", "journal.rs", "const RECORD_TICKS: u64 = 5 * TICKS_PER_SECOND;", "const RECORD_TICKS: u64 = 500 * TICKS_PER_SECOND;", "recording::a_journal_that_takes_nothing_holds_nothing_up"),
    # ---- the settings
    ("a write nobody confirmed is taken for made and not read again", "policy.rs", "\t\t\t\t\tself.current = false;\n\t\t\t\t\tself.load = Some(Load::due(clock()));\n", "", "policies::an_edit_nobody_confirmed_is_read_again_and_not_repeated"),
    ("an edit nobody waits for is made", "policy.rs", "self.edits.retain(|edit| edit.door != door || edit.begun);\n", "", "policies::an_edit_nobody_waits_for_is_finished_or_not_begun"),
    ("a lowered limit is looked at when the next attempt is due", "policy.rs", "\"wrote\" } else { \"uncertain\" });\n\t\t\t\t\tself.reconsider();\n", "\"wrote\" } else { \"uncertain\" });\n", "policies::a_lowered_limit_ends_a_wait"),
    ("the drivers' settings run once they were sent", "policy.rs", "\t\t\t\t\tdelivery.message = None;\n\t\t\t\t\tself.mark(b\"drivers\", \"delivered\");\n", "\t\t\t\t\tdelivery.message = None;\n\t\t\t\t\tdelivery.confirmed = delivery.revision;\n", "policies::a_drivers_setting_is_pending_until_it_runs"),
    ("settings read again go out under the number of the last ones", "policy.rs", "\t\tdelivery.revision += 1;\n", "\t\tdelivery.revision = 1;\n", "policies::a_late_confirmation_is_not_the_newer_sets"),
    ("a policy restarts the machine however often it has", "stop.rs", "match self.settings.guard.permits() {", "match Ok::<(), &str>(()) {", "policies::a_machine_that_restarting_does_not_mend_stays_up"),
    ("a copy in memory is asked to let writes go", "restore.rs", "self.set.at(b\"storage_service\").is_some() && !self.boot.in_memory;", "self.set.at(b\"storage_service\").is_some();", "policies::a_boot_from_memory_is_not_counted"),
    ("a boot from memory is counted", "policy.rs", "let recordable = settings.current && !self.boot.in_memory && self.is_root_a_disk();", "let recordable = settings.current;", "policies::a_boot_from_memory_is_not_counted"),
    ("a clear nobody confirmed has cleared the count", "policy.rs", "| Outcome::Unanswered | Outcome::Answered(Answer::Entries(_)) => reboot_guard::Answer::Uncertain,", "| Outcome::Answered(Answer::Entries(_)) => reboot_guard::Answer::Uncertain,\n\t\tOutcome::Unanswered => reboot_guard::Answer::Written,", "policies::a_clear_nobody_confirmed_leaves_the_count"),
    # ---- the drills
    ("a recovery is reported whether it happened or not", "drills.rs", "if !self.drill_replaced(PROBE, epoch) {\n\t\t\treturn;\n\t\t}\n\t\tself.report_up(b\"WatchdogProbe: restarted\");", "self.drill_replaced(PROBE, epoch);\n\t\tself.report_up(b\"WatchdogProbe: restarted\");", "drills::a_recovery_that_did_not_happen_is_not_reported"),
]


def main():
    wanted = sys.argv[1:]
    # A TREE OF ITS OWN OR THE CALLER'S: building everything beneath the program takes a while, and a person at work on it
    # does it once.
    kept = os.environ.get("SERVICE_SUPERVISION_WORK")
    with tempfile.TemporaryDirectory() as made:
        work = Path(kept) if kept else Path(made)
        core = work / "tree/src/user/services/core"
        if not core.exists():
            lay_out(work / "tree")
        exercise("service-supervision", "supervision", core, work / "target", put, MUTATIONS, wanted)


if __name__ == "__main__":
    main()
