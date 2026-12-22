#!/usr/bin/env python3
"""Execute production driver deadlines, bounded supervision and dependency-stop ordering.

DeviceManager's own functions run here against a model of the four things they ask the kernel for: a clock, a channel that
stamps each message as it is queued, a wait that looks at its handles one after another, and a send that may find no room.
Time moves only where a case says so, so a frame's arrival and its reading are two ticks a case chooses separately.
"""
from pathlib import Path
import subprocess
import tempfile

from importlib.util import module_from_spec, spec_from_file_location

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("manager_progress", Path(__file__).with_name("check-device-manager-progress.py"))
progress = module_from_spec(spec)
spec.loader.exec_module(progress)
item = progress.item

FIXTURE = r'''
#![allow(dead_code, unused_unsafe, unused_variables, private_interfaces)]
extern crate alloc;
mod driver_binding { pub use ::driver_binding::*; pub use super::{Beat, answers_in_time, window_closed}; }
use driver_binding::{BindingEvent, BindingQueue, BindingRecord, BindingState, BindingId, StopIntent, FailureCause};
use std::{cell::RefCell, collections::{HashMap, HashSet, VecDeque}};
// HOW OFTEN AND HOW SOON is the program's own module, compiled whole.
mod restarts { RESTARTS }
#[path = "DEVICE_REPLY"] mod device_reply;
use restarts::{Further, Retries};
const MAX_NODES_IN_FLIGHT: usize = 128;
mod abi { pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024; pub const MAX_WAIT_HANDLES: usize = 256; pub const ERR_TIMED_OUT: i64 = -110; pub const ERR_INVALID: i64 = -22; }
const WAIT_CHANNEL: u8 = 0;
const WAIT_EXIT: u8 = 1;
const WAIT_CLAIM: u8 = 2;

// ONE THING THE WORLD DOES BY ITSELF, at a point a case names. `Put` is a peer's send: stamped with the clock as it stands
// THEN, which is what makes arrival and reading two different ticks.
#[derive(Clone)]
enum Act { Time(u64), Put(u64, Vec<u8>), Close(u64), Exit(u64), Settle(u64) }
#[derive(Default)]
struct Pipe { frames: VecDeque<(u64, Vec<u8>)>, closed: bool, refill: Option<Vec<u8>>, taken: usize, sent: Vec<(u64, Vec<u8>)> }
#[derive(Default)]
struct World {
    now: u64,
    pipes: HashMap<u64, Pipe>,
    // What happens right after the next poll that finds a channel with nothing on it.
    on_empty: VecDeque<Vec<Act>>,
    // What happens after a `wait_any` has looked at one handle and found it quiet, before it looks at the next.
    on_look: Vec<(u64, Vec<Act>)>,
    // What the next sends answer, and what happens after each. Past the script every send is taken.
    sends: VecDeque<(SendOutcome, Vec<Act>)>,
    exited: HashSet<u64>,
    settled: HashSet<u64>,
    polls: Vec<u64>,
    waits: Vec<Vec<u64>>,
    broken_wait: bool,
    // A wait that found nothing and had only a teardown's deadline to come back for: nothing more happens by itself.
    parked: bool,
    effects: Vec<(bool, u64)>,
    incidents: Vec<FailureCause>,
    log: String,
}
thread_local! { static WORLD: RefCell<World> = RefCell::new(World::default()); }
fn world<T>(with: impl FnOnce(&mut World) -> T) -> T { WORLD.with_borrow_mut(with) }
impl World {
    fn act(&mut self, acts: Vec<Act>) {
        for act in acts {
            match act {
                Act::Time(now) => { assert!(now >= self.now, "the clock never goes back"); self.now = now; }
                Act::Put(channel, frame) => { let now = self.now; self.pipes.entry(channel).or_default().frames.push_back((now, frame)); }
                Act::Close(channel) => self.pipes.entry(channel).or_default().closed = true,
                Act::Exit(process) => { self.exited.insert(process); }
                Act::Settle(claim) => { self.settled.insert(claim); }
            }
        }
    }
    fn ready(&mut self, handle: u64) -> bool {
        self.exited.contains(&handle) || self.settled.contains(&handle) || self.pipes.get(&handle).is_some_and(|pipe| pipe.closed || !pipe.frames.is_empty())
    }
}
fn clock() -> u64 { world(|world| world.now) }
fn yield_now() {}
fn sleep_until(due: u64) { world(|world| world.now = world.now.max(due)); }
fn print(text: &[u8]) { world(|world| world.log.push_str(core::str::from_utf8(text).unwrap())); }
fn print_driver_name(name: &[u8]) { print(name); }
fn close(_: u64) {}
fn signal(_: u64, _: u32) -> i64 { 0 }
fn domain_kill(_: u64) {}
const SIG_KILL: u32 = 9;
const CLAIM_STATE_RELEASING: u32 = 2;
// THE RELEASE IS ALWAYS SOMETHING TO WAIT FOR here, so no case can pass without its claim being confirmed on its own.
fn device_release(_: u64) -> i64 { CLAIM_STATE_RELEASING as i64 }
struct ClaimInfo { settled: u32, state: u32 }
fn device_claim_info(claim: u64) -> Result<ClaimInfo, ()> { Ok(world(|world| ClaimInfo { settled: world.settled.contains(&claim) as u32, state: driver_binding::CLAIM_FREE })) }
fn wait(handle: u64, due: u64) -> i64 { world(|world| if world.ready(handle) { 0 } else { world.now = world.now.max(due); abi::ERR_TIMED_OUT }) }
fn poll_ready(handle: u64) -> bool { world(|world| world.ready(handle)) }
fn wait_any(handles: &[u64], due: u64) -> i64 {
    world(|world| {
        world.waits.push(handles.to_vec());
        assert!(world.waits.len() <= 4096, "a wait that never settles anything");
        if world.broken_wait { return abi::ERR_INVALID; }
        for (at, &handle) in handles.iter().enumerate() {
            if world.ready(handle) { return at as i64; }
            if let Some(found) = world.on_look.iter().position(|(watched, _)| *watched == handle) {
                let (_, acts) = world.on_look.remove(found);
                world.act(acts);
            }
        }
        assert!(due != 0, "a wait with nothing ready and no deadline: whatever was owed is never looked at again");
        world.parked = due >= TEARDOWN_TICKS;
        if !world.parked { world.now = world.now.max(due); }
        abi::ERR_TIMED_OUT
    })
}
// Far past every deadline a case sets, so a teardown here ends by its two confirmations or not at all.
const TEARDOWN_TICKS: u64 = 1_000_000;
mod wire { pub struct Handles; impl Handles { pub fn as_slice(&self) -> &[u64] { &[] } } }
enum PolledStamped { Message { len: usize, handles: wire::Handles, arrived: u64 }, Empty, Closed }
fn try_recv_caps_stamped(channel: u64, buf: &mut [u8]) -> PolledStamped {
    world(|world| {
        world.polls.push(channel);
        assert!(world.polls.len() <= 8192, "one refilled channel never returned to supervision");
        let now = world.now;
        let pipe = world.pipes.entry(channel).or_default();
        let Some((arrived, frame)) = pipe.frames.pop_front() else {
            if pipe.closed { return PolledStamped::Closed; }
            if let Some(acts) = world.on_empty.pop_front() { world.act(acts); }
            return PolledStamped::Empty;
        };
        pipe.taken += 1;
        // A peer that refills the slot it was just given, for as long as it is asked to.
        if let Some(frame) = &pipe.refill { let frame = frame.clone(); pipe.frames.push_back((now, frame)); }
        buf[..frame.len()].copy_from_slice(&frame);
        PolledStamped::Message { len: frame.len(), handles: wire::Handles, arrived }
    })
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum SendOutcome { Delivered, Failed, Stalled }
fn try_send_outcome(channel: u64, bytes: &[u8], _: u64) -> SendOutcome {
    world(|world| {
        let (outcome, acts) = world.sends.pop_front().unwrap_or((SendOutcome::Delivered, Vec::new()));
        if outcome == SendOutcome::Delivered {
            let now = world.now;
            world.pipes.entry(channel).or_default().sent.push((now, bytes.to_vec()));
            if bytes[OPCODE_AT] == driver_protocol::Opcode::Stop as u8 { world.effects.push((true, channel)); }
        }
        world.act(acts);
        outcome
    })
}
struct Offers;
impl Offers { fn push(&mut self, _: u16, _: u16, _: &[u8], _: u64) -> bool { panic!("control fixture is not an offer"); } fn close_all(&mut self) {} }
#[derive(Clone, Copy, Default)] struct ClaimKey;
#[derive(Clone, Copy)] struct DomainStats;
fn domain_stats(_: u64) -> Option<DomainStats> { None }
fn report_incident(_: &[u8], report: &Diagnostic) { world(|world| world.incidents.push(report.cause)); }
// An incident opens for a chain - a bring-up or a recovery - as the manager's does; the fixture's window is fixed.
struct Incident { opened: bool, deadline: u64, teardown_reserve: u64 }
impl Incident {
    fn open(_: driver_binding::Chain) -> Self { Self { opened: true, deadline: 0, teardown_reserve: 20 } }
    fn teardown_deadline(&self) -> u64 { clock() + TEARDOWN_TICKS }
    fn allows_backoff(&self, _: u64) -> bool { true }
}
const TICKS_PER_SECOND: u64 = 100;
struct Entry { name: &'static [u8], bootstrap: bool, requires: &'static [u16], provides: &'static [(u16, u16, u16)], heartbeat_deadline: Option<u32> }
static PROVIDER: Entry = Entry { name: b"provider", bootstrap: false, requires: &[], provides: &[(1, 0, 1)], heartbeat_deadline: None };
static MIDDLE: Entry = Entry { name: b"middle", bootstrap: false, requires: &[1], provides: &[(2, 0, 1)], heartbeat_deadline: None };
static LEAF: Entry = Entry { name: b"leaf", bootstrap: false, requires: &[2], provides: &[], heartbeat_deadline: None };
static OTHER: Entry = Entry { name: b"other", bootstrap: false, requires: &[], provides: &[], heartbeat_deadline: None };
const DRIVER_REGISTRY: [&Entry; 4] = [&PROVIDER, &MIDDLE, &LEAF, &OTHER];
struct Node {
    record: BindingRecord, id: BindingId, binding: Option<Binding>, teardown: Option<Teardown>,
    stop_intent: StopIntent, stop_deadline: u64, exchange: Exchange, ready_deadline: u64, queue: BindingQueue,
    last_opcode: u16, last_frame_at: u64, beat: Heartbeat, offers: Offers, incident: Incident,
    incident_report: Option<Diagnostic>, incident_stored: bool, incident_serial: u64, retries: Retries, waiting_for_claim: bool,
    candidates: Vec<&'static Entry>, candidate: usize, running: Option<usize>, spent: Option<usize>, preferred: Option<usize>,
    disabled_by_policy: bool, retry_pending: bool, restart_requested: bool, retry_once: bool,
    retry_at: u64, selection_pending: bool, bind_at: u64, ended_at: u64,
    // The paths these tables do not take still name them: the firmware connections' needs, the number a node
    // asked its driver with, and the sleep's question and answer.
    needs: Vec<Need>, node_request: u64, sleep_asked: SleepAsked, sleep_answer: Option<SleepAnswer>,
}
struct Need { controller: BindingId, kind: u16 }
#[derive(Clone, Copy, PartialEq, Eq)] enum SleepAsked { None, Suspend, Resume }
#[derive(Clone, Copy)] enum SleepAnswer { Suspended(driver_protocol::Suspended), Resumed(bool) }
// The handles one binding holds, told apart by what they are so a case can name them: the channel is the device's number.
fn process_of(channel: u64) -> u64 { channel + 100 }
fn claim_of(channel: u64) -> u64 { channel + 200 }
fn bound(channel: u64) -> Binding { Binding { domain: 0, process: process_of(channel), channel, claim: claim_of(channel), key: ClaimKey } }
impl Node {
    fn new(channel: u64, entry: &'static Entry) -> Self {
        let mut record = BindingRecord::new(); assert!(record.move_to(BindingState::Binding, None));
        let mut node = Self { record, id: BindingId::new(0, channel as u8, 0, 1), binding: None, teardown: None,
            stop_intent: StopIntent::Fault, stop_deadline: 0, exchange: Exchange::default(), ready_deadline: 100, queue: BindingQueue::new(),
            last_opcode: 0, last_frame_at: 0, beat: Heartbeat::default(), offers: Offers, incident: Incident::open(driver_binding::Chain::BringUp),
            incident_report: None, incident_stored: false, incident_serial: 0, retries: Retries::default(), waiting_for_claim: false,
            candidates: vec![entry], candidate: 0, running: Some(0), spent: None, preferred: None,
            disabled_by_policy: false, retry_pending: false, restart_requested: false, retry_once: false,
            retry_at: 0, selection_pending: false, bind_at: 0, ended_at: 0,
            needs: Vec::new(), node_request: 0, sleep_asked: SleepAsked::None, sleep_answer: None };
        node.retries.streak.charge();
        node.install(bound(channel));
        node
    }
    fn finish_operator_attempt(&mut self) -> bool { self.retry_pending = false; self.retry_once = false; false }
    fn driver_name(&self) -> &'static [u8] { b"fixture" }
    NODE_METHODS
}
mod proto { pub mod system { #[derive(PartialEq, Eq)] pub enum PolicyVerb { Disable, Enable, Select, Retry } } }
// Nothing here waits for a provider that comes back; what losing one does is `apply_policy`'s and runs whole.
fn settle_dependencies(_: &mut [Node], _: &mut Catalogue) -> usize { 0 }
fn candidate_position(_: &Node, _: &[u8]) -> Option<usize> { None }
struct Catalogue { entries: Vec<(BindingId, u16)> }
impl Catalogue {
    fn count_of(&self, kind: u16) -> usize { self.entries.iter().filter(|entry| entry.1 == kind).count() }
    fn count_for(&self, id: BindingId, kind: u16) -> usize { self.entries.iter().filter(|entry| entry.0 == id && entry.1 == kind).count() }
    fn serving(&self, controller: BindingId, kind: u16) -> Option<usize> { self.entries.iter().position(|entry| entry.0 == controller && entry.1 == kind) }
    fn withdraw_binding(&mut self, id: BindingId) -> usize {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.0 != id);
        world(|world| world.effects.push((false, id.dev as u64)));
        before - self.entries.len()
    }
    fn retire_binding(&mut self, _: BindingId) {}
    fn publish_all(&mut self, _: BindingId, _: &Entry, _: &mut Offers) {}
    fn withdraw(&mut self, _: BindingId, _: u16) -> Option<()> { None }
    fn disconnected(&mut self, _: BindingId, _: u16) {}
}
#[cfg(test)] mod tests;
'''

TESTS = r'''
use super::*;
use driver_protocol::{DriverFailureCode, Opcode};
fn message(opcode: Opcode, generation: u64, payload: &[u8]) -> Vec<u8> {
    let mut frame = driver_protocol::Header { version: driver_protocol::VERSION, opcode, generation, payload_len: payload.len() as u32 }.encode().to_vec();
    frame.extend_from_slice(payload);
    frame
}
fn ready() -> Vec<u8> { message(Opcode::Ready, 1, &[]) }
fn stopped() -> Vec<u8> { message(Opcode::Stopped, 1, &[]) }
fn pong(sequence: u32) -> Vec<u8> { message(Opcode::Pong, 1, &sequence.to_le_bytes()) }
fn failed(code: DriverFailureCode) -> Vec<u8> { message(Opcode::Failed, 1, &(code as u16).to_le_bytes()) }
// A header no decoder takes: traffic, and an answer to nothing.
fn junk() -> Vec<u8> { vec![0; driver_protocol::HEADER_LEN] }
fn put(channel: u64, at: u64, frame: Vec<u8>) { world(|world| world.pipes.entry(channel).or_default().frames.push_back((at, frame))); }
fn at(now: u64) { world(|world| world.now = now); }
fn log(text: &str) -> usize { world(|world| world.log.matches(text).count()) }
fn incidents() -> Vec<FailureCause> { world(|world| world.incidents.clone()) }
fn catalogue() -> Catalogue { Catalogue { entries: Vec::new() } }
fn drain(node: &mut Node) { unsafe { drain_channel(node, &mut [0; 128]); } }
fn reduce(node: &mut Node) -> Step { unsafe { advance(node, b"fixture", &mut catalogue()) } }
// The bring-up loop's shape: the pump, then every node's own events - for so many passes, or until only a confirmation that
// is not coming is left to wait for.
fn supervise(nodes: &mut [Node], passes: usize) {
    let mut catalogue = catalogue();
    world(|world| world.parked = false);
    for _ in 0..passes {
        if !unsafe { pump(nodes, 0, &mut catalogue, &mut [0; 128]) } { return; }
        for node in nodes.iter_mut() { let _ = unsafe { advance(node, b"fixture", &mut catalogue) }; }
        if world(|world| world.parked) { return; }
    }
}
fn events(node: &mut Node) -> Vec<BindingEvent> {
    let mut out = Vec::new();
    while let Some(event) = node.queue.pop(node.id.generation) { out.push(event); }
    out
}
// An `Online` driver asked `PING(1)` at 5 against a deadline of `length` ticks.
fn supervised_for(channel: u64, length: u32) -> Node {
    let mut node = Node::new(channel, &OTHER);
    assert!(node.record.move_to(BindingState::Online, None));
    node.ready_deadline = 0;
    node.beat.arm(Some(length), 0, 5);
    assert_eq!(node.beat.tick(5), Beat::Ask(1));
    node.beat.asked(5, Some(5));
    node
}
fn supervised(channel: u64) -> Node { supervised_for(channel, 10) }
// A driver an operator has asked to stop at `asked`, through the production send, with its slice ending at `deadline`.
fn stopping(channel: u64, asked: u64, deadline: u64) -> Node {
    let mut node = Node::new(channel, &OTHER);
    assert!(node.record.move_to(BindingState::Online, None));
    node.ready_deadline = 0;
    node.stop_intent = StopIntent::OperatorDisable;
    at(asked);
    unsafe { begin_operator_stop(&mut node, &mut catalogue()); }
    assert!(node.record.state == BindingState::Stopping && node.stop_deadline > asked);
    node.stop_deadline = deadline;
    node
}
// How a stop ended, from the teardown it left: planned or forced, and the one cause recorded for it.
fn stop_outcome(node: &Node) -> (bool, Vec<FailureCause>) {
    let teardown = node.teardown.as_ref().expect("the stop must have ended the binding");
    assert!(teardown.intent == StopIntent::OperatorDisable);
    (teardown.planned_stop, incidents())
}
fn misses(node: &mut Node) -> u32 {
    let before = node.beat.missed();
    let _ = reduce(node);
    assert!(node.record.state == BindingState::Online, "an expiry marks the driver and leaves it running");
    node.beat.missed() - before
}

// ------------------------------------------------------------------- one answer, by when it came
//
// THE ARRIVAL DECIDES AND THE READING DOES NOT: every one of these is read at 140, forty ticks past its deadline, because
// that is when a busy supervisor came back to its channels.
#[test]
fn an_answer_is_timed_by_its_arrival() {
    for (arrived, timely) in [(99, true), (100, false), (101, false)] {
        let mut node = Node::new(1, &OTHER);
        put(1, arrived, ready());
        at(140);
        drain(&mut node);
        assert!(matches!(events(&mut node)[..], [BindingEvent::Ready { .. }]) == timely, "READY stamped {arrived}");
        let mut node = Node::new(1, &OTHER);
        put(1, arrived, ready());
        drain(&mut node);
        let _ = reduce(&mut node);
        assert!(node.record.state == if timely { BindingState::Online } else { BindingState::Stopping });

        world(|world| *world = World::default());
        let mut node = supervised_for(1, 95);
        put(1, arrived, pong(1));
        at(140);
        drain(&mut node);
        assert_eq!(misses(&mut node), u32::from(!timely), "PONG stamped {arrived}");
        if timely { assert_eq!(node.beat.wake_at(), 99 + driver_protocol::heartbeat_period(95) as u64, "and the next ping is a period after the answer came"); }

        world(|world| *world = World::default());
        let mut node = stopping(1, 90, 100);
        put(1, arrived, stopped());
        at(140);
        drain(&mut node);
        let _ = reduce(&mut node);
        assert!(stop_outcome(&node) == if timely { (true, vec![]) } else { (false, vec![FailureCause::Hung]) }, "STOPPED stamped {arrived}");
        world(|world| *world = World::default());
    }
}
#[test]
fn a_bind_answer_is_reported_with_when_it_came_and_when_it_was_read() {
    for (arrived, line) in [(99, "bind window fixture = 59 tick(s) from BIND to READY, read 41 tick(s) after it arrived\n"), (100, "bind window fixture = 60 tick(s) from BIND to READY, read 40 tick(s) after it arrived, 0 tick(s) past its deadline - refused\n"), (103, "bind window fixture = 63 tick(s) from BIND to READY, read 37 tick(s) after it arrived, 3 tick(s) past its deadline - refused\n")] {
        world(|world| *world = World::default());
        let mut node = Node::new(1, &OTHER);
        node.bind_at = 40;
        put(1, arrived, ready());
        at(140);
        drain(&mut node);
        assert_eq!(log(line), 1, "{}", world(|world| world.log.clone()));
        // And a second one answers nothing, however it is stamped.
        put(1, arrived, ready());
        drain(&mut node);
        assert!(events(&mut node).len() == 1, "one bind has one outcome");
    }
}
// SILENCE STILL ENDS A WAIT, and the look that proves it needs no frame at all.
#[test]
fn a_wait_nothing_answered_ends_once() {
    let mut node = Node::new(1, &OTHER);
    supervise(core::slice::from_mut(&mut node), 2);
    assert!(node.record.state == BindingState::Stopping && incidents() == [FailureCause::HandshakeTimeout]);
    assert_eq!(world(|world| world.now), 100, "at the deadline and not after it");

    world(|world| *world = World::default());
    let mut node = supervised(1);
    at(15);
    drain(&mut node); drain(&mut node);
    assert_eq!(misses(&mut node), 1);

    world(|world| *world = World::default());
    let mut node = stopping(1, 90, 100);
    supervise(core::slice::from_mut(&mut node), 2);
    assert!(stop_outcome(&node) == (false, vec![FailureCause::Hung]));
}
// A TIMELY ANSWER ALREADY QUEUED WHEN A LATE PASS COMES: the timers of every later pass find it settled.
#[test]
fn an_answer_awaiting_reduction_is_not_timed_out() {
    let mut node = Node::new(1, &OTHER);
    put(1, 99, ready());
    at(99);
    drain(&mut node);
    at(140);
    for _ in 0..3 {
        assert_eq!(unsafe { tick_handshakes(core::slice::from_ref(&node), 0) }, 0, "a bind that was answered has nothing to wake for");
        drain(&mut node);
    }
    assert!(matches!(events(&mut node)[..], [BindingEvent::Ready { .. }]));
}

// ------------------------------------------------------------------- the clock before the poll
//
// EMPTY AT 98, AN ANSWER AT 99, AND THE CLOCK AT 101 when the supervisor next looks at it. The poll was too early to say
// anything about the deadline, so there is another one.
#[test]
fn an_empty_poll_from_before_the_deadline_proves_nothing() {
    for answered in [true, false] {
        let after = |frame: Vec<u8>| if answered { vec![Act::Time(99), Act::Put(1, frame), Act::Time(101)] } else { vec![Act::Time(101)] };
        world(|world| *world = World::default());
        let mut node = Node::new(1, &OTHER);
        at(98);
        world(|world| world.on_empty = [after(ready())].into());
        drain(&mut node);
        assert!(match events(&mut node)[..] { [BindingEvent::Ready { .. }] => answered, [BindingEvent::TimedOut { .. }] => !answered, _ => false });
        assert_eq!(world(|world| world.polls.len()), if answered { 3 } else { 2 }, "the empty channel is polled a second time and not a third");

        world(|world| *world = World::default());
        let mut node = supervised_for(1, 95);
        at(98);
        world(|world| world.on_empty = [after(pong(1))].into());
        drain(&mut node);
        assert_eq!(misses(&mut node), u32::from(!answered));

        world(|world| *world = World::default());
        let mut node = stopping(1, 90, 100);
        at(98);
        world(|world| world.on_empty = [after(stopped())].into());
        drain(&mut node);
        let _ = reduce(&mut node);
        assert!(stop_outcome(&node) == if answered { (true, vec![]) } else { (false, vec![FailureCause::Hung]) });
    }
}
#[test]
fn timer_refreshes_time_after_bounded_intake() {
    let mut node = supervised(1);
    at(14);
    world(|world| world.on_empty = [vec![Act::Time(16)]].into());
    unsafe { tick_heartbeats(core::slice::from_mut(&mut node), &mut [0; 128]); }
    assert_eq!(misses(&mut node), 1, "time crossing the drain must not defer expiry");
}

// ------------------------------------------------------------------- the pass limit
#[test]
fn a_pass_cut_short_leaves_the_answer_and_comes_back_for_it() {
    // A FULL CHANNEL of traffic from inside the window, the answer behind it, and a peer that never stops. The pass ends
    // at its limit with the answer unread; that proves nothing, and the wait does not sleep on it.
    let mut nodes = [Node::new(1, &OTHER), Node::new(2, &OTHER)];
    for _ in 0..MAX_DRIVER_FRAMES_PER_PASS { put(1, 90, junk()); }
    put(1, 99, ready());
    put(2, 99, ready());
    world(|world| world.pipes.get_mut(&1).unwrap().refill = Some(junk()));
    at(140);
    unsafe { tick_heartbeats(&mut nodes, &mut [0; 128]); }
    assert!(nodes[0].queue.is_empty() && nodes[0].exchange.unfinished, "nothing is decided by a pass that was cut short");
    supervise(&mut nodes, 3);
    assert!(nodes.iter().all(|node| node.record.state == BindingState::Online), "both drivers answered inside their windows");
    assert_eq!(world(|world| world.now), 140, "and nobody slept with the answer unread");
}
// AN ONLINE DRIVER'S CHANNEL IS NOT IN THE BRING-UP'S WAIT, so what a cut-off pass left on it wakes nobody: the pass itself
// has to come back before the wait sleeps to another driver's deadline.
#[test]
fn a_cut_pass_over_a_channel_nobody_waits_on_is_resumed_before_the_sleep() {
    let mut nodes = [supervised_for(1, 95), Node::new(2, &OTHER)];
    at(10);
    for _ in 0..MAX_DRIVER_FRAMES_PER_PASS { put(1, 10, junk()); }
    put(1, 10, pong(1));
    supervise(&mut nodes, 1);
    assert!(nodes[0].beat.awaiting() && nodes[0].exchange.unfinished);
    assert_eq!(world(|world| world.now), 10, "the wait had no time to spend");
    supervise(&mut nodes, 1);
    assert!(!nodes[0].beat.awaiting() && !nodes[0].exchange.unfinished);
}
#[test]
fn refilled_channel_returns_to_other_nodes() {
    // LATE TRAFFIC WITHOUT END IS NOT AN ANSWER: the first late frame closes the window, and the second node gets its turn.
    let mut nodes = [supervised(1), supervised(2)];
    at(20);
    world(|world| world.pipes.entry(1).or_default().refill = Some(junk()));
    put(1, 20, junk());
    unsafe { tick_heartbeats(&mut nodes, &mut [0; 128]); }
    assert!(world(|world| world.polls.contains(&2)), "another node must be serviced despite continuing malformed traffic");
    assert_eq!(world(|world| world.pipes[&1].taken), MAX_DRIVER_FRAMES_PER_PASS);
    for node in &mut nodes { assert_eq!(misses(node), 1, "both expired watchdogs must reach their lifecycle queues"); }
}

// ------------------------------------------------------------------- room for the answer
//
// NO FRAME IS TAKEN THAT THE NODE'S QUEUE CANNOT KEEP. With the older events reduced the same frame is taken and is as
// timely as it was, and one stamped at the deadline is as late.
#[test]
fn a_full_queue_leaves_the_answer_on_the_channel() {
    for free in [0, 1] {
        for (arrived, timely) in [(99, true), (100, false)] {
            world(|world| *world = World::default());
            let mut node = Node::new(1, &OTHER);
            for _ in 0..driver_binding::MAX_NODE_EVENTS - free { assert!(node.push(BindingEvent::Offered { generation: 1 })); }
            put(1, arrived, ready());
            at(140);
            for _ in 0..3 { drain(&mut node); }
            assert!(world(|world| world.pipes[&1].frames.len()) == 1 && node.exchange.unfinished, "{free} free slot(s): the frame stays where it is");
            assert!(events(&mut node).iter().all(|event| matches!(event, BindingEvent::Offered { .. })), "and nothing is concluded from not reading it");
            drain(&mut node);
            assert!(match events(&mut node)[..] { [BindingEvent::Ready { .. }] => timely, [BindingEvent::TimedOut { .. }] => !timely, _ => false }, "stamped {arrived}");
        }
    }
}
#[test]
fn a_frame_from_another_generation_answers_nothing() {
    let mut node = Node::new(1, &OTHER);
    put(1, 50, message(Opcode::Ready, 2, &[]));
    at(60);
    drain(&mut node);
    assert!(node.queue.is_empty() && !node.exchange.settled);
    at(140);
    drain(&mut node);
    assert!(matches!(events(&mut node)[..], [BindingEvent::TimedOut { .. }]));
}
// AN EXPIRY ESTABLISHED AND REFUSED BY A FULL QUEUE is final all the same: it goes in front of whatever is read next.
#[test]
fn full_queue_preserves_watchdog_expiry() {
    let mut node = supervised(1);
    at(20);
    assert!(node.beat.expire(20));
    for _ in 0..driver_binding::MAX_NODE_EVENTS { node.push(BindingEvent::Ponged { generation: 1, sequence: 2 }); }
    let wake = unsafe { tick_heartbeats(core::slice::from_mut(&mut node), &mut [0; 128]) };
    assert!(node.beat.expiry_pending(), "nobody has it yet");
    assert_eq!(wake, 15, "a full queue must leave expiry runnable");
    assert_eq!(misses(&mut node), 0);
    put(1, 14, pong(1));
    put(1, 20, pong(1));
    drain(&mut node);
    assert_eq!(misses(&mut node), 1, "a reply cannot cancel an expiry while its delivery is pending");
    assert!(!node.beat.awaiting());
}
#[test]
fn continuing_traffic_cannot_starve_pending_expiry() {
    let mut node = supervised(1);
    at(20);
    assert!(node.beat.expire(20));
    world(|world| world.pipes.entry(1).or_default().refill = Some(pong(2)));
    put(1, 20, pong(2));
    // The queue is empty and the peer fills it: the verdict is first in it, not behind the traffic.
    drain(&mut node);
    assert!(matches!(events(&mut node)[0], BindingEvent::Wedged { .. }), "fresh traffic cannot overtake an already pending expiry");
    assert_eq!(node.beat.wake_at(), 0);
}
#[test]
fn direct_intake_prioritizes_new_expiry_before_traffic() {
    // THE FRAME THAT PROVES THE SILENCE is behind it in the queue, whatever it is - here the late answer itself.
    let mut node = supervised(1);
    put(1, 16, pong(1));
    at(16);
    drain(&mut node);
    assert!(matches!(events(&mut node)[..], [BindingEvent::Wedged { .. }, BindingEvent::Ponged { .. }]));
    assert_eq!(node.beat.wake_at(), 0);
}
#[test]
fn an_expiry_losing_to_exit_cannot_fault_the_replacement_handshake() {
    let mut node = supervised(1);
    at(20);
    assert!(node.beat.expire(20));
    node.exchange.exited = true;
    node.exchange.ended = true;
    node.push(BindingEvent::Exited { generation: 1 });
    let _ = reduce(&mut node);
    assert!(node.record.state == BindingState::Stopping);
    // Confirmed teardown and retry install a new binding before READY rearms its heartbeat.
    node.teardown = None;
    assert!(node.record.move_to(BindingState::Backoff, None));
    assert!(node.record.move_to(BindingState::Binding, None));
    node.id.generation = 2;
    node.ready_deadline = 200;
    node.install(bound(1));
    drain(&mut node);
    assert!(node.queue.is_empty(), "the previous generation's heartbeat cannot fault a replacement handshake");
    assert!(node.record.state == BindingState::Binding && !node.beat.expiry_pending());
}
#[test]
fn unrelated_frames_do_not_answer_the_outstanding_ping() {
    let mut node = supervised(1);
    for frame in [ready(), message(Opcode::Pong, 2, &1u32.to_le_bytes()), pong(2)] { put(1, 6, frame); }
    at(6);
    drain(&mut node);
    assert!(node.beat.awaiting());
    assert_eq!(node.beat.wake_at(), 15);
    assert_eq!(misses(&mut node), 0);
    at(16);
    drain(&mut node);
    assert_eq!(misses(&mut node), 1);
}
#[test]
fn reply_admission_itself_establishes_durable_expiry() {
    let mut node = supervised(1);
    assert!(!node.beat.answered(1, 16, 5));
    assert!(node.beat.expiry_pending());
    assert_eq!(node.beat.tick(100), Beat::Wedged);
}

// ------------------------------------------------------------------- the ping that went, and the one that did not
//
// `PONG(1)` QUEUED AT 4 AND `PING(1)` SENT AT 5, both read long after 15. By then the frame reads like an answer.
#[test]
fn a_pong_is_an_answer_only_to_a_ping_that_was_delivered_before_it() {
    for (sent, genuine, missed) in [(SendOutcome::Delivered, false, 1), (SendOutcome::Delivered, true, 0), (SendOutcome::Stalled, false, 1), (SendOutcome::Stalled, true, 1)] {
        world(|world| *world = World::default());
        let mut node = Node::new(1, &OTHER);
        assert!(node.record.move_to(BindingState::Online, None));
        node.beat.arm(Some(10), 0, 5);
        at(4);
        let mut acts = vec![Act::Put(1, pong(1)), Act::Time(5)];
        // The drain that finds nothing, the pong that comes after it, and the ping after that.
        world(|world| world.on_empty = [core::mem::take(&mut acts)].into());
        world(|world| world.sends = [(sent, if genuine { vec![Act::Put(1, pong(1))] } else { vec![] })].into());
        let wake = unsafe { tick_heartbeats(core::slice::from_mut(&mut node), &mut [0; 128]) };
        assert_eq!(wake, 15, "the ping is asked and its deadline runs, delivered or not");
        at(40);
        drain(&mut node);
        assert_eq!(misses(&mut node), missed);
        assert_eq!(world(|world| world.pipes[&1].sent.len()), usize::from(sent == SendOutcome::Delivered), "nobody sent it again");
        // AND SUPERVISION GOES ON, whichever way that beat ended.
        at(60);
        unsafe { tick_heartbeats(core::slice::from_mut(&mut node), &mut [0; 128]); }
        assert!(node.beat.awaiting());
        put(1, 60, pong(2));
        drain(&mut node);
        assert_eq!(misses(&mut node), 0);
        assert!(!node.beat.awaiting());
    }
}

// ------------------------------------------------------------------- the stop that went, and the one that did not
//
// STALLED AT 97, A `STOPPED` ON ITS OWN AT 98, DELIVERED AT 99. That frame was on its way before the driver had been asked.
#[test]
fn a_stopped_is_an_answer_only_to_a_stop_that_was_delivered_before_it() {
    for (delivered, genuine) in [(true, false), (true, true), (false, false), (false, true)] {
        world(|world| *world = World::default());
        world(|world| world.sends = [(SendOutcome::Stalled, vec![Act::Time(98), Act::Put(1, stopped()), Act::Time(99)]), (if delivered { SendOutcome::Delivered } else { SendOutcome::Failed }, if genuine { vec![Act::Put(1, stopped())] } else { vec![] })].into());
        let mut node = stopping(1, 97, 110);
        at(140);
        drain(&mut node);
        let _ = reduce(&mut node);
        assert!(stop_outcome(&node) == if delivered && genuine { (true, vec![]) } else { (false, vec![FailureCause::Hung]) }, "delivered {delivered}, answered {genuine}");
        assert_eq!(log("a late or duplicate STOPPED was refused"), if genuine && delivered { 1 } else { 1 + usize::from(genuine) });
    }
}
#[test]
fn a_shutdown_inherits_when_the_stop_was_sent() {
    // THE EARLIER BOUND IS THE BOUND, whichever it is: a reply between the two is late, read whenever.
    for (own, overall) in [(100, 200), (200, 100)] {
        for (arrived, timely) in [(99, true), (100, false)] {
            world(|world| *world = World::default());
            let mut node = stopping(1, 90, own);
            put(1, arrived, stopped());
            world(|world| { world.exited.insert(process_of(1)); world.settled.insert(claim_of(1)); });
            at(140);
            unsafe { settle_shutdown_node(&mut node, &mut catalogue(), &mut [0; 128], overall); }
            assert!(node.binding.is_none() && node.teardown.is_none());
            assert!(incidents() == if timely { vec![] } else { vec![FailureCause::Hung] }, "own {own}, overall {overall}, stamped {arrived}");
        }
    }
}
#[test]
fn a_shutdown_waits_for_what_the_exit_left_behind() {
    // The process is what wakes it, and the answer is on the channel it had already looked at.
    let mut node = stopping(1, 90, 100);
    world(|world| world.on_look = vec![(1, vec![Act::Time(99), Act::Put(1, stopped()), Act::Exit(process_of(1)), Act::Settle(claim_of(1)), Act::Time(140)])]);
    unsafe { settle_shutdown_node(&mut node, &mut catalogue(), &mut [0; 128], 500); }
    assert!(incidents().is_empty() && node.record.state == BindingState::Disabled, "a clean stop, and its teardown confirmed by the exit already seen");
}
#[test]
fn old_heartbeat_cannot_expire_a_planned_stop() {
    let mut node = supervised(1);
    // An expiry queued while it was `Online`, and the operator's stop before it was reduced.
    node.push(BindingEvent::Wedged { generation: 1 });
    node.stop_intent = StopIntent::OperatorDisable;
    at(20);
    unsafe { begin_operator_stop(&mut node, &mut catalogue()); }
    put(1, 20, pong(1));
    drain(&mut node);
    let _ = reduce(&mut node);
    assert!(node.record.state == BindingState::Stopping && node.binding.is_some() && node.teardown.is_none(), "the stop has its own slice and the watchdog no say in it");
    assert!(incidents().is_empty() && !node.beat.expiry_pending());
}

// ------------------------------------------------------------------- the last word, and the end
//
// A DRIVER'S LAST FRAME AND ITS CLOSURE READ IN ONE PASS, with no word from its process yet. The frame is the outcome and
// the closure is the teardown's; an empty closure is a driver that died.
#[test]
fn a_closure_behind_an_answer_is_not_a_second_outcome() {
    for (frame, planned, cause) in [(Some(stopped()), true, vec![]), (Some(failed(DriverFailureCode::UnsupportedDevice)), false, vec![FailureCause::DriverReported(DriverFailureCode::UnsupportedDevice)]), (None, false, vec![FailureCause::DriverExited])] {
        world(|world| *world = World::default());
        let mut node = if planned { stopping(1, 90, 100) } else { Node::new(1, &OTHER) };
        if let Some(frame) = frame { put(1, 99, frame); }
        world(|world| world.act(vec![Act::Close(1)]));
        at(if planned || !cause.contains(&FailureCause::DriverExited) { 140 } else { 60 });
        supervise(core::slice::from_mut(&mut node), 9);
        assert!(incidents() == cause);
        let teardown = node.teardown.as_ref().expect("a closed channel does not say that the process has gone");
        assert!(teardown.planned_stop == planned && !teardown.pending.exited && teardown.pending.state.is_none());
        confirmed_only_by_both(&mut node);
    }
}
// Its exit alone does not give the device back, and neither did the closure.
fn confirmed_only_by_both(node: &mut Node) {
    world(|world| world.act(vec![Act::Exit(process_of(1))]));
    supervise(core::slice::from_mut(node), 9);
    assert!(node.teardown.as_ref().is_some_and(|teardown| teardown.pending.exited), "the exit is one half");
    world(|world| world.act(vec![Act::Settle(claim_of(1))]));
    supervise(core::slice::from_mut(node), 9);
    assert!(node.teardown.is_none(), "the claim is the other");
}
// A TEARDOWN'S DEADLINE PASSES WHILE THE MANAGER IS WITH OTHER DRIVERS. What confirms it is on its two handles, whenever it
// is looked for - and one half of it is still not the whole.
#[test]
fn a_teardown_read_after_its_deadline_is_judged_by_what_is_there() {
    let whole = || vec![Act::Exit(process_of(1)), Act::Settle(claim_of(1))];
    for (acts, state) in [(whole(), BindingState::Disabled), (vec![Act::Exit(process_of(1))], BindingState::Quarantined), (vec![Act::Settle(claim_of(1))], BindingState::Quarantined), (vec![], BindingState::Quarantined)] {
        world(|world| *world = World::default());
        let mut node = stopping(1, 90, 100);
        put(1, 99, stopped());
        at(99);
        drain(&mut node);
        let _ = reduce(&mut node);
        let deadline = node.teardown.as_ref().expect("an answered stop ends the binding").deadline;
        world(|world| world.act(acts));
        at(deadline - 1);
        let _ = reduce(&mut node);
        assert!(node.teardown.is_some(), "the slice is not over, and nothing has woken for it");
        at(deadline + 300);
        let _ = reduce(&mut node);
        assert!(node.teardown.is_none() && node.record.state == state, "it ended {}", core::str::from_utf8(node.record.state.name()).unwrap());
    }
}
// THE PROCESS WAKES FIRST: the wait looks at the channel and finds it quiet, the driver answers and goes, and the wait
// looks at the process. Read at 140.
#[test]
fn an_exit_is_read_after_what_the_driver_said_last() {
    #[derive(Clone, Copy, PartialEq)] enum Last { Stopped, Failed, Nothing, Ready }
    // `clear` is how much is in the way: nothing, a channel's worth of traffic, or a node queue with no room.
    for last in [Last::Stopped, Last::Failed, Last::Nothing, Last::Ready] {
        for clear in [0, 1, 2] {
            world(|world| *world = World::default());
            let code = DriverFailureCode::UnsupportedDevice;
            let mut node = if last == Last::Stopped { stopping(1, 90, 100) } else { Node::new(1, &OTHER) };
            at(98);
            let mut acts = vec![Act::Time(99)];
            if clear == 1 { acts.extend((0..MAX_DRIVER_FRAMES_PER_PASS).map(|_| Act::Put(1, junk()))); }
            match last { Last::Stopped => acts.push(Act::Put(1, stopped())), Last::Failed => acts.push(Act::Put(1, failed(code))), Last::Ready => acts.push(Act::Put(1, ready())), Last::Nothing => {} }
            acts.extend([Act::Exit(process_of(1)), Act::Time(140)]);
            if clear == 2 {
                // The event queue fills up between the wait and the read.
                world(|world| world.act(acts));
                for _ in 0..driver_binding::MAX_NODE_EVENTS { node.push(BindingEvent::Offered { generation: 1 }); }
                unsafe { node_woke(&mut node, WAIT_EXIT, process_of(1), &mut [0; 128]); }
                assert!(node.exchange.exited && node.exchange.unfinished, "the end is kept until there is room to say it");
            } else {
                world(|world| world.on_look = vec![(1, acts)]);
            }
            supervise(core::slice::from_mut(&mut node), 9);
            let expected = match last { Last::Stopped => vec![], Last::Failed => vec![FailureCause::DriverReported(code)], Last::Nothing | Last::Ready => vec![FailureCause::DriverExited] };
            assert!(incidents() == expected, "one outcome, and the one the driver gave");
            assert_eq!(log("did not report in"), 0, "a driver that has gone is not one that is slow");
            let teardown = node.teardown.as_ref().expect("the claim has not settled");
            assert!(teardown.pending.exited && teardown.pending.state.is_none(), "the exit is recorded, and it is half of it");
            assert!(teardown.planned_stop == (last == Last::Stopped));
            if last == Last::Ready { assert!(world(|world| world.waits.iter().flatten().filter(|&&handle| handle == process_of(1)).count()) <= 2, "nobody waits on it for ever"); }
            world(|world| world.act(vec![Act::Settle(claim_of(1))]));
            supervise(core::slice::from_mut(&mut node), 9);
            assert!(node.teardown.is_none());

            // AND NONE OF IT IS THE NEXT DRIVER'S.
            node.record = BindingRecord::new();
            assert!(node.record.move_to(BindingState::Binding, None));
            node.id.generation = 2;
            node.stop_intent = StopIntent::Fault;
            node.ready_deadline = 300;
            node.install(bound(2));
            put(2, 200, message(Opcode::Ready, 2, &[]));
            at(200);
            let before = incidents().len();
            supervise(core::slice::from_mut(&mut node), 1);
            assert!(node.record.state == BindingState::Online && incidents().len() == before, "no exit is carried into a new binding");
            assert_eq!(node.awaited_process(), process_of(2));
        }
    }
}
// THE SAVED EXIT AND THE ANSWER REDUCED BEFORE IT IS QUEUED: the teardown is told once, by whoever knows.
#[test]
fn an_exit_seen_before_its_teardown_is_the_teardowns_confirmation() {
    let mut node = stopping(1, 90, 100);
    put(1, 99, stopped());
    for _ in 0..MAX_DRIVER_FRAMES_PER_PASS { put(1, 99, junk()); }
    world(|world| world.act(vec![Act::Exit(process_of(1))]));
    at(140);
    unsafe { node_woke(&mut node, WAIT_EXIT, process_of(1), &mut [0; 128]); }
    assert!(node.exchange.unfinished && !node.exchange.ended, "the pass was cut off with the answer taken and the end not reached");
    let _ = reduce(&mut node);
    assert!(node.teardown.as_ref().is_some_and(|teardown| teardown.planned_stop && teardown.pending.exited), "nobody has to wait for that process again");
    assert!(incidents().is_empty());
}
// A WAIT THE KERNEL REFUSES supervises nothing: every bind in flight ends, once each.
#[test]
fn an_invalid_wait_set_ends_each_wait_once() {
    let mut nodes = [Node::new(1, &OTHER), Node::new(2, &OTHER)];
    world(|world| world.broken_wait = true);
    for _ in 0..2 { assert!(unsafe { pump(&mut nodes, 0, &mut catalogue(), &mut [0; 128]) }); }
    for node in &mut nodes { assert!(matches!(events(node)[..], [BindingEvent::TimedOut { .. }])); }
}
#[test]
fn disable_orders_dependency_closure() {
    for binding in [false, true] {
        for alternate in [false, true] {
            world(|world| *world = World::default());
            at(101);
            let mut nodes = vec![Node::new(1, &PROVIDER), Node::new(2, &MIDDLE), Node::new(3, &LEAF), Node::new(4, &OTHER)];
            for node in &mut nodes { if !binding { assert!(node.record.move_to(BindingState::Online, None)); } }
            // A next-bind selection must not change the dependencies of the running driver.
            nodes[1].candidates.push(&OTHER); nodes[1].candidate = 1;
            let mut catalogue = Catalogue { entries: vec![(nodes[0].id, 1), (nodes[1].id, 2)] };
            if alternate { catalogue.entries.push((nodes[3].id, 1)); }
            unsafe { apply_policy(&mut nodes, 0, proto::system::PolicyVerb::Disable, "", &mut catalogue); }
            let effects = world(|world| world.effects.clone());
            let stops: Vec<u64> = effects.iter().filter_map(|&(stop, id)| stop.then_some(id)).collect();
            assert_eq!(stops, if alternate { vec![1] } else { vec![3, 2, 1] });
            for id in &stops {
                assert!(effects.iter().position(|effect| effect == &(false, *id)).unwrap() < effects.iter().position(|effect| effect == &(true, *id)).unwrap());
                assert_eq!(nodes[*id as usize - 1].exchange.stop_sent, Some(101), "and each knows when it was asked");
            }
            assert!(nodes[0].disabled_by_policy && nodes[0].stop_intent == StopIntent::OperatorDisable);
            if !alternate {
                for node in &nodes[1..3] { assert!(node.record.state == BindingState::Stopping && node.stop_intent == StopIntent::DependencyLost && node.stop_deadline > 101 && !node.disabled_by_policy); }
            } else { assert!(nodes[1].record.state == if binding { BindingState::Binding } else { BindingState::Online }); }
            assert!(nodes[3].record.state != BindingState::Stopping);
        }
    }
}
'''

# WHAT RUNS HERE IS THE PRODUCTION TEXT, taken out of the service by name.
FUNCTIONS = [
    "fn window_of(", "fn expire_window(", "fn expire_heartbeat(", "fn expire_planned_stop(", "fn planned_stop_deadline(", "fn drain_channel(", "fn drain_frames(", "fn report_bind_window(", "fn decimal(", "fn say_line(", "fn driver_text(",
    "fn tick_heartbeats(", "fn tick_handshakes(", "fn node_woke(", "fn pump(", "fn settle_shutdown_node(",
    "fn encode_frame(", "fn offer_frame(", "fn send_with_room_at(", "fn send_stop(",
    "fn advance(", "fn capture(", "fn retry_or_quarantine(", "fn give_up_with(", "fn give_up_with_budget(", "fn resolve_teardown(", "fn settled_claim(", "fn spend_candidate(",
    "fn apply_policy(", "fn begin_operator_stop(", "fn begin_dependency_stop(", "fn stop_nodes_that_lost_a_dependency(", "fn stoppable_on_a_lost_dependency(", "fn requirements_met(", "fn needs_met(", "fn dependency_depths(",
]
TYPES = [
    ("#[derive(Clone, Copy, Default)]\n", "struct Exchange {"), ("", "struct Binding {"), ("", "impl Binding {"), ("", "struct Attempt {"), ("", "impl Attempt {"), ("", "struct Teardown {"), ("#[derive(Clone, Copy)]\n", "struct Diagnostic {"), ("", "enum Step {"),
    ("", "struct Syscalls;\n\nimpl driver_binding::Closes for Syscalls {"),
]
METHODS = ["fn entry(&self)", "fn in_flight(&self)", "fn pop(&mut self)", "fn push(&mut self, event: BindingEvent)", "fn awaited_process(&self)", "fn install(&mut self", "fn keep_incident(&mut self", "fn protected(&self"]
CONSTANTS = ["const MAX_DRIVER_FRAMES_PER_PASS:", "const SEND_ROOM_TICKS:"]


def fixture(source: str, beat: str) -> str:
    source, module = progress.split_source(source)
    # The crate's name is this fixture's own module as well, which a glob import leaves undecided.
    module = module.replace("use driver_binding::", "use super::driver_binding::")
    constants = "\n".join(next(line for line in source.splitlines() if line.startswith(start)) for start in CONSTANTS)
    # Where a header carries its opcode, for the stub that tells a `STOP` from any other frame.
    constants += "\nconst OPCODE_AT: usize = " + str(opcode_offset()) + ";\n"
    decisions = "\n".join(item(beat, start) for start in ["pub fn window_closed(", "pub fn answers_in_time("])
    watchdog = "#[derive(Clone, Copy, Default)]\n" + item(beat, "pub struct Heartbeat {") + "\n#[derive(Clone, Copy, PartialEq, Eq, Debug)]\n" + item(beat, "pub enum Beat {") + "\n" + item(beat, "impl Heartbeat {")
    methods = "\n".join(item(source, start) for start in METHODS)
    types = "\n".join(derive + item(source, start) for derive, start in TYPES)
    return FIXTURE.replace("RESTARTS", module).replace('DEVICE_REPLY"', str(ROOT / "src/user/services/core/src/device_reply.rs") + '"').replace("NODE_METHODS", methods) + "\n".join([constants, decisions, watchdog, types] + [item(source, start) for start in FUNCTIONS])


def opcode_offset() -> int:
    encode = item((ROOT / "src/user/libs/driver/protocol/src/lib.rs").read_text(), "pub fn encode(&self)")
    line = next(line for line in encode.splitlines() if "self.opcode" in line)
    return int(line.split("[")[1].split("]")[0].split("..")[0])


def swapped(source: str, old: str, new: str) -> str:
    # A MUTATION THAT CHANGES NOTHING REJECTS NOTHING: each names text that is there exactly once.
    if source.count(old) != 1:
        raise SystemExit(f"driver-lifecycle: a mutation's text is in the source {source.count(old)} time(s), not once: {old[:90]!r}")
    return source.replace(old, new)


def within(source: str, function: str, old: str, new: str) -> str:
    body = item(source, function)
    return swapped(source, body, swapped(body, old, new))


def main() -> None:
    source = progress.production()
    beat = (ROOT / "src/user/libs/driver/binding/src/lib.rs").read_text()
    drain = "fn drain_frames("
    room = item(item(source, drain), "if node.queue.room() < 2 {")
    again = item(item(source, drain), "if driver_binding::window_closed(window_of(node), clock()) {")
    stamped = "PolledStamped::Message { len, handles, arrived } => (len, handles, arrived),"
    variants = [
        ("production", source, beat, None),
        # --- the false timeouts these rules replaced, each put back
        ("an answer timed by its reading", within(source, drain, stamped, "PolledStamped::Message { len, handles, .. } => (len, handles, clock()),"), beat, "an_answer_is_timed_by_its_arrival"),
        ("a deadline judged before the channel is read", within(source, drain, "expire_window(node, 0);", "expire_window(node, clock());"), beat, "an_answer_is_timed_by_its_arrival"),
        ("an expiry on an early empty poll", within(source, drain, "expire_window(node, sampled);", "expire_window(node, clock());"), beat, "an_empty_poll_from_before_the_deadline_proves_nothing"),
        ("no second look", within(source, drain, again, ""), beat, "timer_refreshes_time_after_bounded_intake"),
        ("an expiry by the timer alone", within(source, "fn tick_heartbeats(", "drain_channel(node, buf);", "drain_channel(node, buf);\n\t\t\texpire_window(node, clock());"), beat, "a_pass_cut_short_leaves_the_answer_and_comes_back_for_it"),
        ("an answer taken with nowhere to put it", within(source, drain, room, ""), beat, "a_full_queue_leaves_the_answer_on_the_channel"),
        ("an exit read instead of the channel", within(source, "fn node_woke(", "WAIT_EXIT if node.binding.is_some() && node.teardown.is_none() => {", "WAIT_EXIT if false => {"), beat, "an_exit_is_read_after_what_the_driver_said_last"),
        # --- the boundary and the two ends of a window
        ("a deadline tick admitted", source, swapped(swapped(beat, "deadline != 0 && evidence >= deadline", "deadline != 0 && evidence > deadline"), "&& arrived < deadline", "&& arrived <= deadline"), "an_answer_is_timed_by_its_arrival"),
        ("late READY admitted", within(source, "fn expire_window(", "driver_binding::handshake_expired(node.record.state, node.ready_deadline, evidence)", "false"), beat, "an_answer_is_timed_by_its_arrival"),
        ("a pong from before its ping", source, swapped(beat, "asked.is_some_and(|asked| asked <= arrived)", "asked.is_some()"), "a_pong_is_an_answer_only_to_a_ping_that_was_delivered_before_it"),
        ("a stalled ping answered", within(source, "fn tick_heartbeats(", "SendOutcome::Stalled => node.beat.asked(now, None),", "SendOutcome::Stalled => node.beat.asked(now, Some(sent)),"), beat, "a_pong_is_an_answer_only_to_a_ping_that_was_delivered_before_it"),
        ("a stop timed from its first try", within(source, "fn send_with_room_at(", "let asked = clock();", "let asked = deadline - SEND_ROOM_TICKS;"), beat, "a_stopped_is_an_answer_only_to_a_stop_that_was_delivered_before_it"),
        ("a stop nobody sent answered", within(source, "fn send_stop(", "send_with_room_at(binding.channel, &frame[..len], 0);", "send_with_room_at(binding.channel, &frame[..len], 0).or(Some(0));"), beat, "a_stopped_is_an_answer_only_to_a_stop_that_was_delivered_before_it"),
        ("a shutdown judged by the longer bound", within(source, "fn settle_shutdown_node(", "node.stop_deadline.min(deadline)", "node.stop_deadline"), beat, "a_shutdown_inherits_when_the_stop_was_sent"),
        # --- one outcome each, and the end after it
        ("a second answer admitted", within(source, drain, "let answers = node.record.state == BindingState::Binding && !node.exchange.settled;", "let answers = node.record.state == BindingState::Binding;"), beat, "a_bind_answer_is_reported_with_when_it_came_and_when_it_was_read"),
        ("a settled bind still timed", within(source, "fn expire_window(", "!node.exchange.settled && driver_binding::handshake_expired", "driver_binding::handshake_expired"), beat, "an_answer_awaiting_reduction_is_not_timed_out"),
        ("a cut pass forgotten", within(source, "fn drain_channel(", "node.exchange.unfinished = !finished;", "let _ = finished;"), beat, "a_cut_pass_over_a_channel_nobody_waits_on_is_resumed_before_the_sleep"),
        ("a cut pass slept on", within(source, "fn pump(", "if nodes.iter().any(|node| node.exchange.unfinished) {", "if false {"), beat, "a_cut_pass_over_a_channel_nobody_waits_on_is_resumed_before_the_sleep"),
        ("a dead driver called slow", within(source, drain, "if node.exchange.exited {\n\t\t\t\t\tnode.push(BindingEvent::Exited { generation });", "expire_window(node, sampled);\n\t\t\t\tif node.exchange.exited {\n\t\t\t\t\tnode.push(BindingEvent::Exited { generation });"), beat, "an_exit_is_read_after_what_the_driver_said_last"),
        ("a seen exit lost by the teardown", within(source, "fn advance(", "if exit_unqueued {", "if false {"), beat, "an_exit_seen_before_its_teardown_is_the_teardowns_confirmation"),
        ("a teardown judged by when it is read", within(source, "fn resolve_teardown(", "if now >= deadline {", "if false {"), beat, "a_teardown_read_after_its_deadline_is_judged_by_what_is_there"),
        ("half a teardown called whole", within(source, "fn resolve_teardown(", "teardown.pending.state = settled_claim(teardown.pending.claim);", "teardown.pending.state = Some(driver_binding::CLAIM_FREE);"), beat, "a_teardown_read_after_its_deadline_is_judged_by_what_is_there"),
        ("an exit carried into the next binding", within(within(source, "fn install(&mut self", "self.exchange = Exchange::default();", ""), "fn advance(", "core::mem::take(&mut node.exchange)", "node.exchange"), beat, "an_exit_is_read_after_what_the_driver_said_last"),
        ("old heartbeat faults planned stop", within(source, "fn advance(", "node.record.state == BindingState::Stopping && !node.exchange.settled", "false"), beat, "old_heartbeat_cannot_expire_a_planned_stop"),
        ("old expiry faults replacement", within(within(source, "fn install(&mut self", "self.beat = Heartbeat::default();", ""), "fn expire_heartbeat(", "node.record.state == BindingState::Online && node.binding.is_some() && ", "").replace("BindingState::Binding => {\n\t\t\tif node.binding", "BindingState::Binding => {\n\t\t\texpire_heartbeat(node, evidence);\n\t\t\tif node.binding", 1), beat, "an_expiry_losing_to_exit_cannot_fault_the_replacement_handshake"),
        # --- what the watchdog and the drain already guaranteed
        ("provider stopped first", swapped(source, "\t\tstop_nodes_that_lost_a_dependency(nodes, catalogue);", ""), beat, "disable_orders_dependency_closure"),
        ("unbounded driver drain", within(source, drain, "for _ in 0..MAX_DRIVER_FRAMES_PER_PASS {", "loop {"), beat, "refilled_channel_returns_to_other_nodes"),
        ("refused expiry discarded", within(source, "fn expire_heartbeat(", "&& node.push(BindingEvent::Wedged { generation: node.id.generation })", "&& { node.push(BindingEvent::Wedged { generation: node.id.generation }); true }"), beat, "full_queue_preserves_watchdog_expiry"),
        ("pending expiry behind fresh traffic", within(within(source, drain, "expire_window(node, 0);", ""), drain, "expire_window(node, arrived);", ""), beat, "continuing_traffic_cannot_starve_pending_expiry"),
        ("reply ignores deadline", source, swapped(beat, "self.expire(arrived);", ""), "reply_admission_itself_establishes_durable_expiry"),
        ("decoder accepts stale generation", within(source, drain, "header.generation != generation", "false"), beat, "a_frame_from_another_generation_answers_nothing"),
        ("reply accepts wrong sequence", source, swapped(beat, "sequence != self.sequence || ", ""), "unrelated_frames_do_not_answer_the_outstanding_ping"),
        ("crossing receipt misses expiry admission", within(source, drain, "expire_window(node, arrived);", ""), beat, "direct_intake_prioritizes_new_expiry_before_traffic"),
    ]
    tests = TESTS.count("#[test]")
    with tempfile.TemporaryDirectory(prefix="driver-lifecycle-") as directory:
        root = Path(directory)
        (root / "src").mkdir()
        (root / "Cargo.toml").write_text('[package]\nname="driver-lifecycle"\nversion="0.1.0"\nedition="2024"\n[features]\ndevelopment=[]\n[dependencies]\ndriver-binding={path="' + str(ROOT / 'src/user/libs/driver/binding') + '"}\ndriver-protocol={path="' + str(ROOT / 'src/user/libs/driver/protocol') + '"}\nservice-logic={path="' + str(ROOT / 'src/user/services/logic') + '"}\n')
        (root / "src/tests.rs").write_text(TESTS)
        for name, variant, watchdog, test in variants:
            (root / "src/lib.rs").write_text(fixture(variant, watchdog))
            command = ["cargo", "test", "--offline", "--manifest-path", str(root / "Cargo.toml"), "--target-dir", str(root / "target"), "--lib"]
            if test:
                command.append(test)
            result = subprocess.run(command, capture_output=True, text=True, timeout=120)
            if test:
                if result.returncode != 101 or f"tests::{test} ... FAILED" not in result.stdout:
                    raise SystemExit(f"{name}: expected the named assertion failure:\n{result.stdout}\n{result.stderr}")
            elif result.returncode:
                raise SystemExit(f"{name}: {result.stdout}\n{result.stderr}")
            print(f"driver-lifecycle: {name} {'rejected' if test else f'passed ({tests} tests)'}", flush=True)


if __name__ == "__main__":
    main()
