#!/usr/bin/env python3
"""Exercise production catalogue publication and failed capability delivery on host channels."""
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]


def item(source: str, start: str) -> str:
    begin = source.index(start)
    brace = source.index("{", begin)
    depth = 1
    end = brace + 1
    while depth:
        depth += (source[end] == "{") - (source[end] == "}")
        end += 1
    return source[begin:end]


FIXTURE = r'''
#![allow(dead_code, unused_unsafe, unused_variables)]
extern crate alloc;
use std::{cell::RefCell, collections::{HashMap, HashSet}};
use driver_binding::{BindingId, ProviderId};
use service_logic::catalogue_scope::Scope;
use proto::system::provider_catalogue::Service;
mod proto { pub mod system {
    pub use device_proto::generated::liber::device::v1::*;
    pub use device_proto::generated::liber::base::v1::Error;
} }
const MAX_CATALOGUE_CLIENTS: usize = 8;
const MAX_SUBSCRIBERS: usize = MAX_CATALOGUE_CLIENTS;
const CONNECT_OP: u16 = 0xff00;
// A FULL TABLE AS THE PROGRAM SIZES ITS REPLY FOR ONE, with names of this length.
const NAME: usize = 31;
const TABLE: usize = 128;
mod restarts { pub const SNAPSHOT_BYTES: usize = service_logic::binding_rows::reply_bytes(super::TABLE, super::NAME); }
fn longest_row() -> proto::system::BindingRecord {
    use service_logic::{binding_rows::MAY_HOLD_THE_VOLUME, restart_policy::RECORD_BYTES};
    proto::system::BindingRecord { index: 1, bus: 1, dev: 1, func: 1, generation: 1, state: proto::system::BindingState::Backoff, cause: proto::system::FailureCause::None, attempts: 1, artifact: "n".repeat(NAME), rule: 1, providers: 1, resources: 1, platform: Some(1), memory_used: 1, memory_peak: 1, dma_used: 1, policy: "p".repeat(RECORD_BYTES), exemption: MAY_HOLD_THE_VOLUME.into(), spent: 1, due_ms: Some(1) }
}
const HEARTBEAT_OP: u16 = 0xff01;
#[derive(Default)]
struct Runtime {
    next: u64, live: HashSet<u64>, peers: HashMap<u64, u64>, closed: Vec<u64>,
    request: Vec<u8>, delivered: Vec<u64>, replied: usize, rows: usize, fail_reply: bool, connected: Vec<(u16, u64)>,
}
thread_local! { static RT: RefCell<Runtime> = RefCell::new(Runtime::default()); }
fn print(_: &[u8]) {}
fn channel() -> Option<(u64, u64)> { RT.with_borrow_mut(|rt| {
    let mine = rt.next + 100; let theirs = mine + 1; rt.next += 2;
    rt.live.extend([mine, theirs]); rt.peers.insert(mine, theirs); rt.peers.insert(theirs, mine);
    Some((mine, theirs))
}) }
fn close(handle: u64) { RT.with_borrow_mut(|rt| {
    assert!(rt.live.remove(&handle), "close must own its live endpoint: {handle}");
    rt.closed.push(handle);
}) }
fn send_blocking(handle: u64, bytes: &[u8], transfer: u64) -> bool {
    send_caps_blocking(handle, bytes, if transfer == 0 { &[] } else { std::slice::from_ref(&transfer) })
}
fn send_caps_blocking(_: u64, bytes: &[u8], handles: &[u64]) -> bool { RT.with_borrow_mut(|rt| {
    if rt.fail_reply { return false; }
    rt.replied += bytes.len();
    for handle in handles { assert!(rt.live.remove(handle)); rt.delivered.push(*handle); }
    true
}) }
fn send_frame(_: u64, opcode: driver_protocol::Opcode, _: u64, payload: &[u8], server: u64, _: u32) -> bool {
    assert_eq!(opcode, driver_protocol::Opcode::Connect);
    RT.with_borrow_mut(|rt| {
        assert!(rt.live.remove(&server));
        rt.connected.push((u16::from_le_bytes(payload.try_into().unwrap()), server));
    }); true
}
fn try_send_caps(_: u64, _: &[u8], _: &[u64]) -> bool { true }
// THE CATALOGUE TAKES ITS REQUEST NOW RATHER THAN WAITING FOR IT (2026-09-20). `serve_catalogue_once`
// used `recv_caps_blocking`, which is a second wait in front of the supervisor's one wait - one
// client that stops reading parked the whole program - so it polls. This stub answers the same
// request the blocking one did, so the fixtures below drive the same code with the same bytes.
enum PolledCaps { Message { len: usize, handles: wire::Handles }, Empty, Closed }
fn try_recv_caps(_: u64, out: &mut [u8]) -> PolledCaps { RT.with_borrow(|rt| {
    out[..rt.request.len()].copy_from_slice(&rt.request);
    PolledCaps::Message { len: rt.request.len(), handles: wire::Handles::new() }
}) }
// A REPLY THAT NEVER PARKS THE SUPERVISOR. It answers exactly what the blocking send it replaced
// answered, `fail_reply` included - that flag is how the fixtures drive an undelivered reply, and a
// stub that always succeeded would make the retire-and-leak assertions pass without being tested.
fn reply_or_retire(handle: u64, bytes: &[u8], transfer: u64) -> bool { send_blocking(handle, bytes, transfer) }
enum ReceivedCaps { Message { len: usize, handles: wire::Handles }, Closed }
fn recv_caps_blocking(_: u64, out: &mut [u8]) -> ReceivedCaps { RT.with_borrow(|rt| {
    out[..rt.request.len()].copy_from_slice(&rt.request);
    ReceivedCaps::Message { len: rt.request.len(), handles: wire::Handles::new() }
}) }
fn open_subscription(_: u64, _: Scope, _: &mut Catalogue, _: &[Node], _: &[u8], _: &mut wire::Handles) {
    panic!("subscription is covered by the manager progress gate");
}
struct Entry { name: &'static [u8], provides: &'static [(u16, u16, u16)] }
static SINGLE: Entry = Entry { name: b"single", provides: &[(driver_protocol::provider::BLOCK, 3, 1), (driver_protocol::provider::NET, 3, 1)] };
static DOUBLE: Entry = Entry { name: b"double", provides: &[(driver_protocol::provider::BLOCK, 3, 2)] };
// A registry entry that declares several publications of ONE kind, which is what a multiport
// virtio-serial driver is: one byte stream per open port, each admitting a single consumer.
static PORTS: Entry = Entry { name: b"ports", provides: &[(driver_protocol::provider::CONSOLE_BYTES, 4, 1)] };
struct Binding { channel: u64 }
struct Node { id: BindingId, binding: Option<Binding>, declared: &'static Entry }
impl Node { fn entry(&self) -> Option<&'static Entry> { Some(self.declared) } }
struct CatalogueView<'a> { catalogue: &'a mut Catalogue, nodes: &'a [Node], scope: Scope }
impl Service for CatalogueView<'_> {
    fn bindings(&mut self) -> Vec<proto::system::BindingRecord> { vec![longest_row(); RT.with_borrow(|rt| rt.rows)] }
    fn subscribe(&mut self, _: proto::system::ProviderKind) -> Vec<proto::system::ProviderInfo> { vec![] }
    OPEN_METHOD
}
fn binding(device: u8) -> BindingId { BindingId::new(0, device, 0, 1) }
fn publish(catalogue: &mut Catalogue, id: BindingId, entry: &'static Entry, token: u16, kind: u16) -> (usize, u64) {
    publish_named(catalogue, id, entry, token, kind, b"")
}
fn publish_named(catalogue: &mut Catalogue, id: BindingId, entry: &'static Entry, token: u16, kind: u16, name: &[u8]) -> (usize, u64) {
    let (_, offered) = channel().unwrap(); let mut offers = Offers::new();
    assert!(offers.push(kind, token, name, offered));
    (unsafe { catalogue.publish_all(id, entry, &mut offers) }, offered)
}
fn request_open(info: &proto::system::ProviderInfo, fail: bool) {
    let mut request = proto::system::provider_catalogue::OP_OPEN.to_le_bytes().to_vec();
    request.extend_from_slice(&7u32.to_le_bytes()); request.extend(info.encode_vec().unwrap());
    RT.with_borrow_mut(|rt| { rt.request = request; rt.fail_reply = fail; });
}
fn serve(catalogue: &mut Catalogue, nodes: &[Node], clients: &mut CatalogueClients, root: bool) {
    // The root is served read-only, as production serves it, and a minted client with every kind, which
    // is what these publication and delivery regressions ask of it: what a scope admits is the
    // service-logic suite's to prove.
    let scope = if root { Scope::inventory() } else { Scope::unrestricted() };
    assert!(unsafe { serve_catalogue_once(1, root, scope, clients, catalogue, nodes, &mut [0; 512]) });
}
fn refund_departure(catalogue: &mut Catalogue, id: BindingId, token: u16, client: u64) {
    assert!(RT.with_borrow(|rt| rt.closed.contains(&client)), "the driver can observe departure only after the manager closes the undelivered client");
    catalogue.disconnected(id, token);
}
#[test]
fn a_binding_snapshot_is_answered_whole_or_its_reader_is_let_go() {
    for (rows, answered) in [(0, true), (TABLE, true), (TABLE + 1, false)] {
        let mut request = proto::system::provider_catalogue::OP_BINDINGS.to_le_bytes().to_vec();
        request.extend_from_slice(&7u32.to_le_bytes());
        RT.with_borrow_mut(|rt| *rt = Runtime { request, rows, ..Runtime::default() });
        let kept = serve_catalogue_once(1, false, Scope::inventory(), &mut CatalogueClients::new(), &mut Catalogue::new(), &[], &mut [0; 512]);
        assert_eq!(kept, answered, "a snapshot nobody can be sent lets its reader go, and any other keeps it");
        let length = service_logic::binding_rows::reply_bytes(rows, NAME);
        assert_eq!(RT.with_borrow(|rt| rt.replied), if answered { length } else { 0 }, "every row is in the answer");
    }
}
#[test]
fn failed_offered_and_minted_replies_return_the_concurrent_allowance() {
    for entry in [&SINGLE, &DOUBLE] {
        RT.with_borrow_mut(|rt| *rt = Runtime::default());
        let mut catalogue = Catalogue::new(); let mut clients = CatalogueClients::new();
        let nodes = [Node { id: binding(1), binding: Some(Binding { channel: 9 }), declared: entry }];
        let (_, offered) = publish(&mut catalogue, nodes[0].id, entry, 7, driver_protocol::provider::BLOCK);
        let info = provider_info_wire(catalogue.entries[0].as_ref().unwrap(), true);
        if std::ptr::eq(entry, &DOUBLE) {
            assert!(CatalogueView { catalogue: &mut catalogue, nodes: &nodes, scope: Scope::unrestricted() }.open(info.clone()).is_ok());
        }
        request_open(&info, true); serve(&mut catalogue, &nodes, &mut clients, false);
        let closed = RT.with_borrow(|rt| *rt.closed.last().expect("failed reply endpoint must be closed"));
        if std::ptr::eq(entry, &SINGLE) { assert_eq!(closed, offered); }
        refund_departure(&mut catalogue, nodes[0].id, 7, closed);
        assert!(CatalogueView { catalogue: &mut catalogue, nodes: &nodes, scope: Scope::unrestricted() }.open(info).is_ok(), "the next client must reuse the allowance");
    }
}
#[test]
fn successful_reply_transfers_ownership_without_closing_the_provider() {
    let mut catalogue = Catalogue::new(); let mut clients = CatalogueClients::new();
    let nodes = [Node { id: binding(1), binding: Some(Binding { channel: 9 }), declared: &SINGLE }];
    let (_, offered) = publish(&mut catalogue, nodes[0].id, &SINGLE, 7, driver_protocol::provider::BLOCK);
    let info = provider_info_wire(catalogue.entries[0].as_ref().unwrap(), true);
    request_open(&info, false); serve(&mut catalogue, &nodes, &mut clients, false);
    RT.with_borrow(|rt| { assert_eq!(rt.delivered, [offered]); assert!(rt.closed.is_empty()); });
    assert_eq!(catalogue.entries[0].as_ref().unwrap().consumers, 1);
}
#[test]
fn failed_root_connections_do_not_spend_client_slots() {
    let mut catalogue = Catalogue::new(); let mut clients = CatalogueClients::new();
    let (existing, _) = channel().unwrap(); clients.channels[0] = existing; clients.count = 1;
    RT.with_borrow_mut(|rt| { rt.request = CONNECT_OP.to_le_bytes().to_vec(); rt.fail_reply = true; });
    for _ in 0..MAX_CATALOGUE_CLIENTS + 2 {
        let before = RT.with_borrow(|rt| rt.live.len());
        serve(&mut catalogue, &[], &mut clients, true);
        assert_eq!(clients.live(), [existing], "only the failed pair should retire");
        assert_eq!(RT.with_borrow(|rt| rt.live.len()), before, "neither end of the undelivered pair may leak");
    }
    RT.with_borrow_mut(|rt| rt.fail_reply = false);
    serve(&mut catalogue, &[], &mut clients, true); assert_eq!(clients.count, 2);
}
#[test]
fn handshake_tokens_are_unique_across_kinds() {
    let mut offers = Offers::new();
    assert!(offers.push(driver_protocol::provider::BLOCK, 7, b"", 10));
    assert!(!offers.push(driver_protocol::provider::BLOCK, 7, b"", 11));
    assert!(!offers.push(driver_protocol::provider::NET, 7, b"", 12));
    assert!(offers.push(driver_protocol::provider::NET, 8, b"", 13));
    assert_eq!(offers.count, 2);
}
#[test]
fn a_publication_keeps_the_name_its_publisher_gave_it() {
    // THE CASE THE NAME EXISTS FOR: one binding publishing two providers of ONE kind, whose every
    // other catalogue field is identical - a virtio-serial console port and a named generic port.
    // Without the name a consumer asking for the kind takes whichever it is handed, and for a byte
    // stream that is refused nowhere: the bytes arrive at the other port.
    let mut offers = Offers::new();
    assert!(offers.push(driver_protocol::provider::CONSOLE_BYTES, 0, b"org.libersystem.diag", 10));
    assert!(offers.push(driver_protocol::provider::CONSOLE_BYTES, 1, b"", 11));
    assert_eq!(offers.name(0), b"org.libersystem.diag");
    assert_eq!(offers.name(1), b"", "a publication with no name of its own is empty, not absent");

    // A NAME PAST THE BOUND IS CUT RATHER THAN REFUSED. The publisher chose a name too long for the
    // wire, which is a shorter name; refusing would lose the publication over its label.
    let long = [b'x'; driver_protocol::MAX_PROVIDER_NAME + 7];
    assert!(offers.push(driver_protocol::provider::CONSOLE_BYTES, 2, &long, 12));
    assert_eq!(offers.name(2).len(), driver_protocol::MAX_PROVIDER_NAME);

    // AND IT REACHES THE CONSUMER. `provider-info` is what a subscription carries and what `open`
    // is asked with, so a name the catalogue held and did not render is a name nobody can select on.
    let mut catalogue = Catalogue::new();
    assert_eq!(publish_named(&mut catalogue, binding(1), &PORTS, 0, driver_protocol::provider::CONSOLE_BYTES, b"org.libersystem.diag").0, 1);
    let published = catalogue.entries.iter().flatten().next().expect("the publication is in the catalogue");
    assert_eq!(provider_info_wire(published, true).name, "org.libersystem.diag");
}
#[test]
fn tokens_are_unique_for_the_complete_binding_generation() {
    let mut catalogue = Catalogue::new(); let id = binding(1);
    assert_eq!(publish(&mut catalogue, id, &SINGLE, 7, driver_protocol::provider::BLOCK).0, 1);
    for kind in [driver_protocol::provider::BLOCK, driver_protocol::provider::NET] {
        let (count, duplicate) = publish(&mut catalogue, id, &SINGLE, 7, kind);
        assert_eq!(count, 0, "a later OFFER cannot alias a live token even under another kind");
        assert!(RT.with_borrow(|rt| rt.closed.contains(&duplicate)));
    }
    assert_eq!(publish(&mut catalogue, binding(2), &SINGLE, 7, driver_protocol::provider::BLOCK).0, 1);
    assert_eq!(publish(&mut catalogue, id, &SINGLE, 8, driver_protocol::provider::BLOCK).0, 1);
    catalogue.entries[0].as_mut().unwrap().consumers = 1;
    catalogue.entries[1].as_mut().unwrap().consumers = 1;
    catalogue.entries[2].as_mut().unwrap().consumers = 1;
    catalogue.disconnected(id, 8);
    assert_eq!(catalogue.entries.iter().flatten().map(|p| p.consumers).collect::<Vec<_>>(), [1,1,0]);
    assert!(unsafe { catalogue.withdraw(id, 7) }.is_some());
    assert_eq!(catalogue.count_for_binding(binding(2)), 1);
    assert_eq!(publish(&mut catalogue, id, &SINGLE, 7, driver_protocol::provider::NET).0, 0);
    unsafe { catalogue.withdraw_binding(id); }
    assert_eq!(publish(&mut catalogue, id, &SINGLE, 7, driver_protocol::provider::NET).0, 0);
    catalogue.retire_binding(id);
    assert!(!catalogue.used_tokens.iter().any(|(owner, _)| *owner == id));
    assert!(catalogue.used_tokens.contains(&(binding(2), 7)));
    let next = BindingId::new(0, 1, 0, 2);
    assert_eq!(publish(&mut catalogue, next, &SINGLE, 7, driver_protocol::provider::NET).0, 1);
}
#[test]
fn retired_departures_cannot_refund_replacement_or_new_generation() {
    let id = binding(1);
    let mut catalogue = Catalogue::new();
    let mut nodes = [Node { id, binding: Some(Binding { channel: 9 }), declared: &SINGLE }];
    for unopened in [false, true] {
        let token = if unopened { 9 } else { 7 };
        let (_, offered) = publish(&mut catalogue, id, &SINGLE, token, driver_protocol::provider::BLOCK);
        let info = provider_info_wire(catalogue.entries[0].as_ref().unwrap(), true);
        if !unopened { assert!(CatalogueView { catalogue: &mut catalogue, nodes: &nodes, scope: Scope::unrestricted() }.open(info).is_ok()); }
        unsafe { catalogue.withdraw(id, token); }
        if unopened { assert!(RT.with_borrow(|rt| rt.closed.contains(&offered))); }
        assert_eq!(publish(&mut catalogue, id, &SINGLE, token, driver_protocol::provider::BLOCK).0, 0);
        assert_eq!(publish(&mut catalogue, id, &SINGLE, token + 1, driver_protocol::provider::BLOCK).0, 1);
        let replacement = provider_info_wire(catalogue.entries[0].as_ref().unwrap(), true);
        assert!(CatalogueView { catalogue: &mut catalogue, nodes: &nodes, scope: Scope::unrestricted() }.open(replacement.clone()).is_ok());
        if !unopened { close(offered); }
        catalogue.disconnected(id, token);
        assert_eq!(catalogue.entries[0].as_ref().unwrap().consumers, 1);
        assert!(CatalogueView { catalogue: &mut catalogue, nodes: &nodes, scope: Scope::unrestricted() }.open(replacement.clone()).is_err());
        catalogue.disconnected(id, token + 1);
        assert!(CatalogueView { catalogue: &mut catalogue, nodes: &nodes, scope: Scope::unrestricted() }.open(replacement).is_ok());
        unsafe { catalogue.withdraw_binding(id); }
        assert_eq!(publish(&mut catalogue, id, &SINGLE, token, driver_protocol::provider::BLOCK).0, 0);
    }
    catalogue.retire_binding(id);
    nodes[0].id = BindingId::new(0, 1, 0, 2);
    assert_eq!(publish(&mut catalogue, nodes[0].id, &SINGLE, 7, driver_protocol::provider::BLOCK).0, 1);
    let replacement = provider_info_wire(catalogue.entries[0].as_ref().unwrap(), true);
    assert!(CatalogueView { catalogue: &mut catalogue, nodes: &nodes, scope: Scope::unrestricted() }.open(replacement.clone()).is_ok());
    catalogue.disconnected(id, 7);
    assert!(unsafe { catalogue.withdraw(id, 7) }.is_none());
    assert!(CatalogueView { catalogue: &mut catalogue, nodes: &nodes, scope: Scope::unrestricted() }.open(replacement).is_err());
}
#[test]
fn token_history_allocation_failure_closes_offer_without_spending_token_or_slot() {
    let mut catalogue = Catalogue::new(); let id = binding(1);
    FAIL_TOKENS.with(|flag| flag.set(true));
    let (count, refused) = publish(&mut catalogue, id, &SINGLE, 7, driver_protocol::provider::BLOCK);
    assert_eq!(count, 0);
    assert!(RT.with_borrow(|rt| rt.closed.contains(&refused)));
    assert!(catalogue.entries.is_empty());
    assert!(catalogue.used_tokens.is_empty());
    FAIL_TOKENS.with(|flag| flag.set(false));
    assert_eq!(publish(&mut catalogue, id, &SINGLE, 7, driver_protocol::provider::BLOCK).0, 1);
}
// Replace only the backing allocation in the extracted catalogue. All admission and commit logic
// remains production code; this double makes its fallible reserve deterministically fail.
thread_local! { static FAIL_TOKENS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
struct TokenHistory(Vec<(BindingId, u16)>);
impl TokenHistory {
    const fn new() -> Self { Self(Vec::new()) }
    fn try_reserve(&mut self, extra: usize) -> Result<(), ()> {
        if FAIL_TOKENS.with(|flag| flag.get()) { Err(()) } else { self.0.try_reserve(extra).map_err(|_| ()) }
    }
}
impl std::ops::Deref for TokenHistory { type Target = Vec<(BindingId, u16)>; fn deref(&self) -> &Self::Target { &self.0 } }
impl std::ops::DerefMut for TokenHistory { fn deref_mut(&mut self) -> &mut Self::Target { &mut self.0 } }

'''


def main() -> None:
    source = (ROOT / "src/user/services/core/src/device_manager.rs").read_text()
    definitions = ["struct Offers {", "impl Offers {", "struct Provider {", "impl Provider {", "struct Subscriber {", "struct Catalogue {", "impl Catalogue {", "impl driver_binding::Withdrawn<Provider> for Catalogue {", "struct CatalogueClients {", "impl CatalogueClients {"]
    # THE LOCATORS ARE THE SIGNATURES AS THEY STAND. Three of them carried an `unsafe` the functions
    # no longer have - the runtime calls under them stopped being unsafe - so the extraction found
    # nothing and the gate died with a Python traceback about a missing substring. A gate that cannot
    # find the code it checks reports an error about itself, which reads like a broken tool rather
    # than like an unverified claim.
    functions = ["fn outstanding(", "fn provider_kind_from_wire(", "fn provider_kind_wire(", "fn provider_info_wire(", "fn send_provider_frame(", "fn serve_catalogue_once(", "fn channel_pair_for_catalogue("]
    opening = item(source[source.index("impl proto::system::provider_catalogue::Service for CatalogueView"):], "fn open(")
    program = FIXTURE.replace("OPEN_METHOD", opening) + "\n".join(item(source, start) for start in definitions + functions)
    program = program.replace("used_tokens: Vec<(BindingId, u16)>", "used_tokens: TokenHistory").replace("used_tokens: Vec::new()", "used_tokens: TokenHistory::new()")
    # EVERY MUTATION IS CHECKED TO HAVE CHANGED SOMETHING, which is what caught these two: an
    # indentation that moved when the loop left a nested block, and an `unsafe` the function no
    # longer carries. A mutation that matches nothing is a defect this gate claims to reject and
    # does not, so the locators are the source as it stands rather than as it once was.
    mutations = {
        "a snapshot cut to a page": program.replace("if snapshot { restarts::SNAPSHOT_BYTES } else { 4096 }", "4096"),
        "an unanswered snapshot keeps its reader": program.replace("if snapshot && written.is_none() {", "if false {"),
        "unclosed factory reply": program.replace("for &handle in reply_handles.as_slice() {\n\t\tclose(handle);", "for &handle in reply_handles.as_slice() {"),
        "unretired root connection": program.replace("clients.retire(clients.count - 1);", ""),
        "duplicate handshake token": program.replace(" || self.tokens[..self.count].contains(&token)", ""),
        "live-only token validation": program.replace("if self.used_tokens.contains(&(binding, offers.tokens[index])) {", "if self.entries.iter().flatten().any(|provider| provider.binding_is(binding) && provider.token == offers.tokens[index]) {"),
        "unchecked token history reserve": program.replace("if self.used_tokens.try_reserve(1).is_err() {", "if false {"),
        "early token retirement": program.replace("fn withdraw_binding(&mut self, binding: BindingId) -> usize {", "fn withdraw_binding(&mut self, binding: BindingId) -> usize { self.retire_binding(binding);"),
    }
    with tempfile.TemporaryDirectory(prefix="liber-provider-catalogue-") as directory:
        path = Path(directory)
        dependencies = {"driver-binding": "src/user/libs/driver/binding", "driver-protocol": "src/user/libs/driver/protocol", "device-proto": "src/user/libs/protocol/device-proto", "wire": "src/wire", "service-logic": "src/user/services/logic"}
        manifest = '[package]\nname="provider-catalogue-regressions"\nedition="2024"\n[lib]\npath="tests.rs"\n[features]\ndevelopment=[]\n[dependencies]\n'
        manifest += "".join(f'{name}={{path="{ROOT / relative}"}}\n' for name, relative in dependencies.items())
        (path / "Cargo.toml").write_text(manifest)
        command = ["cargo", "test", "--offline", "--quiet", "--manifest-path", str(path / "Cargo.toml"), "--lib"]
        (path / "tests.rs").write_text(program)
        result = subprocess.run(command, cwd=ROOT, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        if result.returncode or "9 passed" not in result.stdout:
            raise SystemExit(result.stdout)
        print("provider-catalogue: 9 production delivery and publication regressions passed")
        for name, mutant in mutations.items():
            if mutant == program:
                raise ValueError(f"{name}: mutation did not change code")
            (path / "tests.rs").write_text(mutant)
            result = subprocess.run(command, cwd=ROOT, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            if result.returncode != 101 or "test result: FAILED" not in result.stdout:
                raise SystemExit(f"{name}: expected assertion failure:\n{result.stdout}")
            print(f"provider-catalogue: rejected {name}")


if __name__ == "__main__":
    main()
