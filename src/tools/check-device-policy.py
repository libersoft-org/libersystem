#!/usr/bin/env python3
"""Exercise the production operator policy on the host: which device refuses it, what is stored about a device before
its first bind and after its last one, how an edit and an arrival use the owner's one connection, and what the summary
counts. `device_manager/policy.rs` is compiled whole, against the real queue and the interfaces' own dispatchers."""
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("claim_result", Path(__file__).with_name("check-device-claim-result.py"))
claim = module_from_spec(spec)
spec.loader.exec_module(claim)
item = claim.item

MANAGER = ROOT / "src/user/services/core/src/device_manager.rs"
POLICY = ROOT / "src/user/services/core/src/device_manager/policy.rs"
PROTOCOLS = ROOT / "src/user/libs/protocol"

# The crates the conversation is held in, as the program itself builds them.
CRATES = [
    ("wire", "src/wire"),
    ("base-proto", "src/user/libs/protocol/base-proto"),
    ("device-proto", "src/user/libs/protocol/device-proto"),
    ("storage-proto", "src/user/libs/protocol/storage-proto"),
    ("config-proto", "src/user/libs/protocol/config-proto"),
]

# What the policy path needs beside the claim stage's support: channels with two ends, a volume with one file on it, a
# ConfigService that answers when it is let, and a bus the second phase can walk.
SUPPORT = r'''
use proto::system::{OpenOpts,volume};
use service_logic::catalogue_scope::Scope;
type Pair=(String,String);
const TICKS_PER_SECOND:u64=100;
const CONNECT_OP:u16=0xfffe;
const HEARTBEAT_OP:u16=0xffff;
#[derive(Default)] struct End { arrives:VecDeque<Vec<u8>>, sent:VecDeque<Vec<u8>>, closed:bool, full:bool }
#[derive(Default)] struct Disk { tree:Option<Vec<u8>>, error:Option<proto::system::Error>, unmappable:bool, opened:Vec<(u64,String,u64)> }
thread_local! {
    static NOW:std::cell::Cell<u64> = const {std::cell::Cell::new(10)};
    static ENDS:RefCell<std::collections::BTreeMap<u64,End>> = const {RefCell::new(std::collections::BTreeMap::new())};
    static DISK_FILE:RefCell<Disk> = RefCell::new(Disk::default());
    static CONFIG:RefCell<Vec<Pair>> = const {RefCell::new(Vec::new())};
    static REFUSES:std::cell::Cell<Option<proto::system::Error>> = const {std::cell::Cell::new(None)};
    static BUS:RefCell<Vec<(DeviceInfo,Vec<&'static Entry>)>> = const {RefCell::new(Vec::new())};
}
enum SendOutcome {Delivered,Failed,Stalled}
enum Polled {Message {len:usize,handle:u64},Empty,Closed}
enum PolledCaps {Message {len:usize,handles:wire::Handles},Empty,Closed}
fn end<T>(channel:u64,with:impl FnOnce(&mut End)->T)->T {ENDS.with_borrow_mut(|ends|with(ends.entry(channel).or_default()))}
fn try_send_outcome(channel:u64,bytes:&[u8],_:u64)->SendOutcome {end(channel,|end|if end.closed {SendOutcome::Failed} else if end.full {SendOutcome::Stalled} else {end.sent.push_back(bytes.to_vec());SendOutcome::Delivered})}
fn try_recv(channel:u64,buf:&mut [u8])->Polled {end(channel,|end|match end.arrives.pop_front() {Some(bytes)=>{buf[..bytes.len()].copy_from_slice(&bytes);Polled::Message {len:bytes.len(),handle:0}},None if end.closed=>Polled::Closed,None=>Polled::Empty})}
fn try_recv_caps(channel:u64,buf:&mut [u8])->PolledCaps {match try_recv(channel,buf) {Polled::Message {len,..}=>PolledCaps::Message {len,handles:wire::Handles::new()},Polled::Empty=>PolledCaps::Empty,Polled::Closed=>PolledCaps::Closed}}
fn machine_scale()->u64 {1}
struct ChannelTransport { chan:u64 }
const TREE_OBJECT:u64=60;
unsafe fn map_object(handle:u64)->Option<u64> {assert_eq!(handle,TREE_OBJECT);DISK_FILE.with_borrow(|disk|if disk.unmappable {None} else {disk.tree.as_ref().map(|tree|tree.as_ptr() as u64)})}
fn stored(key:&str)->Option<String> { CONFIG.with_borrow(|config|config.iter().find(|(held,_)|held==key).map(|(_,value)|value.clone())) }
fn store(key:&str,value:&str) { CONFIG.with_borrow_mut(|config| {config.retain(|(held,_)|held!=key);config.push((key.into(),value.into()));}); }
static OTHER:Entry=Entry { name:b"other", artifact:b"other", bootstrap:false };
static DISK:Entry=Entry { name:b"disk", artifact:b"disk", bootstrap:true };
const DRIVER_REGISTRY:[&Entry;3]=[&ENTRY,&OTHER,&DISK];
fn effect(kind:&'static str,value:u64) { RT.with_borrow_mut(|rt|rt.effects.push((kind,value))); }
fn publishers_for(_:&[Node],_:&Node)->Vec<Publisher> {Vec::new()}
fn stop_nodes_that_lost_a_dependency(_:&mut [Node],_:&mut Catalogue)->usize {0}
fn settle_dependencies(_:&mut [Node],_:&mut Catalogue)->usize {0}
fn send_with_room_at(channel:u64,_:&[u8],_:u64)->Option<u64> {effect("stop",channel);Some(clock())}
static TRUSTED_KEY_PRODUCER:std::sync::atomic::AtomicU64=std::sync::atomic::AtomicU64::new(0);
static TRUSTED_KEY_CONSUMER:std::sync::atomic::AtomicU64=std::sync::atomic::AtomicU64::new(0);
static ACPI_REPORT:std::sync::atomic::AtomicU64=std::sync::atomic::AtomicU64::new(0);
const MAX_NODES_IN_FLIGHT:usize=8;
fn channel()->Option<(u64,u64)> {Some((901,902))}
fn channel_pair_for_catalogue(_:&mut CatalogueClients,_:Scope)->Option<u64> {None}
fn device_count()->u64 {BUS.with_borrow(|bus|bus.len() as u64)}
fn device_info(at:u64,info:&mut DeviceInfo)->bool {BUS.with_borrow(|bus|bus.get(at as usize).map(|(held,_)|*info=*held).is_some())}
fn registry_candidates(info:&DeviceInfo)->Vec<&'static Entry> {BUS.with_borrow(|bus|bus.iter().find(|(held,_)|(held.bus,held.dev,held.func)==(info.bus,info.dev,info.func)).unwrap().1.clone())}
// Nothing in the second phase is in flight here: the devices under test were bound before it.
fn pump(_:&mut [Node],_:usize,_:&mut Catalogue,_:&mut [u8])->bool {false}
fn advance(_:&mut Node,_:&[u8],_:&mut Catalogue)->Step {Step::Waiting}
fn route_offers(_:&mut Node,_:&[u8]) {}
fn report_catalogue(_:&Catalogue,_:&[u8]) {}
'''

# The interfaces under their production paths, with the volume's client answered by the file above.
PROTO = r'''
mod proto { pub mod system {
    pub use base_proto::generated::liber::base::v1::*;
    pub use device_proto::generated::liber::device::v1::*;
    pub use storage_proto::generated::liber::storage::v1::OpenOpts;
    pub mod volume {
        use super::Error;
        pub struct Opened { pub file:u64, pub size:u64 }
        pub struct Client {channel:u64,deadline:u64}
        impl Client {
            pub fn with_deadline(transport:crate::ChannelTransport,deadline:u64)->Self {Self {channel:transport.chan,deadline}}
            pub fn open(&mut self,opts:&super::OpenOpts)->Option<Result<Opened,Error>> {crate::DISK_FILE.with_borrow_mut(|disk| {
                assert!(!opts.write && !opts.create,"the boot's read of the stored tree asks for nothing more");
                disk.opened.push((self.channel,opts.path.clone(),self.deadline));
                if let Some(error)=disk.error {return if error==Error::Again {None} else {Some(Err(error))};}
                Some(match &disk.tree {Some(tree)=>Ok(Opened {file:crate::TREE_OBJECT,size:tree.len() as u64}),None=>Err(Error::NotFound)})
            })}
        }
    }
} }
'''

TESTS = r'''
use driver_binding::{Chain,SystemRoot};
#[allow(unused_imports)]
use driver_binding::StopIntent;
use proto::system::{Error,PolicyOutcome,PolicyVerb};
use wire::{Sink,SliceWriter};
const OWNER:u64=70;
const NEXT_OWNER:u64=71;
const OPERATOR:u64=80;
const DIRECTORY:u64=90;
const EVENTS:u64=95;
// ---- the machine under test: a bus, a stored tree, and the manager's state between passes
struct World { nodes:Vec<Node>, catalogue:Catalogue, policy:StoredPolicy, clients:CatalogueClients, root:SystemRoot, recovery:Recovery, asked:u32 }
fn reset() { RT.with_borrow_mut(|rt|*rt=Runtime::default());CONFIG.with_borrow_mut(Vec::clear);BUS.with_borrow_mut(Vec::clear);ENDS.with_borrow_mut(std::collections::BTreeMap::clear);DISK_FILE.set(Disk::default());REFUSES.set(None);NOW.set(10); }
fn at(dev:u8)->DeviceInfo { DeviceInfo {bus:0,dev,func:0,on_bus:1,vendor:0x1af4,product:dev as u16,..DeviceInfo::default()} }
fn put(devices:&[(u8,&[&'static Entry])]) {BUS.with_borrow_mut(|bus|*bus=devices.iter().map(|(dev,candidates)|(at(*dev),candidates.to_vec())).collect());}
fn node(index:u64,dev:u8,state:BindingState,candidates:Vec<&'static Entry>)->Node {
    let mut node=Node::new(index,&at(dev),candidates);
    node.incident=Incident::open(Chain::BringUp);
    if state!=BindingState::Unbound {assert!(node.record.move_to(BindingState::Binding,None));}
    match state {
        BindingState::Unbound|BindingState::Binding=>{}
        BindingState::Online=>{assert!(node.record.move_to(BindingState::Online,None));node.binding=Some(Binding {domain:0,process:100+index,channel:200+index,claim:300+index,key:ClaimKey::default()});}
        BindingState::Failed=>{assert!(node.record.move_to(BindingState::Failed,Some(FailureCause::DriverExited)));}
        _=>panic!("no fixture for that state"),
    }
    node
}
// The stored tree as the service writes it.
fn write_tree() {let tree=CONFIG.with_borrow(|config|service_logic::config_tree::encode(config.iter().map(|(key,value)|(key.as_str(),value.as_str()))));DISK_FILE.with_borrow_mut(|disk|disk.tree=Some(tree));}
fn machine(nodes:Vec<Node>,root:SystemRoot)->World {
    World {nodes,catalogue:Catalogue,policy:StoredPolicy::new(),clients:CatalogueClients::new(),root,recovery:Recovery {storage:1,key_producer:0,package_bytes:0,package_len:0,state:Vec::new(),rules:Rules::new()},asked:0}
}
struct Tree;
impl config_proto::generated::liber::config::v1::config::Service for Tree {
    fn get(&mut self,key:String)->Result<String,Error> {if let Some(error)=REFUSES.get() {return Err(error);}stored(&key).ok_or(Error::NotFound)}
    fn list(&mut self)->Result<Vec<config_proto::generated::liber::config::v1::ConfigEntry>,Error> {Ok(CONFIG.with_borrow(|config|config.iter().map(|(key,value)|config_proto::generated::liber::config::v1::ConfigEntry {key:key.clone(),value:value.clone()}).collect()))}
    fn set(&mut self,entry:config_proto::generated::liber::config::v1::ConfigEntry)->Result<(),Error> {if let Some(error)=REFUSES.get() {return Err(error);}store(&entry.key,&entry.value);Ok(())}
    fn remove(&mut self,key:String)->Result<(),Error> {if let Some(error)=REFUSES.get() {return Err(error);}CONFIG.with_borrow_mut(|config|config.retain(|(held,_)|*held!=key));Ok(())}
    fn seal(&mut self)->Result<(),Error> {Ok(())}
}
// The answers to every request on `channel`, in its order and without delivering them.
fn answers(channel:u64)->Vec<Vec<u8>> {
    let requests:Vec<Vec<u8>>=end(channel,|end|end.sent.drain(..).collect());
    requests.iter().map(|request| {
        let (mut reply,mut taken,mut given)=(vec![0;4096],wire::Handles::new(),wire::Handles::new());
        let len=config_proto::generated::liber::config::v1::config::dispatch(&mut Tree,request,&mut taken,&mut reply,&mut given).expect("the owner's request is one the interface reads");
        reply.truncate(len);reply
    }).collect()
}
fn deliver(channel:u64,replies:Vec<Vec<u8>>) {end(channel,|end|end.arrives.extend(replies));}
impl World {
    // THE ORDER THE `DRIVERS` MESSAGE IS HANDLED IN.
    fn phase_two(&mut self) {
        self.policy.hold_directory(DIRECTORY);
        self.bus_events();
        self.policy.read();
        self.policy.decide_bound(&mut self.nodes,&mut self.catalogue,self.root);
        self.launch();
        for index in self.policy.take_faults() {begin_quarantine(index,&mut self.nodes);}
        for index in self.policy.take_arrivals() {unsafe {admit_arrival(index,&mut self.nodes,&mut self.catalogue,0,0,1,&mut self.recovery,&mut self.policy);}}
    }
    fn launch(&mut self) {let mut keys=0;launch_volume_drivers(1,None,&mut self.catalogue,&mut self.nodes,0,0,1,&mut [0;64],&mut keys,&mut self.recovery,&mut self.policy);}
    fn bus_events(&mut self) {unsafe {serve_bus_events(EVENTS,&mut self.nodes,&mut self.catalogue,0,0,1,&mut self.recovery,&mut self.policy,&mut [0;64]);}}
    fn event(&mut self,kind:u8,index:u64) {let mut message=vec![kind];message.extend(index.to_le_bytes());end(EVENTS,|end|end.arrives.push_back(message));self.bus_events();}
    fn take_owner(&mut self,channel:u64) {self.policy.take_owner(channel,&mut self.nodes,&mut self.catalogue,self.root,&mut self.clients);}
    // One pass of the standing loop: the store, then the starts it asked for.
    fn pass(&mut self) {
        self.policy.drive(&mut self.nodes,&mut self.catalogue,self.root,&mut self.clients);
        for at in 0..self.nodes.len() {if self.nodes[at].restart_requested && self.nodes[at].binding.is_none() && self.nodes[at].teardown.is_none() {self.nodes[at].restart_requested=false;self.start(at);}}
    }
    fn start(&mut self,at:usize) {unsafe {start_candidate_at(&mut self.nodes,at,1,None,0,0,0,1,&mut self.catalogue,&mut [0;8]);}}
    // Passes and answers until the owner is asked nothing more.
    fn settle(&mut self,channel:u64) {loop {self.pass();let replies=answers(channel);if replies.is_empty() {return;}deliver(channel,replies);}}
    fn send(&mut self,write:impl FnOnce(&mut SliceWriter)->Option<()>,op:u16)->u32 {
        self.asked+=1;
        let mut bytes=[0;256];
        let mut out=SliceWriter::new(&mut bytes);
        out.u16(op).and_then(|()|out.u32(self.asked)).and_then(|()|write(&mut out)).unwrap();
        let len=out.finish().unwrap();
        end(OPERATOR,|end|end.arrives.push_back(bytes[..len].to_vec()));
        assert!(serve_policy_once(OPERATOR,true,&mut self.clients,&self.nodes,&mut self.policy,&mut [0;512]));
        self.asked
    }
    fn ask(&mut self,index:u32,verb:PolicyVerb,artifact:&str)->u32 {self.send(|out|{out.u32(index)?;verb.write(out)?;out.bytes_lp(artifact.as_bytes())},proto::system::device_policy_admin::OP_APPLY)}
    // An operator's verb, carried to its answer.
    fn apply(&mut self,index:u32,verb:PolicyVerb,artifact:&str)->Result<PolicyOutcome,Error> {let asked=self.ask(index,verb,artifact);self.settle(OWNER);outcome(asked)}
    fn at(&self,dev:u8)->&Node {self.nodes.iter().find(|node|node.id.dev==dev).unwrap()}
    fn at_mut(&mut self,dev:u8)->&mut Node {self.nodes.iter_mut().find(|node|node.id.dev==dev).unwrap()}
}
fn answer(asked:u32)->(bool,Vec<u8>) {let bytes=end(OPERATOR,|end|end.sent.pop_front()).expect("the operator was not answered");assert_eq!(bytes[..4],asked.to_le_bytes(),"an answer carries the correlation it was asked with");(bytes[4]==1,bytes[5..].to_vec())}
fn outcome(asked:u32)->Result<PolicyOutcome,Error> {let (ok,bytes)=answer(asked);let mut reader=wire::Reader::new(&bytes);if ok {Ok(PolicyOutcome::read(&mut reader).unwrap())} else {Err(Error::read(&mut reader).unwrap())}}
fn unanswered()->bool {end(OPERATOR,|end|end.sent.is_empty())}
// The candidate a claim was made for.
fn tried(node:&Node)->Option<usize> {(node.record.state==BindingState::Binding).then_some(node.candidate)}
fn claims()->usize {RT.with_borrow(|rt|rt.claims)}
fn did(kind:&str)->bool {RT.with_borrow(|rt|rt.effects.iter().any(|(held,_)|*held==kind))}
fn closed(handle:u64)->usize {RT.with_borrow(|rt|rt.effects.iter().filter(|(kind,held)|*kind=="close" && *held==handle).count())}
fn said()->String {RT.with_borrow_mut(|rt|String::from_utf8(core::mem::take(&mut rt.logs)).unwrap())}
fn free_claims(count:usize) {RT.with_borrow_mut(|rt|rt.snapshots=VecDeque::from(vec![Some(snapshot(CLAIM_STATE_FREE));count]));}
// The device's root, as the supervisor's message resolves it against the hand-off.
fn on(dev:u8)->SystemRoot {SystemRoot::Disk(BindingId::new(0,dev,0,1))}
const VERBS:[(PolicyVerb,&str);4]=[(PolicyVerb::Disable,""),(PolicyVerb::Enable,""),(PolicyVerb::Select,"disk"),(PolicyVerb::Retry,"")];

// ---- which device refuses policy

#[test]
fn only_the_device_that_holds_the_volume_refuses_policy() {
    // Two devices of one bootstrap driver, and one whose driver loads from the volume.
    let bus=||vec![node(0,4,BindingState::Online,vec![&DISK]),node(1,5,BindingState::Failed,vec![&DISK]),node(2,6,BindingState::Failed,vec![&ENTRY])];
    for (verb,artifact) in VERBS {
        for (root,protected) in [(on(4),[true,false,false]),(on(5),[false,true,false]),(SystemRoot::Unknown,[true,true,false]),(SystemRoot::Memory,[false,false,false])] {
            for index in 0..3usize {
                reset();
                let mut world=machine(bus(),root);
                world.take_owner(OWNER);
                // A rebind since the hand-off, which mints another generation of the same device.
                world.nodes[index].id=world.nodes[index].id.rebound(40);
                let (state,cursor)=(world.nodes[index].record.state,world.nodes[index].candidate);
                let artifact=if index==2 && verb==PolicyVerb::Select {"fixture"} else {artifact};
                let asked=world.ask(index as u32,verb,artifact);
                loop {world.policy.drive(&mut world.nodes,&mut world.catalogue,root,&mut world.clients);let replies=answers(OWNER);if replies.is_empty() {break;}deliver(OWNER,replies);}
                let (got,node)=(outcome(asked).unwrap(),&world.nodes[index]);
                if protected[index] {
                    assert_eq!(got,PolicyOutcome::Refused,"the device that holds or may hold the volume refuses every verb");
                    assert!(node.record.state==state && node.candidate==cursor && !node.disabled_by_policy && !node.restart_requested && !node.selection_pending);
                    assert!(!did("stop") && CONFIG.with_borrow(Vec::is_empty),"a refused verb writes nothing and stops nothing");
                    continue;
                }
                // EVERY OTHER DEVICE FOLLOWS THE ORDINARY RULES, its own state included.
                let expected=if verb==PolicyVerb::Retry && state==BindingState::Online {PolicyOutcome::Busy} else {PolicyOutcome::Accepted};
                assert_eq!(got,expected,"a sibling of the system disk is an ordinary device");
                let key=format!("device.policy.0.{}.0",index+4);
                match verb {
                    PolicyVerb::Disable=>{assert!(node.disabled_by_policy);assert_eq!(did("stop"),state==BindingState::Online);assert_eq!(stored(&key).as_deref(),Some("disabled"));}
                    PolicyVerb::Select=>assert!(node.selection_pending && stored(&(key+".select")).is_some()),
                    PolicyVerb::Retry=>assert_eq!(node.restart_requested,state==BindingState::Failed),
                    PolicyVerb::Enable=>assert!(!node.disabled_by_policy),
                }
            }
        }
    }
    // The ordinary refusals are still the ordinary ones on a sibling.
    reset();
    let mut world=machine(bus(),on(4));
    world.take_owner(OWNER);
    assert_eq!(world.apply(1,PolicyVerb::Select,"other"),Ok(PolicyOutcome::NotACandidate));
    let sibling=&mut world.nodes[1].record;
    assert!(sibling.move_to(BindingState::Binding,None) && sibling.move_to(BindingState::Stopping,None) && sibling.move_to(BindingState::Quarantined,None));
    assert_eq!(world.apply(1,PolicyVerb::Retry,""),Ok(PolicyOutcome::Quarantined));
    assert_eq!(world.apply(9,PolicyVerb::Retry,""),Ok(PolicyOutcome::NoSuchDevice));
}
#[test]
fn stored_policy_is_ignored_on_the_device_that_holds_the_volume_and_kept() {
    for (root,applied) in [(on(4),[false,true]),(SystemRoot::Unknown,[false,false]),(SystemRoot::Memory,[true,true])] {
        reset();
        let mut world=machine(vec![node(0,4,BindingState::Online,vec![&DISK,&OTHER]),node(1,5,BindingState::Online,vec![&DISK,&OTHER])],root);
        put(&[(4,&[&DISK,&OTHER]),(5,&[&DISK,&OTHER])]);
        for dev in [4,5] {store(&format!("device.policy.0.{dev}.0"),"disabled");store(&format!("device.policy.0.{dev}.0.select"),"select=other");}
        write_tree();
        let before=CONFIG.with_borrow(Clone::clone);
        world.phase_two();
        for (held,applied) in world.nodes.iter().zip(applied) {
            assert_eq!((held.disabled_by_policy,held.preferred.is_some(),held.selection_pending),(applied,applied,applied),"stored policy must not reach the device that holds or may hold the volume");
            // A DISABLED DATA DISK IS TAKEN DOWN BY THE OPERATOR'S OWN PATH, and the other is left running.
            assert!(held.binding.is_some() && (held.record.state==BindingState::Stopping)==applied && (held.record.state==BindingState::Online)!=applied);
            assert_eq!(held.stop_intent==StopIntent::OperatorDisable,applied);
        }
        assert_eq!(RT.with_borrow(|rt|rt.effects.iter().filter(|(kind,_)|*kind=="stop").count()),applied.iter().filter(|applied|**applied).count());
        assert!(CONFIG.with_borrow(|config|*config==before),"an ignored record is kept");
        world.take_owner(OWNER);
        world.settle(OWNER);
        assert!(CONFIG.with_borrow(|config|*config==before),"taking a stored disable up writes nothing");
    }
}

// ---- the boot's read

#[test]
fn the_boot_reads_one_tree_once_and_gives_its_handles_back() {
    let disabled=|world:&World|world.at(6).disabled_by_policy;
    let boot=|prepare:&dyn Fn()| {
        reset();
        put(&[(6,&[&ENTRY]),(7,&[&ENTRY])]);
        store("device.policy.0.6.0","disabled");
        write_tree();
        prepare();
        free_claims(4);
        let mut world=machine(Vec::new(),on(4));
        world.phase_two();
        (world,said())
    };
    let (world,log)=boot(&||{});
    assert!(disabled(&world) && world.at(6).record.state==BindingState::Disabled && world.at(6).spent(clock())==0,"a stored disable must hold before the first bind");
    assert!(world.at(7).record.state==BindingState::Binding && claims()==1,"a device nothing is stored about is started");
    assert!(log.contains("fixture stays unbound - an operator disabled it and that is stored"),"{log}");
    assert!(!log.contains("stored device policy") && !log.contains("no device policy"),"a tree that was read whole is not worth a line: {log}");
    DISK_FILE.with_borrow(|disk|assert_eq!(disk.opened,[(DIRECTORY,"vol://system/fixture/config.tree".into(),10+500)]));
    assert_eq!((closed(DIRECTORY),closed(TREE_OBJECT)),(1,1),"the directory and the tree are given back");
    // NOTHING READABLE IS NOTHING STORED, said once and in the words of what happened.
    let unreadable="the stored device policy could not be read; every device is started as if nothing were stored";
    let cases:[(&dyn Fn(),&str,usize);5]=[
        (&||DISK_FILE.with_borrow_mut(|disk|disk.tree=None),"no device policy is stored on this volume; every device is started",0),
        (&||DISK_FILE.with_borrow_mut(|disk|disk.error=Some(Error::Denied)),unreadable,0),
        (&||DISK_FILE.with_borrow_mut(|disk|disk.error=Some(Error::Again)),unreadable,0),
        (&||DISK_FILE.with_borrow_mut(|disk|disk.unmappable=true),unreadable,1),
        (&||DISK_FILE.with_borrow_mut(|disk|disk.tree=Some(b"not a tree".to_vec())),"the stored device policy is not a configuration tree; every device is started as if nothing were stored",1),
    ];
    for (prepare,line,opened) in cases {
        let (world,log)=boot(prepare);
        assert!(!disabled(&world) && claims()==2,"a boot whose policy cannot be read starts its devices: {line}");
        assert_eq!(log.matches(line).count(),1,"{log}");
        assert_eq!((closed(DIRECTORY),closed(TREE_OBJECT)),(1,opened),"every handle of a failed read is given back: {line}");
    }
    // A TREE THAT BREAKS OFF still says what its whole records say.
    let (world,log)=boot(&||{store("later.key","value");write_tree();DISK_FILE.with_borrow_mut(|disk|{let tree=disk.tree.as_mut().unwrap();tree.truncate(tree.len()-3);});});
    assert!(disabled(&world) && log.contains("the stored device policy breaks off; the whole records before the break are used"),"{log}");
    // AND A SUPERVISOR THAT HAD NO DIRECTORY TO GIVE is a policy that could not be read.
    reset();
    let mut policy=StoredPolicy::new();
    policy.read();
    assert!(said().contains(unreadable) && !did("close"));
}
#[test]
fn a_stored_choice_is_where_the_first_bind_starts() {
    let boot=|records:&[(&str,&str)]| {
        reset();
        put(&[(6,&[&ENTRY,&OTHER])]);
        for (key,value) in records {store(key,value);}
        write_tree();
        free_claims(2);
        let mut world=machine(Vec::new(),on(4));
        world.phase_two();
        world
    };
    let world=boot(&[("device.policy.0.6.0.select","select=other")]);
    assert!(tried(world.at(6))==Some(1) && claims()==1,"the stored driver is the one tried first");
    // A CHOICE THE IMAGE NO LONGER DECLARES is said, and the registry's order applies.
    let world=boot(&[("device.policy.0.6.0.select","select=gone")]);
    assert!(tried(world.at(6))==Some(0) && world.at(6).preferred.is_none() && said().contains("the stored choice gone is not a candidate this image declares for that device any more; it is STALE"));
    // BOTH RECORDS, and an enable starts from the choice.
    let mut world=boot(&[("device.policy.0.6.0","disabled"),("device.policy.0.6.0.select","select=other")]);
    assert!(world.at(6).record.state==BindingState::Disabled && world.at(6).candidate==1 && claims()==0);
    world.take_owner(OWNER);
    assert_eq!(world.apply(0,PolicyVerb::Enable,""),Ok(PolicyOutcome::Accepted));
    assert!(tried(world.at(6))==Some(1) && claims()==1,"a choice stored beside a disable outlives it");
    assert!(stored("device.policy.0.6.0").is_none() && stored("device.policy.0.6.0.select").is_some());
}
#[test]
fn the_exclusions_name_every_disk_of_a_controller_that_is_turned_off() {
    reset();
    let mut world=machine(vec![node(0,4,BindingState::Online,vec![&DISK]),node(1,5,BindingState::Online,vec![&DISK]),node(2,6,BindingState::Failed,vec![&DISK])],on(4));
    put(&[(4,&[&DISK]),(5,&[&DISK]),(6,&[&DISK])]);
    for dev in [4,5,6] {store(&format!("device.policy.0.{dev}.0"),"disabled");}
    write_tree();
    world.phase_two();
    // The hand-off's order: two disks on the second controller, the system's own, one on the third and one nothing holds.
    let probes=[5,4,5,6,9].map(|dev|BindingId::new(0,dev,0,1));
    let answer=policy::exclusions(&world.nodes,&probes);
    assert!(world.at(5).record.state==BindingState::Stopping,"the stop is still under way");
    assert_eq!(answer.strip_prefix(service_logic::phase_two::EXCLUDE_TAG),Some([1,0,1,1,0].as_slice()),"every disk of a disabled controller is excluded, from the decision on");
}

// ---- after the boot: arrivals

fn plug(dev:u8,candidates:&[&'static Entry])->u64 {BUS.with_borrow_mut(|bus|{bus.push((at(dev),candidates.to_vec()));bus.len() as u64-1})}
#[test]
fn an_arrival_before_the_read_waits_for_the_table_to_be_gone_over() {
    reset();
    put(&[(6,&[&ENTRY])]);
    store("device.policy.0.7.0","disabled");
    write_tree();
    free_claims(4);
    let mut world=machine(Vec::new(),on(4));
    // The bus speaks before phase two: one device arrives, one arrives and leaves, one faults.
    let late=plug(7,&[&ENTRY]);
    world.event(DEVICE_EVENT_ARRIVED,late);
    let gone=plug(8,&[&ENTRY]);
    world.event(DEVICE_EVENT_ARRIVED,gone);
    BUS.with_borrow_mut(|bus|bus[gone as usize].0.on_bus=0);
    world.event(DEVICE_EVENT_DEPARTED,gone);
    world.event(DEVICE_EVENT_FAULTED,0);
    assert!(world.nodes.is_empty() && claims()==0,"nothing is bound before what is stored has been read");
    world.phase_two();
    assert!(world.at(7).record.state==BindingState::Disabled && world.nodes.len()==2,"a device that arrived early is decided by what is stored");
    assert!(world.at(6).stop_intent==StopIntent::DeviceFaulted && world.at(6).record.state==BindingState::Quarantined,"a fault reported before its device had a node must not be lost");
}
#[test]
fn an_arrival_is_decided_by_the_owner_once_there_is_one() {
    for (records,running) in [(&[][..],Some(0)),(&[("device.policy.0.7.0","disabled")][..],None),(&[("device.policy.0.7.0.select","select=other")][..],Some(1))] {
        reset();
        free_claims(2);
        let mut world=machine(Vec::new(),on(4));
        world.phase_two();
        // The tree the boot read is history: what is stored now is what the owner says.
        for (key,value) in records {store(key,value);}
        world.take_owner(OWNER);
        world.settle(OWNER);
        said();
        let row=plug(7,&[&ENTRY,&OTHER]);
        world.event(DEVICE_EVENT_ARRIVED,row);
        assert!(world.at(7).policy_pending && claims()==0,"an arrival waits for the owner's answer");
        // Whatever else asks for a start while it waits leaves it exactly where it is.
        world.start(0);
        assert!(claims()==0 && world.at(7).record.state==BindingState::Unbound && world.at(7).spent(clock())==0,"a device whose policy is not known must not be bound");
        world.pass();deliver(OWNER,answers(OWNER));world.pass();
        assert!(world.at(7).policy_pending && claims()==0,"one of two records is half a decision");
        world.settle(OWNER);
        assert_eq!((tried(world.at(7)),claims()),(running,usize::from(running.is_some())),"the owner's records decide the first bind");
        assert_eq!(world.at(7).record.state==BindingState::Disabled,running.is_none());
        assert!(said().contains("DeviceManager: a device arrived on the bus; what is stored about it decides whether it is bound\n"));
    }
}
#[test]
fn an_arrival_before_the_owner_is_decided_by_the_boots_read() {
    reset();
    put(&[]);
    store("device.policy.0.7.0","disabled");
    write_tree();
    free_claims(2);
    let mut world=machine(Vec::new(),on(4));
    world.phase_two();
    let (held,free)=(plug(7,&[&ENTRY]),plug(8,&[&ENTRY]));
    world.event(DEVICE_EVENT_ARRIVED,held);
    world.event(DEVICE_EVENT_ARRIVED,free);
    assert!(world.at(7).record.state==BindingState::Disabled && world.at(8).record.state==BindingState::Binding && claims()==1,"before the owner it is the boot's snapshot that answers");
}
#[test]
fn an_answer_for_the_device_that_left_binds_nothing_in_its_place() {
    reset();
    free_claims(2);
    let mut world=machine(Vec::new(),on(4));
    world.phase_two();
    world.take_owner(OWNER);
    world.settle(OWNER);
    let row=plug(7,&[&ENTRY]);
    world.event(DEVICE_EVENT_ARRIVED,row);
    world.pass();
    // Its answer is on the way when the row is refilled by a disabled device - and the news of that has not been read.
    let late=answers(OWNER);
    store("device.policy.0.9.0","disabled");
    BUS.with_borrow_mut(|bus|bus[row as usize]=(at(9),vec![&ENTRY]));
    deliver(OWNER,late);
    world.settle(OWNER);
    assert!(claims()==0 && world.at(7).policy_pending,"an answer about the device that left must not bind the one in its place");
    world.event(DEVICE_EVENT_DEPARTED,row);
    world.event(DEVICE_EVENT_ARRIVED,row);
    world.settle(OWNER);
    assert!(world.nodes.len()==1 && world.at(9).record.state==BindingState::Disabled && claims()==0,"the device in the row now is decided by its own records");
    // A SECOND REPORT OF A DEVICE THAT NEVER LEFT is not a second decision.
    let arrival=world.at(9).arrival;
    world.event(DEVICE_EVENT_ARRIVED,row);
    assert!(world.at(9).arrival==arrival && !world.at(9).policy_pending);
}
#[test]
fn an_owner_that_cannot_answer_keeps_the_device_waiting_until_one_can() {
    reset();
    free_claims(2);
    let mut world=machine(Vec::new(),on(4));
    world.phase_two();
    world.take_owner(OWNER);
    world.settle(OWNER);
    said();
    REFUSES.set(Some(Error::Again));
    let row=plug(7,&[&ENTRY]);
    world.event(DEVICE_EVENT_ARRIVED,row);
    for _ in 0..4 {world.settle(OWNER);NOW.set(world.policy.wake_at(&world.nodes).max(clock()));}
    assert!(world.at(7).policy_pending && claims()==0,"a policy that cannot be read is not permission");
    assert_eq!(said().matches("fixture is not started yet: what is stored about its device cannot be read").count(),1,"and it is said once");
    // THE REPLACEMENT ANSWERS, and is asked at once.
    REFUSES.set(None);
    world.take_owner(NEXT_OWNER);
    assert_eq!(closed(OWNER),1,"the connection it replaces is closed");
    world.settle(NEXT_OWNER);
    assert!(!world.at(7).policy_pending && claims()==1,"the device is bound once its policy is known");
}
#[test]
fn a_new_owner_changes_no_decision_already_made() {
    reset();
    put(&[(6,&[&ENTRY]),(7,&[&ENTRY])]);
    store("device.policy.0.6.0","disabled");
    write_tree();
    free_claims(4);
    let mut world=machine(Vec::new(),on(4));
    world.phase_two();
    CONFIG.with_borrow_mut(Vec::clear);
    store("device.policy.0.7.0","disabled");
    for owner in [OWNER,NEXT_OWNER] {world.take_owner(owner);world.settle(owner);}
    assert!(world.at(6).record.state==BindingState::Disabled && world.at(7).record.state==BindingState::Binding && !did("stop") && claims()==1,"a take-over decides nothing again");
}

// ---- edits, queries and incidents on the one connection

#[test]
fn an_edit_acts_only_once_it_is_stored() {
    let start=||{reset();let mut world=machine(vec![node(0,6,BindingState::Online,vec![&ENTRY])],on(4));world.take_owner(OWNER);world.settle(OWNER);world};
    // Accepted: nothing happens to the driver until the write is acknowledged, and the root is not listened to meanwhile.
    let mut world=start();
    let asked=world.ask(0,PolicyVerb::Disable,"");
    world.pass();
    assert!(world.policy.owes(OPERATOR) && unanswered() && !did("stop") && !world.at(6).disabled_by_policy,"a verb must not act before its write is acknowledged");
    world.settle(OWNER);
    assert_eq!(outcome(asked),Ok(PolicyOutcome::Accepted));
    assert!(!world.policy.owes(OPERATOR) && did("stop") && world.at(6).disabled_by_policy && stored("device.policy.0.6.0").is_some());
    // Refused by the owner: not stored, and not done.
    let mut world=start();
    REFUSES.set(Some(Error::Denied));
    assert_eq!(world.apply(0,PolicyVerb::Disable,""),Ok(PolicyOutcome::NotStored));
    assert!(!did("stop") && !world.at(6).disabled_by_policy && world.at(6).record.state==BindingState::Online,"a preference that was not stored must not be applied");
    // No answer in time: nobody knows, and that is what is said.
    let mut world=start();
    let asked=world.ask(0,PolicyVerb::Disable,"");
    world.pass();
    let late=answers(OWNER);
    NOW.set(world.policy.wake_at(&world.nodes));
    world.pass();
    assert_eq!(outcome(asked),Err(Error::CommitUncertain),"an unacknowledged write is uncertain");
    assert!(!did("stop") && !world.at(6).disabled_by_policy);
    // Its late acknowledgement is nobody's, and the next edit has its own.
    let asked=world.ask(0,PolicyVerb::Select,"fixture");
    deliver(OWNER,late);
    world.pass();
    assert!(unanswered() && !world.at(6).selection_pending,"an acknowledgement answers the edit it belongs to");
    world.settle(OWNER);
    assert_eq!(outcome(asked),Ok(PolicyOutcome::Accepted));
    // With no owner at all it is refused at once.
    reset();
    let mut world=machine(vec![node(0,6,BindingState::Online,vec![&ENTRY])],on(4));
    let asked=world.ask(0,PolicyVerb::Disable,"");
    world.pass();
    assert_eq!(outcome(asked),Ok(PolicyOutcome::NotStored));
    // And one that writes nothing needs none.
    let asked=world.ask(0,PolicyVerb::Retry,"");
    world.pass();
    assert_eq!(outcome(asked),Ok(PolicyOutcome::Busy));
}
#[test]
fn what_is_stored_is_answered_from_both_records() {
    reset();
    let mut world=machine(vec![node(0,6,BindingState::Online,vec![&ENTRY])],on(4));
    world.take_owner(OWNER);
    for (records,text) in [(&[][..],""),(&[("device.policy.0.6.0","disabled")][..],"disabled"),(&[("device.policy.0.6.0.select","select=fixture")][..],"disabled select=fixture")] {
        for (key,value) in records {store(key,value);}
        let asked=world.send(|out|out.u32(0),proto::system::device_policy_admin::OP_STORED);
        world.settle(OWNER);
        let (ok,bytes)=answer(asked);
        assert!(ok && wire::Reader::new(&bytes).string_lp().as_deref()==Some(text),"{text}");
    }
}
#[test]
fn an_incident_is_stored_when_the_owner_says_so() {
    let report=|node:&Node,cause|Diagnostic {binding:node.id,state:node.record.state,cause,last_opcode:3,silent_for:7,attempts:1,domain:None};
    reset();
    let mut world=machine(vec![node(0,6,BindingState::Failed,vec![&ENTRY])],on(4));
    let first=report(&world.nodes[0],FailureCause::DriverExited);
    world.at_mut(6).keep_incident(first);
    world.pass();
    assert!(!world.at(6).incident_stored && world.policy.wake_at(&world.nodes)==0,"with no owner there is nothing to wake for");
    store("device.policy.incident.0.9.0","cause=old");store("device.policy.incident-at.3","0.9.0");store("device.policy.0.9.0","disabled");
    world.take_owner(OWNER);
    world.pass();
    // A SECOND FAILURE while the first is on its way is another report.
    let mut second=report(&world.nodes[0],FailureCause::Hung);second.attempts=2;
    world.at_mut(6).keep_incident(second);
    let mut replies=answers(OWNER);
    while !stored("device.policy.incident.0.6.0").is_some_and(|text|text.contains("attempts=1")) {deliver(OWNER,replies);world.policy.drive(&mut world.nodes,&mut world.catalogue,world.root,&mut world.clients);replies=answers(OWNER);}
    deliver(OWNER,replies);
    world.policy.drive(&mut world.nodes,&mut world.catalogue,world.root,&mut world.clients);
    assert!(!world.at(6).incident_stored,"an acknowledgement must mark only the report it answers");
    world.settle(OWNER);
    assert!(world.at(6).incident_stored);
    let text=stored("device.policy.incident.0.6.0").unwrap();
    assert!(text.contains("attempts=2 last-opcode=3 silent-for=7 at=0:6.0 domain=0"),"{text}");
    assert!(stored("device.policy.incident.0.9.0").is_none() && stored("device.policy.incident-at.3").is_none(),"an incident of a device this machine no longer has is removed");
    assert!(stored("device.policy.0.9.0").is_some(),"a preference for a device that is away is kept");
    // ONE THE OWNER REFUSED IS OFFERED AGAIN, and not at once.
    REFUSES.set(Some(Error::Denied));
    world.at_mut(6).keep_incident(first);
    world.settle(OWNER);
    assert!(!world.at(6).incident_stored && world.policy.wake_at(&world.nodes)==clock()+500,"a refused incident must not be marked stored");
    REFUSES.set(None);
    NOW.set(clock()+500);
    world.settle(OWNER);
    assert!(world.at(6).incident_stored && world.policy.wake_at(&world.nodes)==0);
}
#[test]
fn an_enable_that_meets_a_planned_stop_leaves_the_stop_its_reason() {
    reset();
    let mut world=machine(vec![node(0,6,BindingState::Online,vec![&ENTRY])],on(4));
    world.take_owner(OWNER);
    world.settle(OWNER);
    let asked=world.ask(0,PolicyVerb::Enable,"");
    world.pass();
    // THE DEPENDENCY GOES WHILE THE WRITE IS ON ITS WAY.
    let node=world.at_mut(6);
    node.stop_intent=StopIntent::DependencyLost;
    assert!(node.record.move_to(BindingState::Stopping,None));
    world.settle(OWNER);
    assert_eq!(outcome(asked),Ok(PolicyOutcome::Accepted));
    let node=world.at(6);
    assert!(node.stop_intent==StopIntent::DependencyLost && node.record.state==BindingState::Stopping && !node.restart_requested && !node.disabled_by_policy,"an enable must not take over a stop that began for another reason");
}
#[test]
fn a_stored_disable_holds_a_data_disk_down_once_its_binding_ends() {
    reset();
    let mut world=machine(vec![node(0,4,BindingState::Online,vec![&DISK]),node(1,5,BindingState::Online,vec![&DISK])],on(4));
    put(&[(4,&[&DISK]),(5,&[&DISK])]);
    store("device.policy.0.5.0","disabled");
    write_tree();
    world.phase_two();
    let held=world.at_mut(5);
    assert!(held.record.state==BindingState::Stopping && held.disabled_by_policy);
    // ITS DRIVER ENDS AS ONE THAT FAILED, and the teardown confirms: the chain would restart it.
    let attempt=held.binding.take().unwrap().into_attempt();
    let pending=driver_binding::Pending {process:0,claim:0,domain:0,exited:true,state:Some(driver_binding::CLAIM_FREE)};
    drop(attempt);
    held.teardown=Some(Teardown {pending,deadline:1000,landed:Some(BindingState::Backoff),cause:FailureCause::DriverExited,retrying:true,planned_stop:false,intent:StopIntent::Fault,began_at:5,quiet:false});
    assert!(matches!(unsafe {settle_node(&mut world.nodes[1],&mut Catalogue)},Step::Again));
    // It is refused by the desire, and spends nothing.
    free_claims(4);
    for _ in 0..3 {world.start(1);}
    assert_eq!(claims(),0,"a disabled device must not be bound again");
    let held=world.at(5);
    assert!(held.record.state==BindingState::Disabled && held.candidate==0 && held.spent(clock())==0 && held.binding.is_none() && RT.with_borrow(|rt|rt.granted.is_none()));
    // AND THE SAME CANDIDATE BINDS ONCE THE DISABLE IS LIFTED.
    world.take_owner(OWNER);
    assert_eq!(world.apply(1,PolicyVerb::Enable,""),Ok(PolicyOutcome::Accepted));
    assert!(stored("device.policy.0.5.0").is_none(),"enable removes the record");
    assert_eq!(claims(),1,"an enabled device binds its candidate");
    assert!(world.at(5).record.state==BindingState::Binding && world.at(5).candidate==0);
}
#[test]
fn the_summary_counts_a_bootstrap_device_by_its_binding() {
    // In table order: the system disk, a bootstrap sibling whose driver failed, one whose binding is stopping, one
    // that never got a node, and a device nothing drives.
    reset();
    put(&[(4,&[&DISK]),(5,&[&DISK])]);
    let run=|nodes:Vec<Node>| {let mut world=machine(nodes,on(4));world.policy.read();said();world.launch();(said(),world.recovery.state)};
    // Nodes in the order they were made, which is not the order of the kernel's table.
    let (log,state)=run(vec![node(1,5,BindingState::Failed,vec![&DISK]),node(0,4,BindingState::Online,vec![&DISK])]);
    assert!(log.contains("DeviceManager: 1 of 2 device(s) online\n"),"a failed bootstrap device must not count as online: {log}");
    assert_eq!(state,[STATE_ONLINE,STATE_FAILED],"the summary's states are what a rebind goes on from");
    plug(6,&[&DISK]);plug(7,&[]);
    let mut stopping=node(1,5,BindingState::Online,vec![&DISK]);
    assert!(stopping.record.move_to(BindingState::Stopping,None));
    let (log,_)=run(vec![node(0,4,BindingState::Online,vec![&DISK]),stopping]);
    assert!(log.contains("DeviceManager: 1 of 3 device(s) online, 1 unbound\n"),"a stopped or missing binding must not count as online: {log}");
}
'''


def replaced(text: str, old: str, new: str) -> str:
    if text.count(old) != 1:
        raise SystemExit(f"device-policy: the claim stage's support no longer has {old!r}")
    return text.replace(old, new)


def fixture(source: str, policy: str) -> str:
    base = claim.FIXTURE
    stub = base[base.index("mod proto { pub mod system {"):]
    stub = stub[:stub.index("} }\n") + 4]
    for old, new in [
        (stub, PROTO),
        ("fn candidate_position(_:&Node,_:&[u8])->Option<usize> {None}\n", ""),
        ("const STATE_DRIVER_MISSING:u8=1;\n", "\n".join(re.findall(r"^const STATE_\w+: u8 = \d+;$", source, re.M)) + "\n"),
        ("fn say_line(parts:&[&[u8]]) { for part in parts { print(part); } }\nfn driver_text(name:&[u8])->Vec<u8> {name.to_vec()}\n", ""),
        ("const TICKS_PER_SECOND:u64=100;\n", ""),
        ("const MAX_NODES_IN_FLIGHT:usize=128;\n", ""),
        ('const DRIVER_REGISTRY:[Entry;1]=[Entry { name:b"fixture", artifact:b"fixture", bootstrap:false }];\n', ""),
        ("use restarts::{Further, Retries};", "use restarts::{Further, Retries, Rules};"),
        ("fn clock()->u64 { 10 }", "fn clock()->u64 { NOW.get() }"),
        ("deadline:1000,teardown_reserve", "deadline:clock()+1000,teardown_reserve"),
        ("fn retire_binding(&mut self,_:BindingId) {}", "fn retire_binding(&mut self,_:BindingId) {} fn withdraw_binding(&mut self,id:BindingId)->usize {effect(\"withdraw\",id.dev as u64);1}"),
        ("#[derive(Clone,Copy)] struct Diagnostic;\nfn capture(_:&Node,_:FailureCause)->Diagnostic { Diagnostic }\n", "#[derive(Clone, Copy)]\n" + item(source, "struct Diagnostic {") + "\nfn domain_stats(_:u64)->Option<DomainStats> {None}\n" + item(source, "fn capture(") + "\n"),
    ]:
        base = replaced(base, old, new)
    clients = re.search(r"^const MAX_CATALOGUE_CLIENTS: usize = \d+;$", source, re.M).group(0) + "\n" + item(source, "struct CatalogueClients {") + "\n" + item(source, "impl CatalogueClients {")
    types = "\n".join([item(source, "struct Recovery {"), "impl Recovery {" + item(source, "fn package(") + "}", "impl Binding {" + item(source, "fn into_attempt(self)") + "}", clients])
    functions = ["fn apply_policy(", "fn begin_operator_stop(", "fn send_stop(", "fn encode_frame(", "fn planned_stop_deadline(", "fn candidate_position(", "fn device_name(", "unsafe fn start_candidate_at(", "fn launch_volume_drivers(", "fn spend_candidate(", "fn report_state(", "fn print_count(", "fn say_line(", "fn driver_text(", "fn serve_policy_once(", "fn reply_or_retire(", "unsafe fn serve_bus_events(", "unsafe fn admit_arrival(", "fn begin_removal(", "fn begin_quarantine(", "fn begin_device_removed_stop(", "fn begin_device_faulted_stop(", "fn binding_state_wire(", "fn failure_cause_wire("]
    methods = ["fn protected(", "fn finish_operator_attempt(", "fn driver_name(", "fn entry(&self)"]
    generated = 'include!(concat!(env!("OUT_DIR"), "/runtime_path.rs"));'
    module = "mod policy {\n" + replaced(policy, generated, 'fn runtime_path(name:&str)->Option<&\'static str> {(name=="config-tree").then_some("vol://system/fixture/config.tree")}') + "\n}\nuse policy::{PolicyView,StoredPolicy};\n"
    return claim.fixture(source, base + SUPPORT + types + "\n" + module, TESTS, functions, methods)


# What each rule is worth: the text that is the rule, what a program without it would say, and the assertion that fails.
MUTATIONS = [
    ("a class-wide refusal", MANAGER, "root.protects(self.candidates.first().is_some_and(|entry| entry.bootstrap), self.id)", "self.candidates.first().is_some_and(|entry| entry.bootstrap)", "a sibling of the system disk is an ordinary device"),
    ("a stored disable that does not hold", MANAGER, "\t\tif node.disabled_by_policy {\n\t\t\tnode.record.move_to(BindingState::Disabled, None);\n\t\t\treturn;\n\t\t}\n", "", "a disabled device must not be bound again"),
    ("every bootstrap device counted online", MANAGER, ".filter(|node| node.record.state == BindingState::Online) {\n\t\t\tstate[", " {\n\t\t\tstate[", "a failed bootstrap device must not count as online"),
    ("a bind before the policy is known", MANAGER, "\t\tif node.policy_pending {\n\t\t\treturn;\n\t\t}\n", "", "a device whose policy is not known must not be bound"),
    ("the second phase starts before it decides", MANAGER, "\t\tstored_policy.decide_unbound(&mut nodes[first_node..]);\n", "", "a stored disable must hold before the first bind"),
    ("a fault before its node is forgotten", MANAGER, "abi::DEVICE_EVENT_FAULTED => stored_policy.note_fault(index)", "abi::DEVICE_EVENT_FAULTED => {}", "a fault reported before its device had a node must not be lost"),
    ("an enable takes over a planned stop", MANAGER, "if node.record.state == BindingState::Stopping && node.stop_intent != driver_binding::StopIntent::Fault {\n\t\t\t\tprint(", "if false {\n\t\t\t\tprint(", "an enable must not take over a stop that began for another reason"),
    ("verbs reach the system disk", POLICY, "\tlet decision = decide_policy(node, edit.verb, &edit.artifact, node.protected(root));\n\tif", "\tlet decision = decide_policy(node, edit.verb, &edit.artifact, false);\n\tif", "the device that holds or may hold the volume refuses every verb"),
    ("stored policy reaches the system disk", POLICY, "\t\t\tif nodes[at].protected(root) {\n\t\t\t\tcontinue;\n\t\t\t}\n", "", "stored policy must not reach the device that holds or may hold the volume"),
    ("an arrival bound before the read", POLICY, "\t\tif self.snapshot.is_some() {\n\t\t\treturn true;\n\t\t}\n", "\t\tif true {\n\t\t\treturn true;\n\t\t}\n", "nothing is bound before what is stored has been read"),
    ("an answer used without reading the row", POLICY, " || !same_device(&info, &node.info)", "", "an answer about the device that left must not bind the one in its place"),
    ("an edit applied whatever became of its write", POLICY, "Edited::Refused => Ok(PolicyOutcome::NotStored)", "Edited::Refused => Ok(perform(nodes, &edit, ended, root, catalogue)).map(|_| PolicyOutcome::NotStored)", "a preference that was not stored must not be applied"),
    ("a refused incident counted as stored", POLICY, "if !stored {\n\t\t\t\t\tself.offer_at", "if false {\n\t\t\t\t\tself.offer_at", "a refused incident must not be marked stored"),
    ("an acknowledgement of another report", POLICY, " && node.incident_serial == serial)", ")", "an acknowledgement must mark only the report it answers"),
    ("a disable that excludes one disk of its controller", POLICY, "node.disabled_by_policy && node.id.same_function(*device)", "node.record.state == BindingState::Disabled && node.id.same_function(*device)", "every disk of a disabled controller is excluded, from the decision on"),
    ("a tree left open", POLICY, "\tclose(result.file);\n\tread\n", "\tread\n", "the directory and the tree are given back"),
]


def main() -> None:
    sources = {MANAGER: claim.progress.production(), POLICY: POLICY.read_text()}
    variants = [("production", fixture(sources[MANAGER], sources[POLICY]), None)]
    for label, path, old, new, assertion in MUTATIONS:
        if sources[path].count(old) != 1:
            raise SystemExit(f"device-policy: {path.name} no longer has the text the mutation {label!r} removes")
        changed = {**sources, path: sources[path].replace(old, new)}
        variants.append((label, fixture(changed[MANAGER], changed[POLICY]), assertion))
    claim.run("device-policy", variants, CRATES)


if __name__ == "__main__":
    main()
