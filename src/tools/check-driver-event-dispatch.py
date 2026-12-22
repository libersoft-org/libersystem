#!/usr/bin/env python3
"""P02M0177: prove admission controls production effects and regressions reject old defects."""
import argparse
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "src/user/services/core/src/device_manager.rs"


def code(source):
    # Comments and literals cannot satisfy a wiring requirement or change brace depth.
    return re.sub(r'//[^\n]*|/\*.*?\*/|b?"(?:\\.|[^"\\])*"', ' ', source, flags=re.S)


def block(source, opening):
    depth = 0
    for at in range(opening, len(source)):
        if source[at] == '{':
            depth += 1
        elif source[at] == '}':
            depth -= 1
            if depth == 0:
                return source[opening + 1:at], at + 1
    raise ValueError("unterminated source block")


def compact(source):
    return re.sub(r'\s+', '', source)


def check(source):
    source = code(source)
    start = source.index('fn advance(')
    advance, _ = block(source, source.index('{', start))
    normalized = compact(advance)
    expected = 'loop{letdecision={'
    if not normalized.startswith(expected):
        raise ValueError("advance must enter one unconditional scoped dispatch before its effects")
    decision_at = advance.index('let decision =')
    dispatch, end = block(advance, advance.index('{', decision_at))
    # THE REDIRECT TAKES THE TWO CONFIRMATIONS A TEARDOWN CONSUMES AND NOTHING ELSE (39acd6d9), and
    # this expectation was left at the shape before it. `Pending::note` reads `Exited` and
    # `ClaimSettled` and discards the rest, so routing EVERY event at an outstanding teardown dropped
    # a driver's terminal answer on the floor - the node then ran to its bind deadline and was
    # restarted over a code it had already been given. The rule here is unchanged: one pop, the
    # redirect, then the reducer.
    #
    # AND THE REDIRECT TAKES THE CLOSURE OF THE CHANNEL A TEARDOWN HAS ALREADY TAKEN (2026-11-04).
    # A driver sends STOPPED and exits, so one drain queues the frame and the closure; reduced, the
    # closure was `driver-exited` and captured every clean stop as an incident. A closure while a
    # binding is live still reaches the reducer, which is why the clause names `binding.is_none()`.
    #
    # AND A WATCHDOG VERDICT A STOP HAS OVERTAKEN IS DROPPED BEFORE EITHER. `Wedged` is reduced in the
    # state it is popped in, so one queued before a stop began would force the teardown the stop has only
    # just started to wait for. The stop's own expiry comes the same way with its outcome already
    # settled, which is why the clause names `exchange.settled`.
    if compact(dispatch) != (
        'letSome(popped)=node.pop()else{break};'
        'ifmatches!(popped,BindingEvent::Wedged{..})&&node.record.state==BindingState::Stopping'
        '&&!node.exchange.settled{continue;}'
        'ifletSome(teardown)=node.teardown.as_mut()'
        '&&(matches!(popped,BindingEvent::Exited{..}|BindingEvent::ClaimSettled{..})'
        '||node.binding.is_none()&&matches!(popped,BindingEvent::Closed{..})){'
        'teardown.pending.note(popped);continue;}'
        'driver_binding::reduce_event(node.record.state,popped)'
    ):
        raise ValueError("dispatch must consume the normal popped event after the teardown redirect")
    if advance.count('reduce_event(') != 1:
        raise ValueError("one event must have exactly one reducer decision")
    remainder = advance[end:]
    admitted = ';letdriver_binding::EventDecision::Admitted{event,next_state,cause,planned_stop}=decisionelse{'
    if not compact(remainder).startswith(admitted):
        raise ValueError("only an admitted result can provide the effect event and decision fields")
    refusal_at = remainder.index('else')
    refusal, refusal_end = block(remainder, remainder.index('{', refusal_at))
    if not compact(refusal).endswith('continue;'):
        raise ValueError("refusal must skip every effect")
    # One thing is asked in between, and it moves nothing: whether the lines of this end are printed.
    if not compact(remainder[refusal_end:]).startswith(';letquiet:bool=node.ends_quietly(cause);matchevent{'):
        raise ValueError("the admitted event must be the effect match's scrutinee")
    if 'popped' in remainder or 'node.pop(' in remainder:
        raise ValueError("the raw event must be out of scope before effects")
    effect_at = remainder.index('match event')
    effects, _ = block(remainder, remainder.index('{', effect_at))
    terminal = {'Ready', 'Failed', 'TimedOut', 'Stopped', 'Exited', 'Closed', 'Wedged'}
    arms = list(re.finditer(r'BindingEvent::(\w+)\s*\{[^}]*\}', effects))
    for index, arm in enumerate(arms):
        if arm.group(1) not in terminal:
            continue
        body = effects[arm.end():arms[index + 1].start() if index + 1 < len(arms) else len(effects)]
        if re.search(r'node\.record\.state|accepts_terminal_frame|BindingState::|FailureCause::|stop_intent|planned_stop\s*=', body):
            raise ValueError(f"{arm.group(1)} recomputes a reducer decision")
        for move in re.finditer(r'move_to\(([^)]*)\)', body):
            if compact(move.group(1)) != 'next,cause':
                raise ValueError(f"{arm.group(1)} chooses its own transition")
    if 'ifletSome(next)=next_state{' not in compact(effects) or 'move_to(next,cause)' not in compact(effects):
        raise ValueError("READY must consume the carried transition")
    if 'letSome(cause)=causeelse{continue};' not in compact(remainder):
        raise ValueError("the ending path must consume the carried cause")
    if 'move_to(next,Some(cause))' not in compact(remainder):
        raise ValueError("the ending path must consume the carried transition")
    if 'teardown.planned_stop=planned_stop;' not in compact(remainder):
        raise ValueError("teardown must consume the carried planned-stop classification")
    if 'driver_binding::sort_probe_slots(&mutblock_entries,&catalogue.entries,|provider|provider.id);' not in compact(source):
        raise ValueError("production disk probing must use the tested probe derivation")
    if 'driver_binding::next_handoff_slot(&self.entries,|provider|provider.kind==kind&&provider.handle!=0,|provider|provider.id)' not in compact(source):
        raise ValueError("production role handoff must use its own tested derivation")
    start = source.index('fn open_subscription(')
    subscription, _ = block(source, source.index('{', start))
    if not compact(subscription).endswith(
        'letdepth=catalogue.count_of(kind).saturating_add(64)asu64;'
        'letSome((producer,consumer))=channel_with_depth(depth)else{return};'
        'let_=catalogue.subscribe_stream(kind,producer);'
        'if!send_with_room(service,&corr.to_le_bytes(),consumer){'
        'close(consumer);catalogue.reap_dead_subscribers();}'
    ):
        raise ValueError("queue the subscription snapshot before its reply, preserve closed-stream replies, and close failed transfers")


def rejected_mutations(source):
    start = source.index('\t\tlet decision = {', source.index('fn advance('))
    # Operate on exact source spans separately: stripping comments changes offsets.
    prefix_end = source.index('\t\tmatch event {', start)
    prefix = source[start:prefix_end]
    call = 'driver_binding::reduce_event(node.record.state, popped)'
    raw = '\t\tlet Some(event) = node.pop() else { break };\n'
    closure = ' || node.binding.is_none() && matches!(popped, BindingEvent::Closed { .. })'
    assert prefix.count(closure) == 1
    settled = ' && !node.exchange.settled'
    assert prefix.count(settled) == 1
    mutations = {
        'a stop that ran out is dropped with the watchdog verdicts': source.replace(prefix, prefix.replace(settled, '', 1), 1),
        'a closure after the teardown is a second outcome': source.replace(closure, '', 1),
        'a closure of a live binding goes to the teardown': source.replace(closure, ' || matches!(popped, BindingEvent::Closed { .. })', 1),
        'deleted dispatch': source.replace(prefix, raw, 1),
        'dispatch inside one arm': source.replace(prefix, raw, 1).replace('BindingEvent::Ready { .. } => {\n', 'BindingEvent::Ready { .. } => {\n let _ = driver_binding::reduce_event(node.record.state, event);\n', 1),
        'discarded result and raw-event bypass': source.replace(prefix, raw + '\t\tlet _ = driver_binding::reduce_event(node.record.state, event);\n', 1),
        'arm-local state predicate': source.replace('BindingEvent::TimedOut { .. } => {\n', 'BindingEvent::TimedOut { .. } => {\n if !node.record.state.accepts_terminal_frame() { continue; }\n', 1),
        'arm-local transition': source.replace('node.record.move_to(next, cause)', 'node.record.move_to(BindingState::Online, cause)', 1),
    }
    snapshot = '\tlet _ = catalogue.subscribe_stream(kind, producer);\n'
    assert source.count(snapshot) == 1
    # THE SEND IS BOUNDED NOW AND THE ANCHOR MOVED WITH IT (2026-09-20). DeviceManager's supervisor
    # loop must not wait with no end on a peer it does not control - one client that stops reading
    # took the whole supervisor down with it - so `send_blocking` became `send_with_room`. The
    # mutation this anchors is about the ORDER of the snapshot and the reply, which is unchanged.
    reply_at = source.index('\tif !send_with_room(service, &corr.to_le_bytes(), consumer) {')
    _, reply_end = block(source, source.index('{', reply_at))
    reply = source[reply_at:reply_end] + '\n'
    mutations['subscription reply before snapshot'] = source.replace(snapshot, '', 1).replace(reply, reply + snapshot, 1)
    mutations['refused subscription never replies'] = source.replace(snapshot, '\tif !catalogue.subscribe_stream(kind, producer) { return; }\n', 1)
    assert call in prefix
    with tempfile.TemporaryDirectory(prefix='liber-dispatch-wiring-') as directory:
        for number, (name, mutant) in enumerate(mutations.items(), 1):
            path = Path(directory) / f'device_manager-{number}.rs'
            path.write_text(mutant)
            try:
                check(path.read_text())
            except ValueError:
                print(f'driver-event-dispatch: rejected {name}')
            else:
                raise ValueError(f"source check accepted {name}")


def regression_mutations():
    binding = ROOT / 'src/user/libs/driver/binding'
    original = (binding / 'src/lib.rs').read_text()
    timeout = original.index('BindingEvent::TimedOut { .. } => {', original.index('pub fn reduce_event('))
    guard_end = original.index('\n\t\t\t(Some(', timeout)
    guard_start = original.index('\n\t\t\tif !state.accepts_terminal_frame()', timeout)
    stale_timeout = original[:guard_start] + original[guard_end:]
    sort = 'slots.sort_unstable_by_key(|&slot| (entries[slot].as_ref().map(|entry| provider_address(id_of(entry))), slot));'
    assert sort in original
    unsorted_probes = original.replace(sort, 'let _ = (slots, entries, id_of);', 1)
    with tempfile.TemporaryDirectory(prefix='liber-driver-regressions-') as directory:
        root = Path(directory)
        shutil.copytree(binding / 'src', root / 'src')
        protocol = (binding.parent / 'protocol').as_posix()
        (root / 'Cargo.toml').write_text('[package]\nname="driver-binding-regression"\nedition="2024"\n[dependencies]\ndriver-protocol = { path = "' + protocol + '" }\n')
        for name, mutant, test in [
            ('missing timeout admission', stale_timeout, 'a_queued_timeout_cannot_disconnect_an_already_ready_driver'),
            ('publication-order probes', unsorted_probes, 'disk_probes_and_role_handoff_name_the_same_provider_at_every_index'),
        ]:
            (root / 'src/lib.rs').write_text(mutant)
            result = subprocess.run(['cargo', 'test', '--offline', '--manifest-path', str(root / 'Cargo.toml'), '--target-dir', str(root / 'target'), '--lib', test], cwd=ROOT / 'src', text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            if result.returncode != 101 or 'test result: FAILED' not in result.stdout or f'tests::{test} ... FAILED' not in result.stdout:
                raise ValueError(f'{name}: expected the named assertion to fail, not a build failure:\n{result.stdout}')
            print(f'driver-event-dispatch: host regression rejected {name}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--source', type=Path, help='validate one source copy without self-tests')
    args = parser.parse_args()
    try:
        source = (args.source or SOURCE).read_text()
        check(source)
        if args.source is None:
            rejected_mutations(source)
            regression_mutations()
            subprocess.run([sys.executable, str(ROOT / 'src/tools/check-device-manager-progress.py')], check=True)
            subprocess.run([sys.executable, str(ROOT / 'src/tools/check-device-claim-result.py')], check=True)
            subprocess.run([sys.executable, str(ROOT / 'src/tools/check-device-policy.py')], check=True)
            subprocess.run([sys.executable, str(ROOT / 'src/tools/check-driver-lifecycle.py')], check=True)
            subprocess.run([sys.executable, str(ROOT / 'src/tools/check-dev-channel-control.py')], check=True)
        print('driver-event-dispatch: passed')
    except (ValueError, OSError) as error:
        parser.exit(1, f'driver-event-dispatch: {error}\n')


if __name__ == '__main__':
    main()
