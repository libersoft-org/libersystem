#!/usr/bin/env python3
"""Exercise production claim-error observation, ownership, settlement and retry admission."""
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
import os
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("progress", Path(__file__).with_name("check-device-manager-progress.py"))
progress = module_from_spec(spec)
spec.loader.exec_module(progress)
item = progress.item

FIXTURE = r'''
#![allow(dead_code, unused_variables, unused_unsafe)]
extern crate alloc;
use abi::*;
use driver_binding::{BindingId, BindingRecord as ActualBindingRecord, BindingState, BindingQueue, FailureCause, Heartbeat};
use std::{cell::RefCell, collections::VecDeque};
// HOW OFTEN AND HOW SOON is the program's own module, compiled whole.
mod restarts { RESTARTS }
#[path = "DEVICE_REPLY"] mod device_reply;
use restarts::{Further, Retries};
const TICKS_PER_SECOND:u64=100;
const CLAIM_RECHECK_TICKS:u64=10;
const MAX_NODES_IN_FLIGHT:usize=128;
fn say_line(parts:&[&[u8]]) { for part in parts { print(part); } }
fn driver_text(name:&[u8])->Vec<u8> {name.to_vec()}
const STATE_DRIVER_MISSING:u8=1;
#[derive(Default)] struct Runtime {
    snapshots:VecDeque<Option<DeviceClaimSnapshot>>, errno:i64, claims:usize,
    effects:Vec<(&'static str,u64)>, logs:Vec<u8>, granted:Option<driver_binding::Holdings>,
    transitions:Vec<(BindingState,BindingState,bool)>,
}
thread_local! { static RT:RefCell<Runtime> = RefCell::new(Runtime::default()); }
// Observe attempted transitions while retaining the real state machine and record methods.
struct BindingRecord(ActualBindingRecord);
impl BindingRecord {
    fn new()->Self {Self(ActualBindingRecord::new())}
    fn move_to(&mut self,next:BindingState,failure:Option<FailureCause>)->bool {
        let from=self.0.state;
        let accepted=self.0.move_to(next,failure);
        RT.with_borrow_mut(|rt|rt.transitions.push((from,next,accepted)));
        accepted
    }
}
impl std::ops::Deref for BindingRecord {
    type Target=ActualBindingRecord;
    fn deref(&self)->&Self::Target {&self.0}
}
impl std::ops::DerefMut for BindingRecord {
    fn deref_mut(&mut self)->&mut Self::Target {&mut self.0}
}
fn clock()->u64 { 10 }
fn print(bytes:&[u8]) { RT.with_borrow_mut(|rt|rt.logs.extend_from_slice(bytes)); }
fn print_driver_name(bytes:&[u8]) { print(bytes); }
fn signal(handle:u64,_:u64) { RT.with_borrow_mut(|rt|rt.effects.push(("kill",handle))); }
fn close(handle:u64) { RT.with_borrow_mut(|rt|rt.effects.push(("close",handle))); }
// Everything here is confirmed as it is released: nothing is left on a handle to be looked for.
fn poll_ready(_:u64)->bool { false }
fn settled_claim(_:u64)->Option<u32> { None }
fn device_release(handle:u64)->i64 { RT.with_borrow_mut(|rt|rt.effects.push(("release",handle))); CLAIM_STATE_FREE as i64 }
fn domain_kill(handle:u64) { RT.with_borrow_mut(|rt|rt.effects.push(("domain",handle))); }
fn device_claim_snapshot(_:u64,_:u64)->Option<DeviceClaimSnapshot> {
    RT.with_borrow_mut(|rt|rt.snapshots.pop_front().expect("unexpected extra snapshot"))
}
fn device_claim(_:u64,_:u64,_:&[u8])->Result<ClaimGrant,i64> { RT.with_borrow_mut(|rt| {
    rt.claims+=1;
    if rt.errno<0 { Err(rt.errno) } else { Ok(ClaimGrant { key:ClaimKey { device_index:0,_pad:0,generation:9 },memory:20,claim:21,entry:[0;ENTRY_NAME_LEN],policy:0,_pad:0 }) }
}) }
struct Offers;
impl Offers { fn new()->Self {Self} fn close_all(&mut self) {} }
struct Entry { name:&'static [u8], artifact:&'static [u8], bootstrap:bool }
static ENTRY:Entry=Entry { name:b"fixture", artifact:b"fixture", bootstrap:false };
const DRIVER_REGISTRY:[Entry;1]=[Entry { name:b"fixture", artifact:b"fixture", bootstrap:false }];
struct Incident { opened:bool,deadline:u64,teardown_reserve:u64 }
impl Incident { fn open(_:driver_binding::Chain)->Self { Self {opened:true,deadline:1000,teardown_reserve:100} }
    fn allows_backoff(&self,delay:u64)->bool {clock()+delay<self.deadline.saturating_sub(self.teardown_reserve)} }
#[derive(Clone,Copy)] struct Diagnostic;
fn capture(_:&Node,_:FailureCause)->Diagnostic { Diagnostic }
fn report_incident(_:&[u8],_:&Diagnostic) {}
struct Catalogue;
impl Catalogue { fn retire_binding(&mut self,_:BindingId) {} }
fn gate_on_requirements(_:&mut Node,_:&'static Entry,_:&Catalogue)->bool {true}
static IMAGE:[u8;1]=[0];
fn read_driver(_:u64,_:&[u8])->Option<(u64,u64,usize)> { Some((77,IMAGE.as_ptr() as u64,1)) }
fn unmap_object(handle:u64) { RT.with_borrow_mut(|rt|rt.effects.push(("unmap",handle))); }
mod proto { pub mod system {
    #[derive(PartialEq,Eq,Debug)] pub enum PolicyOutcome {Accepted,Quarantined,Busy,Refused,NotACandidate}
    pub enum PolicyVerb {Retry,Enable,Disable,Select}
} }
fn candidate_position(_:&Node,_:&[u8])->Option<usize> {None}
// What a node carries that the claim stage never reads: its firmware connections' needs, the sleep's question and
// answer, and the publishers a child binding is handed.
struct Need;
fn needs_of(_:&DeviceInfo)->Vec<Need> {Vec::new()}
#[derive(Clone,Copy,PartialEq,Eq)] enum SleepAsked {None}
#[derive(Clone,Copy)] struct SleepAnswer;
struct Publisher;
PRODUCTION_TYPES
impl Node { NODE_METHODS }
impl Attempt { fn new()->Self {Self {held:driver_binding::Holdings::new(),key:ClaimKey::default()}} BEGIN_TEARDOWN }
struct Syscalls;
PRODUCTION_FUNCTIONS
// Only the claim stage is under test: keep its actual pre-observation, admission, match and
// successful ownership statements. ELF parsing and later channel/spawn effects are outside it.
fn open_bind(node:&mut Node,info:&DeviceInfo,elf:&[u8],driver_name:&[u8],key_producer:u64,power:u64,console_input:u64,device_privilege:u64,_children:Option<(&mut Catalogue,&[Publisher])>)->BindStart {
    unsafe {
        let teardown_deadline=1000;
        let further=node.further(node.failures(clock()).saturating_add(1),clock());
        CLAIM_STAGE
        RT.with_borrow_mut(|rt|rt.granted=Some(txn.held));
        BindStart::Opened
    }
}
// This is the actual post-queue settlement branch from advance, including its Step result.
unsafe fn settle_node(node:&mut Node,catalogue:&mut Catalogue)->Step { unsafe {
    let driver_name=b"fixture";
    SETTLEMENT
    Step::Waiting
} }
fn snapshot(state:u32)->DeviceClaimSnapshot {
    let charged=u32::from(state==CLAIM_STATE_QUARANTINED);
    DeviceClaimSnapshot {
        state,_pad0:0,generation:if state==CLAIM_STATE_FREE {8} else {9},release_deadline:500,
        mmio_windows:charged,irq_vectors:2*charged,iommu_grants:3*charged,iommu_quarantined:charged,iommu_faults:0,
    }
}
'''

TESTS = r'''
fn setup(pre:Option<u32>,post:Option<u32>,errno:i64,prior:u32,manual:bool,count:usize)->Node {
    RT.with_borrow_mut(|rt|*rt=Runtime { snapshots:VecDeque::from([pre.map(snapshot),post.map(snapshot)]),errno,..Runtime::default() });
    let mut node=Node::new(0,&DeviceInfo::default(),vec![&ENTRY;count]);
    node.incident=Incident::open(driver_binding::Chain::BringUp);
    for _ in 0..prior {node.retries.streak.charge();}
    node.retry_once=manual;node.retry_pending=manual;
    node
}
fn start(node:&mut Node,standing:bool) {
    unsafe { if standing {start_candidate(node,1,None,0,0,0,1,&mut Catalogue,&[],&mut [0]);}
    else {let info=node.info;begin_bind(node,&info,&IMAGE,b"fixture",0,0,0,1,None);} }
}
#[test]
fn quarantine_after_refusal_is_terminal_across_callers_and_budgets() {
    for standing in [false,true] { for count in [1,3] { for (prior,manual) in [(0,false),(2,false),(0,true),(3,true)] {
        let mut node=setup(Some(CLAIM_STATE_FREE),Some(CLAIM_STATE_QUARANTINED),ERR_UNSUPPORTED,prior,manual,count);
        start(&mut node,standing);
        assert!(node.record.state==BindingState::Quarantined,"claim result must adopt kernel quarantine");
        assert!(node.record.failure==Some(FailureCause::TeardownUnconfirmed));
        assert_eq!((node.id.generation,node.record.generation),(9,9),"adopt actual attempted generation");
        assert_eq!(node.granted_resources,6);
        assert_eq!((node.spent(10),node.record.attempts),(prior,0),"refund only this unclaimed reservation");
        assert_eq!(node.retry_pending,manual);
        assert!(node.teardown.is_some(),"caller must defer candidate progression until settlement");
        assert!(matches!(unsafe {settle_node(&mut node,&mut Catalogue)},Step::Done),"quarantine must stop candidate progression");
        assert!(node.teardown.is_none());
        assert!(unsafe {resolve_teardown(&mut node,b"fixture",10)}.is_none());
        assert!(matches!(unsafe {settle_node(&mut node,&mut Catalogue)},Step::Waiting));
        assert_eq!(node.candidate,0);
        assert_eq!(decide_policy(&node,proto::system::PolicyVerb::Retry,"",false).outcome,proto::system::PolicyOutcome::Quarantined,"operator cannot retry quarantine");
        RT.with_borrow(|rt| {
            assert_eq!(rt.claims,1);
            assert!(rt.transitions.iter().all(|(from,_,_)|*from!=BindingState::Quarantined),"quarantine must not attempt another transition");
            assert!(rt.granted.is_none());
            assert!(rt.effects.iter().all(|(kind,handle)|standing && *handle==77 && (*kind=="unmap" || *kind=="close")),"no phantom ownership effects");
        });
    } } }
}
#[test]
fn preexisting_quarantine_and_non_unsupported_error_adopt_the_same_snapshot() {
    for (pre,errno,claims) in [(CLAIM_STATE_QUARANTINED,ERR_UNSUPPORTED,0),(CLAIM_STATE_FREE,ERR_RESOURCE_EXHAUSTED,1),(CLAIM_STATE_FREE,ERR_ACCESS_DENIED,1)] {
        let mut node=setup(Some(pre),Some(CLAIM_STATE_QUARANTINED),errno,2,false,1);
        start(&mut node,false);
        assert!(matches!(unsafe {settle_node(&mut node,&mut Catalogue)},Step::Done));
        assert!(node.record.state==BindingState::Quarantined);
        assert_eq!((node.spent(10),node.id.generation,node.record.generation),(2,9,9));
        RT.with_borrow(|rt|assert_eq!(rt.claims,claims));
    }
}
#[test]
fn ordinary_refusals_stay_distinct_and_do_not_invent_quarantine() {
    for post in [None,Some(CLAIM_STATE_FREE),Some(CLAIM_STATE_CLAIMED)] {
        for (errno,cause) in [(ERR_UNSUPPORTED,FailureCause::ClaimRefused),(ERR_ALREADY_CLAIMED,FailureCause::ClaimRefused),(ERR_ACCESS_DENIED,FailureCause::IommuRequired)] {
            let mut node=setup(Some(CLAIM_STATE_FREE),post,errno,1,false,1);start(&mut node,false);
            assert!(matches!(unsafe {settle_node(&mut node,&mut Catalogue)},Step::NextCandidate));
            assert!(node.record.state==BindingState::Failed && node.record.failure==Some(cause));
            assert_eq!(node.spent(10),1);
        }
    }
}
#[test]
fn releasing_claim_is_parked_and_a_successful_grant_is_owned() {
    let mut node=setup(Some(CLAIM_STATE_RELEASING),None,ERR_UNSUPPORTED,1,false,2);start(&mut node,true);
    assert!(node.record.state==BindingState::Backoff && node.waiting_for_claim);
    assert!(node.teardown.is_none());assert_eq!(node.candidate,0);assert_eq!(node.spent(10),1);
    RT.with_borrow(|rt|assert_eq!(rt.claims,0));
    let mut node=setup(None,None,0,1,false,1);start(&mut node,false);
    assert!(node.record.state==BindingState::Binding && node.teardown.is_none());
    assert_eq!((node.spent(10),node.record.attempts,node.record.generation),(2,1,9));
    RT.with_borrow(|rt| {let held=rt.granted.as_ref().unwrap();assert_eq!(held.claim,21);assert_eq!(held.resources(),&[(driver_protocol::ResourceKind::Device as u16,20)]);assert_eq!(rt.snapshots.len(),1);});
}
// A DEVICE A SLEEP TOOK, with every attempt of its policy spent: the claim is what uses the sleep's one bind up, and
// nothing before it does.
fn lost(pre:Option<u32>,errno:i64)->Node {
    let mut node=setup(pre,Some(CLAIM_STATE_FREE),errno,3,false,1);
    node.retries.lost_at=Some(5);
    node
}
#[test]
fn a_sleeps_rebind_is_admitted_beside_the_count_and_used_up_by_the_claim() {
    let mut node=lost(None,0);
    assert!(node.further(1,10)!=Further::No,"the grant is there until it is claimed");
    start(&mut node,false);
    assert!(node.record.state==BindingState::Binding);
    assert_eq!((node.spent(10),node.record.attempts),(3,1),"a sleep's bind is charged to nobody");
    assert!(node.retries.lost_at.is_none() && node.allowance(10).is_none(),"there is one of it");
    assert!(node.further(1,10)==Further::No,"what follows its failure is what the policy has left");
}
#[test]
fn a_rebind_that_claimed_nothing_keeps_the_grant_and_the_count() {
    // Somebody else is still giving the device back: nothing is claimed, and the grant waits with the node.
    let mut node=lost(Some(CLAIM_STATE_RELEASING),0);start(&mut node,true);
    assert!(node.record.state==BindingState::Backoff && node.waiting_for_claim);
    assert!(node.retries.lost_at==Some(5),"a parked bind keeps the grant");
    assert_eq!((node.spent(10),node.record.attempts),(3,0));
    // And a claim that was refused gives back nothing it did not take.
    let mut node=lost(Some(CLAIM_STATE_FREE),ERR_UNSUPPORTED);start(&mut node,false);
    assert_eq!((node.spent(10),node.record.attempts),(3,0),"a refused claim of a sleep's bind gives back no charge");
    assert!(node.retries.lost_at==Some(5));
    RT.with_borrow(|rt|assert_eq!(rt.claims,1));
}
#[test]
fn after_a_free_rebind_the_next_retry_is_charged() {
    let mut node=setup(None,None,0,0,false,1);node.retries.lost_at=Some(5);
    start(&mut node,false);
    assert_eq!((node.spent(10),node.record.attempts),(0,1));
    // What ran it failed, and the bind that follows is the policy's.
    assert!(node.record.move_to(BindingState::Stopping,Some(FailureCause::DriverExited)) && node.record.move_to(BindingState::Backoff,Some(FailureCause::DriverExited)));
    RT.with_borrow_mut(|rt|rt.snapshots=VecDeque::from([None]));
    start(&mut node,false);
    assert_eq!((node.spent(10),node.record.attempts),(1,2),"the retry after a sleep's bind is charged");
}
#[test]
fn a_bind_the_chain_has_no_time_for_is_carried_and_not_charged() {
    for grant in [None,Some(5)] {
        let mut node=setup(None,None,0,1,false,1);node.retries.lost_at=grant;node.incident.deadline=105;
        start(&mut node,false);
        assert!(node.record.state==BindingState::Backoff && node.retries.carried && !node.incident.opened,"no time is not no attempt");
        assert_eq!((node.spent(10),node.record.attempts),(1,0));
        assert!(node.retries.lost_at==grant && node.retry_due()!=0 && node.retry_due_in_this_pass()==0);
        RT.with_borrow(|rt|assert_eq!(rt.claims,0));
    }
}
'''


def fixture(source, support=FIXTURE, tests=TESTS, more_functions=(), more_methods=()):
    source, module = progress.split_source(source)
    types = ['struct Node {', 'struct Binding {', 'struct Attempt {', 'struct Teardown {', 'enum ClaimReadiness {', 'enum BindStart {', 'enum Step {', 'struct PolicyDecision {', 'enum PolicySlot {']
    # THE ANCHORS LOST THEIR `unsafe` WITH THE SOURCE (P02M0178 removed propagated unsafe from the
    # runtime wrappers), and the two guards below lost a tab with the block that wrapped them. What
    # each names is unchanged. `start_candidate` is still unsafe and still spelled that way.
    # `resolve_teardown` SAYS HOW MUCH OF ITS CHAIN'S WINDOW IS LEFT when it restarts a driver, in the program's own
    # `decimal` - taken with it, so the line the fixture prints is the one the program prints.
    functions = ['impl driver_binding::Closes for Syscalls', 'fn give_up_retryable(', 'fn give_up_with_budget(', 'fn resolve_teardown(', 'fn decimal(', 'fn observe_claim(', 'fn observe_claim_snapshot(', 'fn bind_start_of(', 'fn begin_bind(', 'fn spend_candidate(', 'fn retry_or_quarantine(', 'unsafe fn start_candidate(', 'fn decide_policy(', *more_functions]
    methods = ['fn new(index: u64, info:', 'fn keep_incident(', 'fn protected(', 'fn driver_name(', 'fn entry(&self)', *more_methods]
    begin = source.index('let mut txn = Attempt::new();', source.index('fn open_bind('))
    end = source.index('let (dm_side, driver_side):', begin)
    advance = item(source, 'fn advance(')
    settlement = item(advance, 'if node.teardown.is_some() {')
    # What a binding was asked, which every node carries: its derives stand outside the braces `item` cuts at.
    exchange = '#[derive(Clone, Copy, Default)]\n' + item(source, 'struct Exchange {') + '\n'
    return ((support + tests).replace('RESTARTS', module).replace('DEVICE_REPLY"', str(ROOT / 'src/user/services/core/src/device_reply.rs') + '"').replace('PRODUCTION_TYPES', exchange + '\n'.join(item(source, name) for name in types))
            .replace('NODE_METHODS', '\n'.join(item(source, name) for name in dict.fromkeys(methods)))
            .replace('BEGIN_TEARDOWN', item(source, 'fn begin_teardown(&mut self'))
            .replace('PRODUCTION_FUNCTIONS', '\n'.join(item(source, name) for name in dict.fromkeys(functions)))
            .replace('CLAIM_STAGE', source[begin:end])
            .replace('SETTLEMENT', settlement))


def main():
    source = progress.production()
    variants = [('production', source, None)]
    old = 'Some(snapshot) if snapshot.state == CLAIM_STATE_QUARANTINED => {'
    assert source.count(old) == 1
    variants.append(('unobserved claim refusal', source.replace(old, 'Some(snapshot) if false => {', 1), 'claim result must adopt kernel quarantine'))
    guard = '\tif node.record.state == BindingState::Quarantined {\n\t\treturn Some(BindingState::Quarantined);\n\t}'
    assert source.count(guard) == 1
    # Remove the actual production fix: the real state machine refuses the demotion,
    # but the attempted invalid transition still violates terminal settlement.
    variants.append(('empty ledger attempts quarantine demotion', source.replace(guard, '', 1), 'quarantine must not attempt another transition'))
    generation = '\t\t\tnode.record.generation = snapshot.generation;\n\t\t\tnode.id = node.id.rebound(snapshot.generation);'
    assert source.count(generation) == 1
    variants.append(('lost attempted generation', source.replace(generation, '', 1), 'adopt actual attempted generation'))
    charge = '\t\tif admitted == Admission::Automatic {\n\t\t\tself.retries.streak.charge();\n\t\t}'
    assert source.count(charge) == 1
    variants.append(("a sleep's rebind is charged", source.replace(charge, '\t\tself.retries.streak.charge();', 1), "a sleep's bind is charged to nobody"))
    refund = '\t\tif admitted == Admission::Automatic {\n\t\t\tself.retries.streak.refund();\n\t\t}'
    assert source.count(refund) == 1
    variants.append(("a refused claim of a sleep's rebind refunds a charge nobody made", source.replace(refund, '\t\tself.retries.streak.refund();', 1), "a refused claim of a sleep's bind gives back no charge"))
    variants.append(('a refused claim is not refunded', source.replace(refund, '', 1), 'refund only this unclaimed reservation'))
    used = '\t\tself.retries.lost_at = None;\n\t\tself.record.attempts'
    assert source.count(used) == 1
    variants.append(("a sleep's rebind is not used up by its claim", source.replace(used, '\t\tself.record.attempts', 1), 'there is one of it'))
    timed = '\t\tif node.allowance(clock()).is_some() {\n\t\t\tnode.record.move_to(BindingState::Backoff, None);'
    assert source.count(timed) == 1
    variants.append(('a chain without the time ends the device', source.replace(timed, '\t\tif false {\n\t\t\tnode.record.move_to(BindingState::Backoff, None);', 1), 'no time is not no attempt'))
    run('device-claim-result', [(label, fixture(variant), assertion) for label, variant, assertion in variants])


def run(name, variants, crates=()):
    """Each variant's tests: the production one passes, and every other fails at the assertion it names. `crates` are what
    its fixture needs beside the three every one does."""
    with tempfile.TemporaryDirectory(prefix=f'liber-{name}-') as directory:
        path = Path(directory)
        (path / 'src').mkdir()
        manifest = f'[package]\nname="{name}"\nversion="0.0.0"\nedition="2024"\n[features]\ndevelopment=[]\n[dependencies]\n'
        for crate, location in [('driver-binding','src/user/libs/driver/binding'),('driver-protocol','src/user/libs/driver/protocol'),('service-logic','src/user/services/logic'),('abi','src/abi'),*crates]:
            manifest += f'{crate}={{path="{ROOT / location}"}}\n'
        (path / 'Cargo.toml').write_text(manifest)
        env = {**os.environ, 'CARGO_TARGET_DIR': str(path / 'target')}
        for label, body, assertion in variants:
            (path / 'src/lib.rs').write_text(body)
            result = subprocess.run(['cargo','test','--offline','--quiet','--manifest-path',str(path/'Cargo.toml')],env=env,text=True,stdout=subprocess.PIPE,stderr=subprocess.STDOUT)
            if assertion is None:
                if result.returncode != 0: raise SystemExit(result.stdout)
            elif result.returncode == 0 or assertion not in result.stdout or 'panicked at' not in result.stdout:
                raise SystemExit(f'{label}: expected named assertion, not build failure\n{result.stdout}')
            print(f'{name}: {label} {"passed" if assertion is None else "rejected"}')


if __name__ == '__main__':
    main()
