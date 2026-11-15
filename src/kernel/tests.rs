// The kernel test suite and its scenario helpers (custom_test_frameworks, runs
// under `cargo test` in QEMU). Everything here is test-only: the ring-3 probe
// programs and their thread bodies, the packaged-scenario drivers the service
// tests build on, the Testable harness, and the test cases themselves. The boot
// path and the helpers it shares with the suite (the module locators, the
// SystemManager spawn and the supervise ladder) stay in main.rs.

use super::*;
use alloc::vec::Vec;

#[path = "test_suites/applications.rs"]
mod applications;
#[path = "test_suites/boot.rs"]
mod boot;
#[path = "test_suites/dynamic.rs"]
mod dynamic;
#[path = "test_suites/hardware.rs"]
mod hardware;
#[path = "test_suites/kernel.rs"]
mod kernel;
#[path = "test_suites/platform_rows.rs"]
mod platform_rows;
#[path = "test_suites/services.rs"]
mod services;
#[path = "test_suites/volume_layout.rs"]
mod volume_layout;

// Userspace (ring 3) page layout for the test: one USER page for the program,
// one for its stack, mapped into the low half of the shared address space
// (per-process page tables / CR3 isolation are a later refinement).
use crate::memlayout::{USER_CODE_VA, USER_STACK_VA};

include!(concat!(env!("OUT_DIR"), "/library_paths.rs"));

// Kernel-thread body that runs a ring-3 program. It maps a USER code and stack
// page, copies the embedded position-independent program in, and drops to ring 3
// with its bootstrap Channel handle. The program makes a capability-gated channel
// send and a debug-write, then exits back here, where we tear the mapping down.
extern "C" fn user_thread_body(handle: u64) {
	use mem::frame::{self, PAGE_SIZE};
	let code = frame::allocate().expect("user code frame");
	let stack = frame::allocate().expect("user stack frame");
	let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
	arch::paging::map_page(USER_CODE_VA, code, flags);
	arch::paging::map_page(USER_STACK_VA, stack, flags | arch::paging::NO_EXECUTE);
	let program = arch::usermode::program_bytes();
	unsafe {
		arch::paging::copy_to_user_page(USER_CODE_VA, program);
		arch::usermode::enter(USER_CODE_VA, USER_STACK_VA + PAGE_SIZE, handle);
	}
	arch::paging::unmap_page(USER_CODE_VA);
	arch::paging::unmap_page(USER_STACK_VA);
	unsafe { frame::deallocate(code) };
	unsafe { frame::deallocate(stack) };
}

// Load the volume archive bytes and the parsed init package - the 'static modules
// every userspace scenario starts from.
fn scenario_packages() -> Result<(&'static [u8], pkg::Package<'static>), &'static str> {
	let volume = volume_package_bytes().ok_or("volume package module not found")?;
	let init = init_package_bytes().ok_or("init package module not found")?;
	let package = pkg::Package::parse(init).ok_or("init package is malformed")?;
	Ok((volume, package))
}

// Look up `name` in the volume archive and return a copy of its bytes - the file a
// scenario expects the component/client to read back.
fn volume_file(volume: &[u8], name: &[u8]) -> Result<alloc::vec::Vec<u8>, &'static str> {
	pkg::Package::parse(volume).and_then(|p| p.lookup(name).map(|b| b.to_vec())).ok_or("file missing from the volume package")
}

// Resolve a program's ELF for a test. The pinned bootstrap programs live in the init
// package; every other program resolves through the manifest-declared system-volume path.
// The returned slice borrows
// the 'static module data, so it outlives the temporary volume Package.
// Time the harness can move.
//
// Added to every architecture's tick counter in a test build. Nothing in the system distinguishes
// it from time passing - the scheduler's timed waiters are compared against the same reading - so a
// test can reach a deadline deliberately instead of waiting it out.
static CLOCK_SKEW: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

pub(crate) fn clock_skew() -> u64 {
	CLOCK_SKEW.load(core::sync::atomic::Ordering::Relaxed)
}

// Push the guest's notion of time forward. Waiters due after the jump are woken by the scheduler's
// deadline check, which runs on every pass of `run_until_idle` - so a pump after this is what
// actually delivers the wake.
// ONE BOUNDED WAIT FOR THE SUITES. What a test waits for is asked again after each `pump`, at most `rounds` times, and
// the answer is the first it gives - `None` once the bound is spent, so the assertion after it says what came. A test
// that pumped once and expected its answer failed on an emulated target whenever the service it asked was on another
// core and had not run yet; the tests that met it each grew a loop of their own - the brightness test's `peer_closed`,
// the gamepad test's helpers - and this is the one they share.
pub(crate) fn wait_for<T>(rounds: usize, pump: &mut dyn FnMut(), mut poll: impl FnMut() -> Option<T>) -> Option<T> {
	for _ in 0..rounds {
		if let Some(value) = poll() {
			return Some(value);
		}
		pump();
	}
	poll()
}

// Whether `holds` came to hold within the bound.
pub(crate) fn wait_until(rounds: usize, pump: &mut dyn FnMut(), mut holds: impl FnMut() -> bool) -> bool {
	wait_for(rounds, pump, || holds().then_some(())).is_some()
}

pub(crate) fn advance_clock(ticks: u64) {
	CLOCK_SKEW.fetch_add(ticks, core::sync::atomic::Ordering::Relaxed);
}

fn program_elf(package: &pkg::Package<'static>, volume: &'static [u8], name: &[u8]) -> Option<&'static [u8]> {
	let mut artifact: alloc::vec::Vec<u8> = name.to_vec();
	artifact.extend_from_slice(b".lsexe");
	if let Some(elf) = package.lookup(&artifact) {
		return Some(elf);
	}
	let name = core::str::from_utf8(name).ok()?;
	let path = test_program_path(name)?;
	pkg::Package::parse(volume).and_then(|p| p.lookup(path.as_bytes()))
}

// Send a tagged capability over a bootstrap channel: wrap `object` in a Capability
// carrying `rights` and send it with `payload` as the message bytes. The shared
// "hand a process one of its initial capabilities" step the scenarios repeat.
// Encode a launch context the way `base_proto`'s generated codec does: the argument string, the
// working directory, and an environment count, each little-endian length-prefixed.
//
// Hand-built because the kernel links no userspace protocol crate, which makes this the one place
// in the tree that restates the record's shape. It is written once, here, rather than at each of
// the thirteen stagings that need it - and if it ever disagrees with the schema, every governed
// tool test fails at once rather than one of them subtly.
pub(crate) fn launch_context(arguments: &[u8], cwd: &[u8]) -> alloc::vec::Vec<u8> {
	let mut out: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	for field in [arguments, cwd] {
		out.extend_from_slice(&(field.len() as u16).to_le_bytes());
		out.extend_from_slice(field);
	}
	out.extend_from_slice(&0u16.to_le_bytes()); // no environment variables
	out
}

pub(crate) fn send_cap(channel: &object::channel::Channel, payload: &[u8], object: alloc::sync::Arc<dyn object::KernelObject>, rights: object::rights::Rights) -> Result<(), &'static str> {
	let cap = object::handle::Capability::new(object, rights);
	channel.send(object::channel::Message::new(payload.to_vec(), alloc::vec![cap])).map_err(|_| "bootstrap capability send failed")
}

// THE HIBERNATION AREA'S ROOT, which the StorageService instance that mounts the system volume takes after its serve
// root - arriving carrying nothing where no image component runs, as in every harness here. Missing, that instance
// waited for it and never reported in.
pub(crate) fn send_no_hibernation(boot: &object::channel::Channel) {
	boot.send(object::channel::Message::new(b"HIBERNATION".to_vec(), alloc::vec::Vec::new())).expect("storage hibernation bootstrap");
}

// THE SUPERVISOR'S ROOT, which ProcessService takes after its serve root - it tells a request from its supervisor
// from a client's by the root it came through - and will not start without. No supervisor stands in these
// harnesses, so nobody holds the other end: a second root closing is dropped, and the service serves its clients
// as before. Missing, the service waited for it and never reported in, and every harness here that starts one
// failed with it.
pub(crate) fn send_supervise_root(boot: &object::channel::Channel) -> Result<(), &'static str> {
	use object::rights::Rights;
	let (root, _unheld) = object::channel::Channel::create();
	send_cap(boot, b"SUPERVISE", root, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER)
}

// THE MANAGER HALF OF THE DRIVER BRING-UP WIRE, for the two suites that spawn a real driver.
//
// Those suites stand in for DeviceManager while a driver comes up, so they have to speak the same
// handshake it speaks. Built from the shared crate rather than from a hand-written copy of the frame
// layout: a second copy is how the harness and the service drift, and a harness that drifts reports
// a driver broken when the protocol moved under it.
// THE CATALOGUE HALF OF PROVIDER DISCOVERY, for the suites that stand in for the supervisor while a
// service that DISCOVERS its device comes up - AudioService, and DisplayService since 2026-09-02.
//
// Those services no longer RECEIVE a device. It is handed a `provider-catalogue` connection and
// asks - `subscribe(kind)` for what is published and a stream of what appears later, then `open` on
// one of them for a connection to serve. So a harness standing in for the supervisor has to answer
// that conversation, and it answers through the GENERATED encoders for the reason `send_frame` uses
// the driver protocol's own: a hand-written copy of a wire format is how a harness and a service
// drift, and a drifted harness reports a service broken when the protocol moved under it.
//
// One provider, published before the subscription arrives, which is the ordinary shape: the device
// was bound during the boot and the service starts afterwards.
fn serve_provider_catalogue(server: &object::channel::Channel, kind: device_proto::generated::liber::device::v1::ProviderKind, provider: alloc::sync::Arc<dyn object::KernelObject>) -> Result<(), &'static str> {
	use device_proto::codec as wire;
	use device_proto::generated::liber::device::v1 as device;
	use object::channel::{Channel, Message};
	use object::handle::Capability;
	use object::rights::Rights;
	let info = device::ProviderInfo { kind, bus: 0, dev: 4, func: 0, binding_generation: 1, slot: 0, provider_generation: 1, name: alloc::string::String::new().into(), live: true, platform: None };

	// 1. THE SUBSCRIPTION. The reply is the correlation number and one handle - the stream - and
	//    nothing else; the client checks exactly that.
	let request = server.recv().map_err(|_| "no subscribe request")?;
	let corr = subscribe_correlation(&request.bytes).ok_or("the subscribe request did not decode")?;
	let (stream_server, stream_client) = Channel::create();
	let mut reply = alloc::vec::Vec::new();
	reply.extend_from_slice(&corr.to_le_bytes());
	server.send(Message::new(reply, alloc::vec![Capability::new(stream_client, Rights::ALL)])).map_err(|_| "the subscribe reply was refused")?;

	// 2. THE SNAPSHOT, AS THE STREAM'S FIRST FRAME. This IDL's streams open from a snapshot, so
	//    "what is published now" and "what appears later" are one channel and there is no second
	//    step for a publication to be lost in.
	let mut frame = [0u8; 64];
	let mut frame_handles = wire::Handles::new();
	let len = device::provider_catalogue::subscribe_frame(0, &info, &mut frame, &mut frame_handles).ok_or("the provider frame did not encode")?;
	stream_server.send(Message::new(frame[..len].to_vec(), alloc::vec::Vec::new())).map_err(|_| "the provider frame was refused")?;
	// The server end stays alive for the life of the test: a stream whose sender is dropped closes,
	// and the service would read that as the catalogue going away.
	core::mem::forget(stream_server);

	// AND THE SERVICE IS LET RUN, because the next request does not exist until it has read that
	// frame. `recv` here does not block - it answers "nothing yet" - so without this the open below
	// would be asked for before the service had any reason to make it.
	sched::run_until_idle();

	// 3. THE CONNECTION. `Ok(handle)` is a discriminant, the handle's index, and the handle itself.
	let request = server.recv().map_err(|_| "no open request")?;
	let corr = subscribe_correlation(&request.bytes).ok_or("the open request did not decode")?;
	let mut reply = alloc::vec::Vec::new();
	reply.extend_from_slice(&corr.to_le_bytes());
	reply.push(1);
	reply.extend_from_slice(&0u32.to_le_bytes());
	server.send(Message::new(reply, alloc::vec![Capability::new(provider, Rights::ALL)])).map_err(|_| "the open reply was refused")?;
	Ok(())
}

// THE SAME CONVERSATION FOR A KIND THIS MACHINE HAS NOTHING OF: a subscription, answered, with an
// empty snapshot behind it.
//
// A service that asks for two kinds - InputService asks for `input` and for `pointer` - blocks on the
// second `subscribe` until something answers it, whether or not the machine has one. Answering with a
// stream and no frames is what "there is nothing of that kind here" looks like on this interface, and
// it is the state a zero handle used to be.
fn serve_provider_catalogue_empty(server: &object::channel::Channel) -> Result<(), &'static str> {
	use object::channel::{Channel, Message};
	use object::handle::Capability;
	use object::rights::Rights;
	// WAITED FOR, NOT ASSUMED TO BE THERE. This is the SECOND subscription a service makes, and the
	// service has to be let run between the first one's reply and this request - `recv` here answers
	// "nothing yet" rather than blocking, so asking once reads the gap rather than the message.
	let mut request = None;
	for _ in 0..64 {
		if let Ok(message) = server.recv() {
			request = Some(message);
			break;
		}
		sched::run_until_idle();
	}
	let request = request.ok_or("no subscribe request")?;
	let corr = subscribe_correlation(&request.bytes).ok_or("the subscribe request did not decode")?;
	let (stream_server, stream_client) = Channel::create();
	let mut reply = alloc::vec::Vec::new();
	reply.extend_from_slice(&corr.to_le_bytes());
	server.send(Message::new(reply, alloc::vec![Capability::new(stream_client, Rights::ALL)])).map_err(|_| "the subscribe reply was refused")?;
	// The sender stays alive for the life of the test: a stream whose sender is dropped CLOSES, and a
	// service would read that as the catalogue going away rather than as an empty kind.
	core::mem::forget(stream_server);
	sched::run_until_idle();
	Ok(())
}

// The correlation number every request on this interface carries, behind its opcode. Read rather
// than assumed, because a client numbers its own calls and a harness answering with the wrong number
// is a client that hangs.
fn subscribe_correlation(bytes: &[u8]) -> Option<u32> {
	if bytes.len() < 6 {
		return None;
	}
	Some(u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]))
}

fn send_frame(channel: &object::channel::Channel, opcode: driver_protocol::Opcode, generation: u64, payload: &[u8], object: Option<alloc::sync::Arc<dyn object::KernelObject>>, rights: object::rights::Rights) -> Result<(), &'static str> {
	let header = driver_protocol::Header { version: driver_protocol::VERSION, opcode, generation, payload_len: payload.len() as u32 };
	// ALLOC-OK: `#[cfg(test)]`, one frame per handoff.
	let mut bytes = header.encode().to_vec();
	bytes.extend_from_slice(payload);
	let caps = match object {
		Some(object) => alloc::vec![object::handle::Capability::new(object, rights)],
		None => alloc::vec::Vec::new(),
	};
	channel.send(object::channel::Message::new(bytes, caps)).map_err(|_| "bring-up frame send failed")
}

// A `BIND` naming the device and how many resources follow.
fn send_bind(channel: &object::channel::Channel, info: &abi::DeviceInfo, generation: u64, resource_count: u16) -> Result<(), &'static str> {
	let mut payload = [0u8; driver_protocol::MAX_PAYLOAD];
	let len = driver_protocol::encode_bind(info, resource_count, &mut payload);
	send_frame(channel, driver_protocol::Opcode::Bind, generation, &payload[..len], None, object::rights::Rights::NONE)
}

// One `RESOURCE`, carrying one capability and saying which kind it is.
fn send_resource(channel: &object::channel::Channel, kind: driver_protocol::ResourceKind, generation: u64, object: alloc::sync::Arc<dyn object::KernelObject>, rights: object::rights::Rights) -> Result<(), &'static str> {
	let mut payload = [0u8; driver_protocol::U16_PAYLOAD_LEN];
	driver_protocol::encode_u16(kind as u16, &mut payload);
	send_frame(channel, driver_protocol::Opcode::Resource, generation, &payload, Some(object), rights)
}

// Read the driver's half of the handshake: its offers, then its terminal frame.
//
// Answers with every provider it offered, by kind, or None if it reported a failure or its channel
// closed. Offers are held here until the terminal frame for the same reason DeviceManager holds
// them: a driver that dies half way through announcing itself announces nothing.
//
// A frame carrying a generation that is not this binding's is DROPPED. There is one binding per test
// here, so it can only come from a process that should no longer be speaking.
/// One publication a driver offered in its bind handshake.
///
/// WHAT A PUBLICATION IS, AND NOT ONLY WHAT IT CARRIES: the kind says which contract it speaks, the
/// token is the publisher's own name for it - which is what a `CONNECT` has to name - and the NAME
/// is how two publications of one kind are told apart.
struct Offer {
	kind: u16,
	token: u16,
	name: alloc::vec::Vec<u8>,
	object: alloc::sync::Arc<dyn object::KernelObject>,
}

fn recv_offers(channel: &object::channel::Channel, generation: u64) -> Option<alloc::vec::Vec<Offer>> {
	// ALLOC-OK: `#[cfg(test)]`, bounded by `MAX_INITIAL_OFFERS`.
	let mut offers: alloc::vec::Vec<Offer> = alloc::vec::Vec::new();
	loop {
		let message = channel.recv().ok()?;
		let Ok(header) = driver_protocol::Header::decode(&message.bytes) else { continue };
		if header.generation != generation {
			continue;
		}
		match header.opcode {
			driver_protocol::Opcode::Offer => {
				// THE TOKEN IS KEPT BESIDE THE KIND. It is the publisher's own name for the
				// publication, and a harness standing in for DeviceManager needs it for the same
				// reason the manager does: a `CONNECT` names WHICH publication the endpoint it
				// carries is a connection to, and a provider whose contract begins with the driver
				// speaking first - a NIC leading with its MAC - is only reachable that way.
				// AND THE NAME BESIDE BOTH, because a kind does not tell two publications of one
				// kind apart and this machine can carry several: two serial ports on one composite
				// adapter both publish `console-bytes`, and a harness that dropped the name could
				// only ever reach the first of them.
				if let (Ok((kind, token, name)), Some(cap)) = (driver_protocol::decode_offer(header.payload(&message.bytes)), message.caps.first()) {
					offers.push(Offer { kind, token, name: name.to_vec(), object: cap.object() });
				}
			}
			driver_protocol::Opcode::Ready => return Some(offers),
			driver_protocol::Opcode::Failed => return None,
			_ => {}
		}
	}
}

// The provider of one kind out of what a handshake offered.
fn offer_of(offers: &[Offer], kind: u16) -> Option<alloc::sync::Arc<dyn object::KernelObject>> {
	offers.iter().find(|offer| offer.kind == kind).map(|offer| offer.object.clone())
}

// The nth provider of one kind out of what a handshake offered.
//
// A DRIVER MAY PUBLISH TWO OF ONE KIND and the catalogue's whole reason for carrying a token is that
// they have to be told apart. The xHCI controller publishes two block providers - a Bulk-Only stick
// and a UAS target, two devices with two transports - so a harness that asked for "the block one"
// would be asking a question with two answers.
fn nth_offer_of(offers: &[Offer], kind: u16, index: usize) -> Option<alloc::sync::Arc<dyn object::KernelObject>> {
	offers.iter().filter(|offer| offer.kind == kind).map(|offer| offer.object.clone()).nth(index)
}

// The publisher-local token one kind was offered under, which a `CONNECT` has to name.
fn offer_token_of(offers: &[Offer], kind: u16) -> Option<u16> {
	offers.iter().find(|offer| offer.kind == kind).map(|offer| offer.token)
}

/// The token of the publication with this kind AND this name.
///
/// THE NAME IS WHAT SELECTS WHEN THE KIND CANNOT. A driver may publish several providers of one
/// kind - two serial ports on one composite adapter, the UAS target's block channel beside the
/// mass-storage one - and every one of them answers the same handshake. Asking by kind alone gets
/// whichever was published first, which is a question with two right answers.
#[allow(dead_code, reason = "used by the oracles that drive a composite device, which are compiled only when their gadget is")]
fn offer_token_named(offers: &[Offer], kind: u16, name: &[u8]) -> Option<u16> {
	offers.iter().find(|offer| offer.kind == kind && offer.name == name).map(|offer| offer.token)
}

// Mint one connection to a driver's publication, the way DeviceManager mints one: a `CONNECT`
// naming the publication's token and carrying the server end of a fresh channel. The driver serves
// it beside every other consumer, and a provider that speaks first speaks on it.
fn send_connect(channel: &object::channel::Channel, generation: u64, token: u16, endpoint: alloc::sync::Arc<dyn object::KernelObject>) -> Result<(), &'static str> {
	let mut payload = [0u8; driver_protocol::U16_PAYLOAD_LEN];
	driver_protocol::encode_u16(token, &mut payload);
	send_frame(channel, driver_protocol::Opcode::Connect, generation, &payload, Some(endpoint), object::rights::Rights::ALL)
}

// The same `CONNECT`, SCOPED: a connection to ONE address or ONE line of a bus provider, which is the only kind
// DeviceManager mints to an `i2c-bus` or a `gpio-lines` publication. The scope follows the token in the frame.
fn send_scoped_connect(channel: &object::channel::Channel, generation: u64, token: u16, scope: driver_protocol::Scope, endpoint: alloc::sync::Arc<dyn object::KernelObject>) -> Result<(), &'static str> {
	let mut payload = [0u8; driver_protocol::CONNECT_PAYLOAD_MAX];
	let len = driver_protocol::encode_connect(token, scope, &mut payload);
	send_frame(channel, driver_protocol::Opcode::Connect, generation, &payload[..len], Some(endpoint), object::rights::Rights::ALL)
}

// Create a ramdisk MemoryObject from `volume`, fill it, and hand it to a service's
// bootstrap channel as "RAMDISK" + the volume's byte length, with a read+map cap.
fn send_ramdisk(channel: &object::channel::Channel, volume: &[u8]) -> Result<(), &'static str> {
	use object::rights::Rights;
	let ramdisk = object::memory_object::MemoryObject::create(volume.len()).ok_or("no memory for the ramdisk")?;
	copy_into_object(&ramdisk, volume);
	let mut msg = alloc::vec::Vec::with_capacity(7 + 8);
	msg.extend_from_slice(b"RAMDISK");
	msg.extend_from_slice(&(volume.len() as u64).to_le_bytes());
	send_cap(channel, &msg, ramdisk, Rights::READ | Rights::MAP)
}

// Create a MemoryObject from `archive`, fill it, and hand it to a process's bootstrap
// channel as "PACKAGE" + the archive's byte length, with a read+map+transfer cap - the
// rt recv_package handshake. A launcher (e.g. PermissionManager) maps it and spawns the
// programs it governs from it.
fn send_package(channel: &object::channel::Channel, archive: &[u8]) -> Result<(), &'static str> {
	use object::rights::Rights;
	let object = object::memory_object::MemoryObject::create(archive.len()).ok_or("no memory for the package")?;
	copy_into_object(&object, archive);
	let mut msg = alloc::vec::Vec::with_capacity(7 + 8);
	msg.extend_from_slice(b"PACKAGE");
	msg.extend_from_slice(&(archive.len() as u64).to_le_bytes());
	send_cap(channel, &msg, object, Rights::READ | Rights::MAP | Rights::TRANSFER)
}

// Build the storage topology and run it to completion. A MemoryObject holds
// the ramdisk volume; the StorageService process maps it and serves files over a
// service channel; a client process opens vol://system/hello.txt through the
// service, receives a shared-buffer capability to the file's bytes, maps it, and
// reports the contents back over its bootstrap channel. The kernel only brokers
// the initial capabilities - the open, the resolve, and the zero-copy read all
// happen in userspace. Returns (expected, actual): the file straight from the
// volume archive, and the bytes the client read through the service.
fn run_storage_scenario() -> Result<(alloc::vec::Vec<u8>, alloc::vec::Vec<u8>), &'static str> {
	use object::channel::Channel;
	use object::rights::Rights;

	// the volume archive backing the ramdisk, the file we expect served, and the
	// userspace programs from the init package
	let (volume, package) = scenario_packages()?;
	let expected = volume_file(volume, b"hello.txt")?;
	let service_elf = package.lookup(b"storage_service.lsexe").ok_or("storage_service.lsexe missing from the init package")?;
	let client_elf = program_elf(&package, volume, b"storage_client").ok_or("storage_client missing from the package or volume")?;

	// channels: a bootstrap per process, plus the service<->client request channel
	let (service_boot_kernel, service_boot_user) = Channel::create();
	let (client_boot_kernel, client_boot_user) = Channel::create();
	let (service_server, service_client) = Channel::create();

	// spawn the two processes with their bootstrap endpoints
	let domain = sched::root_domain();
	loader::spawn_elf_process(domain.clone(), service_elf, service_boot_user, Rights::ALL).map_err(|_| "failed to load StorageService")?;
	let _client = spawn_dynamic_test_process(domain, client_elf, client_boot_user);

	// hand the service its ramdisk (with the volume length) and its service
	// endpoint, then hand the client the other end of that service channel.
	send_ramdisk(&service_boot_kernel, volume)?;
	send_cap(&service_boot_kernel, b"SERVE", service_server, Rights::ALL)?;
	send_cap(&client_boot_kernel, b"CONNECT", service_client, Rights::ALL)?;

	// run the cooperative schedule until everyone is done, then read the result
	sched::run_until_idle();
	let result = client_boot_kernel.recv().map_err(|_| "the client reported no result")?;
	Ok((expected, result.bytes))
}

// Build the WASI topology and run it to completion. A StorageService serves the
// ramdisk volume; the wasi_host process loads the embedded Wasm component and runs
// it, and the component's only import (`liber.read`) is wired by the host to read
// the granted file vol://system/hello.txt through StorageService into the
// component's linear memory. The component has no other capability - no ambient
// authority. The host reports the bytes the component read back over its bootstrap
// channel. The kernel only brokers the initial capabilities.
//
// Returns (expected, STATUS, actual): the file straight from the volume, the status word the host
// sends ahead of the payload, and the bytes the component read. The comment here said `(expected,
// actual)` for as long as the third element has existed - which is the exact confusion the status
// was added to remove, restated in the comment above the function that removes it.
fn run_wasi_scenario() -> Result<(alloc::vec::Vec<u8>, i32, alloc::vec::Vec<u8>), &'static str> {
	let (volume, _) = scenario_packages()?;
	let expected = volume_file(volume, b"hello.txt")?;
	let run = run_wasi_scenario_on(None)?;
	Ok((expected, run.status, run.payload))
}

// What the host's report says: the status word and, when there is one, the payload after it.
//
// ONE PARSER, because the protocol has three shapes and only one of them had a test. The status is
// four little-endian bytes carrying what the component's `run` answered - a byte count when
// non-negative, one of the world's negative statuses when not - and the payload is exactly that
// many bytes of the component's memory. A refusal and a successful read of an empty file both
// produce an empty payload and are told apart ONLY by the status, which is the whole reason the
// status exists; parsing it in each test separately is how one of them comes to check the count
// against the payload length and the others do not.
pub(crate) struct WasiRun {
	pub(crate) status: i32,
	pub(crate) payload: alloc::vec::Vec<u8>,
}

fn parse_wasi_report(bytes: &[u8]) -> Result<WasiRun, &'static str> {
	if bytes.len() < 4 {
		return Err("the host's report carries a status");
	}
	let status = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
	let payload = bytes[4..].to_vec();
	// The two halves have to AGREE, and nothing checked that they did. A negative status carries no
	// payload because there is nothing the component read; a non-negative one is the count of the
	// bytes that follow. A report whose two halves disagree is a host contradicting itself, and
	// reading the payload past that point is reading whatever the mismatch left behind.
	if status < 0 && !payload.is_empty() {
		return Err("a refusal carries no payload, and this one does");
	}
	if status >= 0 && payload.len() != status as usize {
		return Err("the report's status is the length of its payload, and these disagree");
	}
	Ok(WasiRun { status, payload })
}

// The scenario, with the volume StorageService serves chosen by the caller.
//
// `None` is the real system volume - what the ordinary test runs against. `Some(archive)` hands
// StorageService a volume built for the occasion, which is how the report protocol's other two
// shapes are reachable at all: an empty `hello.txt` for the "status 0 with an empty payload" case,
// and a volume without it for the refusal. The PROGRAMS still come out of the real volume, because
// what is being varied is the data the host is granted and not the system it runs on.
fn run_wasi_scenario_on(serve: Option<&[u8]>) -> Result<WasiRun, &'static str> {
	use object::channel::Channel;
	use object::rights::Rights;

	let (volume, package) = scenario_packages()?;
	let serve = serve.unwrap_or(volume);
	let storage_elf = package.lookup(b"storage_service.lsexe").ok_or("storage_service.lsexe missing from the init package")?;
	let host_elf = program_elf(&package, volume, b"wasi_host").ok_or("wasi_host missing from the package or volume")?;

	let (storage_boot_kernel, storage_boot_user) = Channel::create();
	let (host_boot_kernel, host_boot_user) = Channel::create();
	let (service_server, service_client) = Channel::create();

	let domain = sched::root_domain();
	loader::spawn_elf_process(domain.clone(), storage_elf, storage_boot_user, Rights::ALL).map_err(|_| "failed to load StorageService")?;
	let _host = spawn_dynamic_test_process(domain, host_elf, host_boot_user);

	// storage bootstrap: the ramdisk volume and its service channel; the host gets
	// only the StorageService client - the one capability it is granted.
	send_ramdisk(&storage_boot_kernel, serve)?;
	send_cap(&storage_boot_kernel, b"SERVE", service_server, Rights::ALL)?;
	send_cap(&host_boot_kernel, b"STORAGE", service_client, Rights::ALL)?;

	sched::run_until_idle();
	let result = host_boot_kernel.recv().map_err(|_| "the host reported no result")?;
	parse_wasi_report(&result.bytes)
}

// The same scenario against a volume built for the occasion, so the report protocol's other two
// shapes are reachable.
//
// `run_wasi_scenario` has always run against the real system volume, where `hello.txt` exists and
// is non-empty - which is exactly one of the three answers the protocol can give. The two it could
// not reach are the two the status was ADDED for: a legitimate zero (an empty file) and a negative
// status (a refusal), which produce identical payloads and are told apart only by the status word.
//
// `abi::bootstrap::build_package` is the archive writer this crate already carries, so a volume can
// be assembled here without a build change. The PROGRAMS still come from the real volume; what is
// varied is only the data StorageService serves.
pub(crate) fn run_wasi_scenario_over(files: &[(&[u8], &[u8])]) -> Result<WasiRun, &'static str> {
	let archive = abi::bootstrap::build_package(files).ok_or("the fixture archive could not be built")?;
	run_wasi_scenario_on(Some(&archive))
}

// Build the powerbox topology and run it to completion. A StorageService serves
// the ramdisk volume; a file_picker holds the trusted storage client and serves the
// Picker contract; the wasi_host is given ONLY a picker client - no filesystem
// access of its own - and runs the same Wasm component. The component's read import
// now goes through the picker: `pick` (standing in for the user's choice) opens the
// chosen file (motd.txt) over StorageService and hands back that one file as a
// handle<file> capability, which the host reads into the component's memory. So a
// component with no filesystem capability reaches exactly the user-picked file and
// nothing else. The kernel only brokers the initial capabilities. Returns
// (expected, actual): the picked file straight from the volume, and what the
// component read.
fn run_powerbox_scenario() -> Result<(alloc::vec::Vec<u8>, alloc::vec::Vec<u8>), &'static str> {
	use object::channel::Channel;
	use object::rights::Rights;

	let (volume, package) = scenario_packages()?;
	let expected = volume_file(volume, b"motd.txt")?;
	let storage_elf = package.lookup(b"storage_service.lsexe").ok_or("storage_service.lsexe missing from the init package")?;
	let picker_elf = program_elf(&package, volume, b"file_picker").ok_or("file_picker missing from the package or volume")?;
	let host_elf = program_elf(&package, volume, b"wasi_host").ok_or("wasi_host missing from the package or volume")?;

	let (storage_boot_kernel, storage_boot_user) = Channel::create();
	let (picker_boot_kernel, picker_boot_user) = Channel::create();
	let (host_boot_kernel, host_boot_user) = Channel::create();
	let (storage_server, storage_client) = Channel::create();
	let (picker_server, picker_client) = Channel::create();

	let domain = sched::root_domain();
	loader::spawn_elf_process(domain.clone(), storage_elf, storage_boot_user, Rights::ALL).map_err(|_| "failed to load StorageService")?;
	let _picker = spawn_dynamic_test_process(domain.clone(), picker_elf, picker_boot_user);
	let _host = spawn_dynamic_test_process(domain, host_elf, host_boot_user);

	// StorageService: the ramdisk volume and its service channel. file_picker: the
	// trusted StorageService client and its own service channel. wasi_host: only the
	// picker client - no filesystem access of its own.
	send_ramdisk(&storage_boot_kernel, volume)?;
	send_cap(&storage_boot_kernel, b"SERVE", storage_server, Rights::ALL)?;
	send_cap(&picker_boot_kernel, b"STORAGE", storage_client, Rights::ALL)?;
	send_cap(&picker_boot_kernel, b"SERVE", picker_server, Rights::ALL)?;
	send_cap(&host_boot_kernel, b"PICKER", picker_client, Rights::ALL)?;

	sched::run_until_idle();
	let result = host_boot_kernel.recv().map_err(|_| "the host reported no result")?;
	// The same report shape as the scenario above: status first, payload after.
	if result.bytes.len() < 4 {
		return Err("the host's report carries a status");
	}
	Ok((expected, result.bytes[4..].to_vec()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PermissionScenario {
	GovernedTools,
	ScopedGrants,
}

// THE FROZEN PERMISSION FIXTURE COHORT.
//
// Twelve tests drive `run_permission_scenario`. Eleven take the same path through package parsing,
// service creation, channel topology, governed launches, pipelines and a real shell session; the
// twelfth continues into scoped graphics/audio grants. That split is about to matter - the work
// caches one result per class - and it is also the thing a reader most easily gets wrong, because
// nothing in a test's body says which class it belongs to.
//
// So the classification is written down ONCE, here, keyed by stable ID rather than by function
// name, and every consumer declares its own class in its own body. A host regression requires the
// two to be one-to-one, which is what catches a thirteenth consumer nobody classified, a map entry
// whose test was deleted, a duplicated ID and a class that drifted away from what the fixture
// actually does.
//
// Keyed by ID and not by the helper's name on purpose: "every test that calls
// `run_permission_scenario`" is a fact about today's spelling, and renaming the helper would empty
// the cohort without failing anything.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PermissionCohort {
	Base,
	Scoped,
}

pub(crate) const PERMISSION_COHORT: [(&str, PermissionCohort); 15] = [
	("kernel.applications.permission_manager_enforces_static_and_dynamic_probe_policy", PermissionCohort::Base),
	("kernel.applications.permission_manager_runs_tools_with_minimal_grants", PermissionCohort::Base),
	("kernel.applications.permission_manager_mints_scoped_application_grants", PermissionCohort::Scoped),
	("kernel.applications.a_redirection_is_a_governed_pipeline_stage_and_the_consumer_holds_no_storage", PermissionCohort::Base),
	("kernel.applications.a_migrated_stream_tool_reads_a_pipeline_the_way_it_reads_a_path", PermissionCohort::Base),
	("kernel.applications.a_consumer_that_stops_early_ends_the_pipeline_instead_of_hanging_it", PermissionCohort::Base),
	("kernel.applications.a_fan_out_stage_with_an_unwritable_destination_still_carries_the_stream", PermissionCohort::Base),
	("kernel.applications.a_typed_line_goes_through_the_real_shell_and_comes_back_as_a_pipeline", PermissionCohort::Base),
	("kernel.applications.a_command_word_on_its_own_runs_the_command", PermissionCohort::Base),
	("kernel.applications.merging_the_error_stream_sends_a_stages_diagnostics_down_its_own_edge", PermissionCohort::Base),
	("kernel.applications.a_governed_pipeline_starts_as_one_transaction_and_carries_data", PermissionCohort::Base),
	("kernel.applications.the_command_tools_run_governed_and_read_in_windows", PermissionCohort::Base),
	("kernel.applications.the_governed_kill_receives_its_session_client_and_signals_a_job", PermissionCohort::Base),
	("kernel.applications.the_governed_lsdev_receives_the_policy_endpoint_and_its_config_read_stays_aligned", PermissionCohort::Base),
	("kernel.applications.a_group_release_across_two_connections_is_refused_and_starts_nothing", PermissionCohort::Base),
];

// The marker each consumer puts in its own body. It fails IN THE GUEST on a class that disagrees
// with the map or on an ID the map does not know, so the classification cannot be wrong at runtime
// while looking right to a source scan.
// HOW MANY TIMES THE EXPENSIVE FIXTURE ACTUALLY RAN, per guest run and per class.
//
// Twelve tests drive one scenario and nothing counts how often it is built, so "eleven base setups
// and one scoped setup" is a claim about the fixture that nobody could check. The count is the
// measurement this milestone's before and after are read from, and afterwards it is the regression:
// setup reuse is a claim about a NUMBER, not about elapsed time, and timing alone cannot tell a
// cached result from a fast one.
//
// Test-only, and it is a counter and a serial line - not a telemetry protocol, not a production
// signal and not something a test may branch on.
pub(crate) static PERMISSION_BASE_SETUPS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
pub(crate) static PERMISSION_SCOPED_SETUPS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

fn record_permission_setup(cohort: PermissionCohort) {
	use core::sync::atomic::Ordering;
	let counter = match cohort {
		PermissionCohort::Base => &PERMISSION_BASE_SETUPS,
		PermissionCohort::Scoped => &PERMISSION_SCOPED_SETUPS,
	};
	let count = counter.fetch_add(1, Ordering::Relaxed) + 1;
	let label = match cohort {
		PermissionCohort::Base => "base",
		PermissionCohort::Scoped => "scoped",
	};
	crate::serial_println!("permission-fixture: {label} setup completed, {count} so far this run");
}

pub(crate) fn declare_permission_cohort(id: &str, cohort: PermissionCohort) {
	let mut found = false;
	let mut index = 0;
	while index < PERMISSION_COHORT.len() {
		let (mapped_id, mapped_cohort) = PERMISSION_COHORT[index];
		if mapped_id.as_bytes() == id.as_bytes() {
			assert!(!found, "a stable ID appears twice in PERMISSION_COHORT: {id}");
			assert!(mapped_cohort == cohort, "{id} declares a cohort its PERMISSION_COHORT entry disagrees with");
			found = true;
		}
		index += 1;
	}
	assert!(found, "{id} drives the permission fixture without a PERMISSION_COHORT entry");
}

pub(crate) struct PermissionScenarioResult {
	// What the last stage of a two-stage governed pipeline printed, and whether the broker
	// started it at all - the transaction's observable result.
	pipeline_read: alloc::vec::Vec<u8>,
	pipeline_started: bool,
	// What the terminal saw from a pipeline whose FIRST stage fails: its diagnostic must arrive
	// as itself, not relayed by the consumer, which is the difference between an error stream on
	// the terminal and one that empties into the pipe.
	diagnostic_read: alloc::vec::Vec<u8>,
	// What `redirect_in hello.txt | readln` printed. A redirection IS a pipeline stage in this
	// shell, so proving it is proving that the governed program opened the file with its own
	// `volumes` grant and pushed the bytes down an ordinary edge - and that the consumer never
	// touched storage at all.
	redirect_read: alloc::vec::Vec<u8>,
	// What `cat ::not-a-path 2>&1 | readln` printed - the diagnostic scenario with `merge-errors`
	// on the producer. The contrast with `diagnostic_read` is the whole assertion: same stages,
	// same failure, one flag, and the sentence changes which side of the pipe it comes out on.
	merged_read: alloc::vec::Vec<u8>,
	// What the three migrated-tool pipelines printed, in the order the scenario runs them:
	// `... | wc`, `... | head -n 1`, `... | tee <path> | wc`, followed by the large
	// redirected write, its exact readback and a subsequent broker-launched echo.
	stream_reads: alloc::vec::Vec<alloc::vec::Vec<u8>>,
	// What the REAL SHELL printed after one typed line - the layer every other field here skips.
	shell_read: alloc::vec::Vec<u8>,
	expected: alloc::vec::Vec<u8>,
	probe_read: alloc::vec::Vec<u8>,
	probe_summary: alloc::vec::Vec<u8>,
	date_read: alloc::vec::Vec<u8>,
	date_summary: alloc::vec::Vec<u8>,
	// What the text-processing command tools printed through the governed launch path: `pwd` from its
	// launch context alone, then `wc` and `head` over a volume file through the bounded read.
	command_read: alloc::vec::Vec<u8>,
	request_read: alloc::vec::Vec<u8>,
	request_summary: alloc::vec::Vec<u8>,
	cat_read: alloc::vec::Vec<u8>,
	ip_read: alloc::vec::Vec<u8>,
	ip_summary: alloc::vec::Vec<u8>,
	graphics_read: alloc::vec::Vec<u8>,
	graphics_start_ns: u64,
	// What the governed `kill` printed after signalling a job through the session client it was
	// granted, and the job-signal request the session stand-in received from it.
	kill_read: alloc::vec::Vec<u8>,
	kill_request: alloc::vec::Vec<u8>,
	// What the governed `lsdev --incident 0` printed, the incident request its policy endpoint
	// received, and the configuration `list` its READ-ONLY config grant made after the policy
	// endpoint went away - the read that is downstream of the policy tag and desynchronises when a
	// grant is skipped.
	lsdev_read: alloc::vec::Vec<u8>,
	lsdev_policy_request: alloc::vec::Vec<u8>,
	lsdev_config_request: alloc::vec::Vec<u8>,
	// The cross-owner refusal: two stages prepared on two connections to the REAL ProcessService,
	// a group release naming both from one of them, and the process list afterwards.
	cross_owner_release: alloc::vec::Vec<u8>,
	cross_owner_cancels: alloc::vec::Vec<bool>,
	cross_owner_listed: alloc::vec::Vec<alloc::string::String>,
}

// Build the permission topology and run it to completion. A StorageService serves
// the ramdisk volume; a ProcessService is the loading mechanism; a TimeService serves the
// wall clock; the permission_manager (PermissionManager) is given the clients it may grant
// onward - a duplicable StorageService client, a duplicable (but dead-peer) LogService
// client, and a TimeService client - plus a NetworkService client it holds but is NOT to
// grant, a ProcessService client it drives to load components, and the channel its clients
// reach it on. PermissionManager governs components through ProcessService, each under a
// typed permission manifest. Two are report-back probes: sandbox_probe (granted storage and
// log but not network - it transfers exactly those two clients and withholds the network one)
// and request_probe (granted only log, which then asks for an undeclared capability - storage
// - at runtime), recording every decision. Three tools launch on demand through its `run`
// op, each printing to a captured stdout: `date` (granted
// only time) renders the wall clock, `cat` (granted only volumes) prints a file, and `ip`
// (granted only network) renders typed interface state over a fresh client. Each
// sandboxed component reaches only its granted capabilities: sandbox_probe reads its one
// granted file vol://system/hello.txt through the storage grant and reports the bytes back;
// `date` reads the wall clock through the time grant and prints the rendered instant to its
// captured stdout; request_probe's runtime request is refused by the headless policy default
// (least privilege - an undeclared capability is never granted) and recorded as a dynamic
// denial; and `cat` prints that file through its storage grant to the forwarded stdout. The
// scoped-grant scenario also launches `imgview` over a staged image and display/input
// stand-ins, proving its acquire -> present -> focus -> key-quit -> release sequence, then
// launches `play` through a playback-only audio grant. The kernel only brokers the initial
// capabilities.
// THE FIXTURE CACHE.
//
// Twelve tests drive one expensive scenario. Eleven of them take the same path - package parsing,
// four services, the channel topology, the governed launches, the pipelines and a real shell session
// - and the twelfth continues into scoped graphics and audio grants. Building that eleven times to
// ask eleven different questions about it is the whole cost.
//
// WHAT IS SHARED IS AN ANSWER, NOT A SYSTEM. A cached result holds bytes, booleans and a duration
// and nothing else: no channel, no process, no memory object, no capability, no scheduler domain. By
// the time it is published every process the scenario started has been terminated and reaped and the
// fixture's domain has been checked back to its pre-run resource counts, so a later consumer cannot
// observe - or disturb - anything the earlier one left running. That is the difference between
// reusing setup and sharing test state, and it is why this is a cache of observations rather than a
// long-lived topology with twelve tenants.
pub(crate) enum PermissionFixture {
	Empty,
	// Some consumer is running the scenario right now. It is not a result and it is not an error;
	// it is a state a second consumer must not wait inside, because waiting here means spinning in
	// a test while the builder needs the scheduler.
	Building,
	Ready(alloc::sync::Arc<PermissionScenarioResult>),
	// The ORIGINAL diagnostic, kept verbatim and returned to every later consumer of this class. A
	// failed setup must not look like an empty observation, and it must not invite the next test to
	// try again: a second attempt after a failure is retry-shopping, and the answer it might get is
	// not evidence about anything.
	Failed(&'static str),
}

static PERMISSION_BASE_FIXTURE: sync::SpinLock<PermissionFixture> = sync::SpinLock::new(PermissionFixture::Empty);
static PERMISSION_SCOPED_FIXTURE: sync::SpinLock<PermissionFixture> = sync::SpinLock::new(PermissionFixture::Empty);

fn permission_fixture_cell(cohort: PermissionCohort) -> &'static sync::SpinLock<PermissionFixture> {
	match cohort {
		PermissionCohort::Base => &PERMISSION_BASE_FIXTURE,
		PermissionCohort::Scoped => &PERMISSION_SCOPED_FIXTURE,
	}
}

// What a consumer asks for. `Empty -> Building -> Ready|Failed`, and the expensive part happens with
// no lock held at all.
//
// `try_lock` throughout, never `lock`. `SpinLock::lock` disables interrupts and spins, and the thing
// this would be spinning for is a scenario that needs the scheduler to make progress - so a consumer
// that blocked here would deadlock the run rather than wait for it. `try_lock` restores the
// interrupt state on every failed attempt, which is what makes a retry loop safe to write.
fn permission_scenario_result(cohort: PermissionCohort) -> Result<alloc::sync::Arc<PermissionScenarioResult>, &'static str> {
	let scenario = match cohort {
		PermissionCohort::Base => PermissionScenario::GovernedTools,
		PermissionCohort::Scoped => PermissionScenario::ScopedGrants,
	};
	permission_result_from(permission_fixture_cell(cohort), || build_permission_scenario(scenario))
}

// The state machine itself, over a cell and a builder.
//
// Separated so the failure and collision regressions can drive the REAL machine on a cell of their
// own. Pointing them at the production cells instead would have them poison a class for the rest of
// the guest run - which is the documented behaviour and exactly why a test must not do it: run the
// whole suite with the injection test first and all twelve consumers would fail on an injected
// diagnostic. A regression that can only be run in isolation is one nobody runs.
fn permission_result_from(cell: &'static sync::SpinLock<PermissionFixture>, build: impl FnOnce() -> Result<PermissionScenarioResult, &'static str>) -> Result<alloc::sync::Arc<PermissionScenarioResult>, &'static str> {
	{
		let Some(mut state) = cell.try_lock() else {
			return Err("the permission fixture is locked by another consumer");
		};
		match &*state {
			PermissionFixture::Ready(result) => return Ok(result.clone()),
			PermissionFixture::Failed(diagnostic) => return Err(diagnostic),
			PermissionFixture::Building => return Err("the permission fixture is being built by another consumer"),
			PermissionFixture::Empty => *state = PermissionFixture::Building,
		}
	}

	// This consumer is the sole builder now, and it OWNS the obligation to leave `Building`: both
	// paths below publish exactly one terminal state.
	match build() {
		Ok(result) => {
			let shared = alloc::sync::Arc::new(result);
			publish_permission_fixture(cell, PermissionFixture::Ready(shared.clone()));
			Ok(shared)
		}
		Err(diagnostic) => {
			publish_permission_fixture(cell, PermissionFixture::Failed(diagnostic));
			Err(diagnostic)
		}
	}
}

// Cells the regressions own, so they never touch a class a real consumer will ask for.
static PERMISSION_INJECTED_FAILURE_FIXTURE: sync::SpinLock<PermissionFixture> = sync::SpinLock::new(PermissionFixture::Empty);
static PERMISSION_INJECTED_SCOPED_FIXTURE: sync::SpinLock<PermissionFixture> = sync::SpinLock::new(PermissionFixture::Empty);
static PERMISSION_COLLISION_FIXTURE: sync::SpinLock<PermissionFixture> = sync::SpinLock::new(PermissionFixture::Empty);

pub(crate) fn permission_fixture_injection_cell(cohort: PermissionCohort) -> &'static sync::SpinLock<PermissionFixture> {
	match cohort {
		PermissionCohort::Base => &PERMISSION_INJECTED_FAILURE_FIXTURE,
		PermissionCohort::Scoped => &PERMISSION_INJECTED_SCOPED_FIXTURE,
	}
}

pub(crate) fn permission_fixture_collision_cell() -> &'static sync::SpinLock<PermissionFixture> {
	&PERMISSION_COLLISION_FIXTURE
}

// What a regression asks for: the real machine, a cell of its own, and a builder it dictates.
pub(crate) fn permission_result_for_regression(cell: &'static sync::SpinLock<PermissionFixture>, build: impl FnOnce() -> Result<PermissionScenarioResult, &'static str>) -> Result<alloc::sync::Arc<PermissionScenarioResult>, &'static str> {
	permission_result_from(cell, build)
}

// A result carrying nothing, for a regression that is about the machine rather than the scenario.
pub(crate) fn empty_permission_result() -> PermissionScenarioResult {
	PermissionScenarioResult { pipeline_read: alloc::vec::Vec::new(), pipeline_started: false, diagnostic_read: alloc::vec::Vec::new(), redirect_read: alloc::vec::Vec::new(), merged_read: alloc::vec::Vec::new(), stream_reads: alloc::vec::Vec::new(), shell_read: alloc::vec::Vec::new(), expected: alloc::vec::Vec::new(), probe_read: alloc::vec::Vec::new(), probe_summary: alloc::vec::Vec::new(), date_read: alloc::vec::Vec::new(), date_summary: alloc::vec::Vec::new(), command_read: alloc::vec::Vec::new(), request_read: alloc::vec::Vec::new(), request_summary: alloc::vec::Vec::new(), cat_read: alloc::vec::Vec::new(), ip_read: alloc::vec::Vec::new(), ip_summary: alloc::vec::Vec::new(), graphics_read: alloc::vec::Vec::new(), graphics_start_ns: 0, kill_read: alloc::vec::Vec::new(), kill_request: alloc::vec::Vec::new(), lsdev_read: alloc::vec::Vec::new(), lsdev_policy_request: alloc::vec::Vec::new(), lsdev_config_request: alloc::vec::Vec::new(), cross_owner_release: alloc::vec::Vec::new(), cross_owner_cancels: alloc::vec::Vec::new(), cross_owner_listed: alloc::vec::Vec::new() }
}

// Leave `Building`, whatever it takes. A state machine whose builder can strand it has no terminal
// state, so this retries rather than gives up - yielding between attempts so the core it needs is
// available to whoever holds the lock, and never spinning with interrupts off, because `try_lock`
// has already restored them by the time it returns `None`.
fn publish_permission_fixture(cell: &'static sync::SpinLock<PermissionFixture>, terminal: PermissionFixture) {
	let mut terminal = Some(terminal);
	loop {
		if let Some(mut state) = cell.try_lock() {
			*state = terminal.take().expect("the terminal state is published once");
			return;
		}
		sched::yield_now();
	}
}

// The limits the fixture's own domain runs under. Generous rather than tight: this is a container to
// take down, not a resource test, and a limit hit here would be a fixture failure masquerading as a
// PermissionManager decision - the exact confusion four probe rounds were spent untangling.
const PERMISSION_FIXTURE_MEMORY: u64 = 512 * 1024 * 1024;

// One scenario, from an empty domain to a reaped one.
fn build_permission_scenario(scenario: PermissionScenario) -> Result<PermissionScenarioResult, &'static str> {
	let domain = object::domain::Domain::new(PERMISSION_FIXTURE_MEMORY, object::domain::UNLIMITED, object::domain::UNLIMITED);
	// The counts to come back to. Taken before anything is started, so what they compare against is
	// this domain's own empty state rather than a number read off somewhere else.
	let before = (domain.account().memory().used(), domain.account().handles().used(), domain.account().threads().used());
	let outcome = build_permission_scenario_in(scenario, &domain);
	// Base starts five services and retains its shell; all other cleanup bounds stay at five.
	let max_lingering = if scenario == PermissionScenario::GovernedTools { 6 } else { 5 };
	let reaped = reap_permission_fixture(&domain, before, max_lingering);
	// A SETUP FAILURE KEEPS ITS OWN DIAGNOSTIC. The teardown result only decides a run that
	// otherwise succeeded: if the scenario failed, that is what the consumer needs to be told, and
	// "and the cleanup was also unhappy" would bury it.
	match (outcome, reaped) {
		(Err(diagnostic), _) => Err(diagnostic),
		(Ok(_), Err(diagnostic)) => Err(diagnostic),
		(Ok(result), Ok(())) => Ok(result),
	}
}

// Kill the domain, pump until nothing of it is left running, and require its resource counts back.
//
// The check is the point. "The result holds no live objects" is easy to believe and easy to get
// wrong - a retained handle inside a cached observation would be invisible until some later test
// behaved strangely - so the fixture is required to prove it against counters the kernel keeps
// itself.
fn reap_permission_fixture(domain: &alloc::sync::Arc<object::domain::Domain>, before: (u64, u64, u64), max_lingering: u64) -> Result<(), &'static str> {
	domain.kill();
	// PUMP UNTIL NOTHING OF IT IS STILL RUNNING.
	//
	// The condition is every process terminated with no live thread - NOT `live_processes()` going
	// empty, which is what this first asked for and which does not happen. That list holds `Weak`s
	// and returns everything they still upgrade to, so it answers "is the Process object still
	// allocated", not "is anything still running": measured here, all four services sit at
	// `killed=true live_threads=0` forever, because a terminated process's `Arc` is still referenced
	// from outside this domain. Waiting for the list to empty is waiting for an unrelated refcount.
	//
	// Bounded, because an unbounded pump in a test is a hang with a friendly name.
	let mut rounds = 0;
	loop {
		let running: usize = domain.live_processes().iter().filter(|process| !process.is_killed() || process.live_thread_count() > 0).count();
		if running == 0 {
			break;
		}
		sched::run_until_idle();
		rounds += 1;
		if rounds > 256 {
			for process in domain.live_processes() {
				if !process.is_killed() || process.live_thread_count() > 0 {
					crate::serial_println!("permission-fixture: still running koid={} killed={} live_threads={}", object::KernelObject::header(&*process).koid(), process.is_killed(), process.live_thread_count());
				}
			}
			return Err("the permission fixture's domain still has a running process after its kill");
		}
	}
	let after = (domain.account().memory().used(), domain.account().handles().used(), domain.account().threads().used());
	// WHAT THE DOMAIN OWES BACK, AND WHAT IT CANNOT.
	//
	// Handles come back exactly, and that is the check with no excuse attached: every endpoint,
	// memory object and capability this fixture opened is closed by the time its result is
	// published, so a later consumer cannot be handed one.
	//
	// Memory and thread slots do NOT come back to zero, and the milestone's "counters against their
	// captured pre-run values" cannot be met as written. A terminated process refunds its charges in
	// `Drop`, and the four services linger as `killed=true live_threads=0` because their `Arc`s are
	// still referenced from outside this domain - so the residue is owned by a refcount this fixture
	// does not hold. Measured on this tree: 237568 bytes and 4 thread slots for 4 lingering
	// processes, handles exactly 0.
	//
	// So the bound is PER LINGERING PROCESS rather than a constant somebody once observed, which
	// keeps it a real check: a fixture that leaked a megabyte, or that left a fifth process behind,
	// still fails it.
	// WHAT THE DOMAIN OWES BACK, AND WHAT IT CANNOT.
	//
	// Handles come back exactly, and that is the check with no excuse attached: every endpoint,
	// memory object and capability this fixture opened is closed by the time its result is
	// published, so a later consumer cannot be handed one.
	//
	// Memory and thread slots do NOT come back to zero. A terminated process refunds its charges in
	// `Drop`, and the services linger as `killed=true live_threads=0` because their `Arc`s are still
	// referenced from outside this domain, so the residue is owned by a refcount this fixture does
	// not hold. The milestone's "counters against their captured pre-run values" cannot be met as
	// written, and this is the strongest bound that is true instead.
	//
	// THE BOUND IS A CONSTANT, not the number of processes that happen to be left. It was
	// `lingering * RESIDUE`, computed from the count measured after the run - so a sixth process
	// raised its own allowance and the check could not fail on one, while the comment beside it
	// claimed it could. Each caller supplies its fixed setup bound: six for the five-service
	// base scenario plus its shell; five for scoped grants and the unchanged fault/resolved
	// fixtures. The allowance never depends on the measured count.
	let lingering = domain.live_processes().len() as u64;
	const RESIDUE_BYTES_PER_PROCESS: u64 = 128 * 1024;
	if lingering > max_lingering {
		return Err("the permission fixture left more terminated processes behind than it starts");
	}
	if after.1 != before.1 {
		return Err("the permission fixture's domain did not give back its handles");
	}
	if after.0 > before.0 + max_lingering * RESIDUE_BYTES_PER_PROCESS {
		return Err("the permission fixture's domain kept more memory than its terminated processes account for");
	}
	if after.2 > before.2 + max_lingering {
		return Err("the permission fixture's domain kept more thread slots than its terminated processes account for");
	}
	Ok(())
}

fn build_permission_scenario_in(scenario: PermissionScenario, fixture_domain: &alloc::sync::Arc<object::domain::Domain>) -> Result<PermissionScenarioResult, &'static str> {
	use object::channel::{Channel, Message};
	use object::memory_object::MemoryObject;
	use object::process::Process;
	use object::rights::Rights;

	let (volume, package) = scenario_packages()?;
	let init = init_package_bytes().ok_or("init package module not found")?;
	let expected = volume_file(volume, b"hello.txt")?;
	let storage_elf = package.lookup(b"storage_service.lsexe").ok_or("storage_service.lsexe missing from the init package")?;
	let process_elf = package.lookup(b"process_service.lsexe").ok_or("process_service.lsexe missing from the init package")?;
	let time_elf = program_elf(&package, volume, b"time_service").ok_or("time_service missing from the package or volume")?;
	let pm_elf = program_elf(&package, volume, b"permission_manager").ok_or("permission_manager missing from the package or volume")?;

	let (storage_boot_kernel, storage_boot_user) = Channel::create();
	let (process_boot_kernel, process_boot_user) = Channel::create();
	let (time_boot_kernel, time_boot_user) = Channel::create();
	let (pm_boot_kernel, pm_boot_user) = Channel::create();
	let (storage_server, storage_client) = Channel::create();
	let (process_server, process_client) = Channel::create();
	let (time_server, time_client) = Channel::create();
	let (perm_server, perm_client) = Channel::create();
	// The shell's own client to the manager. A handle to the same endpoint, which is only safe
	// because the shell runs at the very end of this scenario, after the test has finished asking
	// its own questions - two holders of one reply queue is the hazard `volume.connect` exists for.
	let perm_client_for_shell = perm_client.clone();
	// The manager's log grant: a real, duplicable client whose service peer is dropped, so
	// the sandboxed probe's best-effort log emit fails fast instead of blocking (no
	// LogService runs in this scenario). The capability is still granted and audited.
	let (log_server, log_client) = Channel::create();
	core::mem::drop(log_server);
	// The manager's network capability: held, but never granted to the probe.
	let (net_server, net_client) = Channel::create();
	// TimeService's own network client: a real, dead-peer client whose service peer is
	// dropped, so its best-effort SNTP discipline fails fast (PeerClosed) instead of
	// blocking on a reply that never comes (no NetworkService runs in this scenario). It
	// still serves the RTC-seeded wall clock to the governed `date` command.
	let (time_net_server, time_net_client) = Channel::create();
	core::mem::drop(time_net_server);
	// The manager's config and device capabilities: LIVE stand-ins whose server ends this test
	// holds, because the governed `lsdev` below is granted both and its bootstrap reads them by
	// position. The manager mints each grant as a fresh sub-connection through the reserved CONNECT
	// request, so what arrives here is a CONNECT to answer with a channel of this test's choosing -
	// which is how the test then sees exactly what `lsdev` asks each grant. (They were dead-peer
	// clients until the `lsdev` fixture was added; nothing else in this scenario reaches them.)
	let (config_server, config_client) = Channel::create();
	let (device_server, device_client) = Channel::create();
	// The operator's device-policy endpoint, granted to `lsdev` as a narrowed duplicate of this
	// client - so the policy request `lsdev` makes arrives HERE, on the server end the test keeps.
	let (device_policy_server, device_policy_client) = Channel::create();
	// VT 1's SessionService, granted to the governed `kill` the same way: the job-signal request
	// it makes through the grant arrives on this server end, and the test answers as the session.
	let (session_server, session_client) = Channel::create();
	let (audio_server, audio_client) = Channel::create();
	core::mem::drop(audio_server);
	let (resource_server, resource_client) = Channel::create();
	core::mem::drop(resource_server);
	// The manager's grantable process capability: a real, dead-peer ProcessService connection
	// (distinct from the live ProcessService it drives as the launch mechanism below), held but
	// never granted to the governed components here.
	let (process_grant_server, process_grant_client) = Channel::create();
	core::mem::drop(process_grant_server);
	// The manager's grantable supervisor capability: a real, dead-peer ServiceManager admin
	// channel, held but never granted to the governed components here (the `stop` command,
	// which would receive a narrowed copy, is not among them).
	let (supervisor_server, supervisor_client) = Channel::create();
	core::mem::drop(supervisor_server);
	// The manager's grantable volume capabilities: the four non-system volume StorageService
	// clients (media / iso / udf / usb) it bundles with the system storage client under the
	// `volumes` capability. Base serves writable media for its redirection round trip; Scoped
	// keeps the original dead-peer media client, as do the other three volumes in both scenarios.
	let (storage_media_server, storage_media_client) = Channel::create();
	let storage_media_server = if scenario == PermissionScenario::GovernedTools {
		Some(storage_media_server)
	} else {
		core::mem::drop(storage_media_server);
		None
	};
	let (storage_iso_server, storage_iso_client) = Channel::create();
	core::mem::drop(storage_iso_server);
	let (storage_udf_server, storage_udf_client) = Channel::create();
	core::mem::drop(storage_udf_server);
	let (storage_usb_server, storage_usb_client) = Channel::create();
	core::mem::drop(storage_usb_server);
	// The manager's grantable services capability: a real, dead-peer ServiceManager status
	// channel, held but never granted to the governed components here (the `lssvc` command,
	// which would receive a narrowed copy, is not among them).
	let (services_server, services_client) = Channel::create();
	core::mem::drop(services_server);
	// The manager's grantable usb capability: a real, dead-peer xHCI bus query channel,
	// held but never granted to the governed components here (the `lsusb` command, which
	// would receive a narrowed copy, is not among them).
	let (usb_server, usb_client) = Channel::create();
	core::mem::drop(usb_server);
	let (display_admin_server, display_admin_client) = Channel::create();
	let (input_admin_server, input_admin_client) = Channel::create();
	let (audio_admin_server, audio_admin_client) = Channel::create();
	let (_display_scope_server, display_scope_client) = Channel::create();
	let (_input_scope_server, input_scope_client) = Channel::create();
	let (_audio_scope_server, audio_scope_client) = Channel::create();

	// EVERY PROCESS THIS SCENARIO STARTS LANDS IN ONE DOMAIN OF ITS OWN, which is what
	// makes the fixture takeable-down as a unit. It used to spawn into the root domain, where its
	// services and governed tools were indistinguishable from everything else the guest was running
	// and could only be left behind.
	//
	// Nothing has to enumerate the indirect ones: `sys_process_create` with no explicit domain uses
	// the CALLER'S, so ProcessService - itself started here - creates the governed tools and the
	// real shell inside this domain too, however many levels down the request came from.
	let domain = fixture_domain.clone();
	loader::spawn_elf_process(domain.clone(), storage_elf, storage_boot_user, Rights::ALL).map_err(|_| "failed to load StorageService")?;
	loader::spawn_elf_process(domain.clone(), process_elf, process_boot_user, Rights::ALL).map_err(|_| "failed to load ProcessService")?;
	let _time = spawn_dynamic_test_process(domain.clone(), time_elf, time_boot_user);
	let _permission_manager = spawn_dynamic_test_process(domain.clone(), pm_elf, pm_boot_user);

	// Keep the read-only system archive. The redirect tools accept the media volume; Base's
	// extra StorageService serves a real FAT filesystem in this same reaped fixture Domain.
	// Reuse the storage tests' sector map and block responder, pumped only by the new sequence.
	let mut writable_media = if let Some(server) = storage_media_server {
		let image = fat16_image(&[], false);
		let capacity = image.len() as u64;
		let mut disk = alloc::collections::BTreeMap::new();
		for (lba, chunk) in image.chunks(512).enumerate() {
			let mut sector = alloc::vec![0u8; 512];
			sector[..chunk.len()].copy_from_slice(chunk);
			disk.insert(lba as u64, sector);
		}
		let (boot, boot_user) = Channel::create();
		let (block, block_user) = Channel::create();
		loader::spawn_elf_process(domain.clone(), storage_elf, boot_user, Rights::ALL).map_err(|_| "failed to load media StorageService")?;
		send_cap(&boot, b"FATBLOCK", block_user, Rights::ALL)?;
		send_cap(&boot, b"SERVE", server, Rights::ALL)?;
		Some((boot, block, disk, capacity))
	} else {
		None
	};

	// StorageService: the ramdisk volume and its service channel.
	send_ramdisk(&storage_boot_kernel, volume)?;
	send_cap(&storage_boot_kernel, b"SERVE", storage_server, Rights::ALL)?;

	// ProcessService: the init package (the bring-up fallback) and its service channel,
	// plus a StorageService client so it loads the components PermissionManager governs
	// from the system volume's bin/ - the loading mechanism, kept separate
	// from the granting policy. The client is a duplicate of the manager's storage
	// connection; the cooperative schedule serializes the reads, so sharing it is safe.
	send_package(&process_boot_kernel, init)?;
	// The development registry channel. ProcessService receives it unconditionally, so it must be
	// sent even here where nothing will ever answer on it: an absent one blocks that service in
	// its bootstrap, and every launch after it waits on a reply that cannot come.
	let (registry_server, registry_client) = Channel::create();
	core::mem::drop(registry_server);
	send_cap(&process_boot_kernel, b"STORAGE", storage_client.clone(), Rights::ALL)?;
	send_cap(&process_boot_kernel, b"REGISTRY", registry_client, Rights::ALL)?;
	// A SECOND CLIENT FOR THE SHELL, taken here where the pair is made. The shell drives every
	// governed launch through PermissionManager and never through this, but its bootstrap requires
	// one: a shell without a process client fails before it prints a prompt.
	let process_client_for_shell = process_client.clone();
	send_cap(&process_boot_kernel, b"SERVE", process_server, Rights::ALL)?;
	send_supervise_root(&process_boot_kernel)?;

	// TimeService: its (dead-peer) network client and its service channel. It seeds its
	// wall clock from the RTC and serves it; the governed `date` command reads it through
	// the grant PermissionManager hands on.
	send_cap(&time_boot_kernel, b"NET", time_net_client, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER)?;
	send_cap(&time_boot_kernel, b"SERVE", time_server, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER)?;

	// PermissionManager: the grantable clients (storage + log, both duplicable, and time, plus
	// dead-peer config / device / audio / resource / process-grant / supervisor / media-iso-udf
	// storage it holds but does not grant here), a network client it withholds, the ProcessService
	// client it drives to load the components, and the channel its clients reach it on. The order
	// matches PermissionManager's receive order. (The grantable permission capability is not sent:
	// the manager mints that self-connection itself.)
	let shell_storage_client = storage_client.clone();
	send_cap(&pm_boot_kernel, b"STORAGE", storage_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"LOG", log_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"NETWORK", net_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"TIME", time_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"CONFIG", config_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"DEVICE", device_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"DEVPOLICY", device_policy_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"SESSION", session_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"AUDIO", audio_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"DISPLAY_ADMIN", display_admin_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"INPUT_ADMIN", input_admin_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"AUDIO_ADMIN", audio_admin_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"RESOURCE", resource_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"PROCESS_GRANT", process_grant_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"SUPERVISOR", supervisor_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"STORAGE_MEDIA", storage_media_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"STORAGE_ISO", storage_iso_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"STORAGE_UDF", storage_udf_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"STORAGE_USB", storage_usb_client, Rights::ALL)?;
	// Neither scenario serves RAM or TMP; writable media uses its existing named slot above.
	for tag in [b"STORAGE_RAM", b"STORAGE_TMP"] {
		pm_boot_kernel.send(Message::new(tag.to_vec(), alloc::vec::Vec::new())).map_err(|_| "could not hand PermissionManager a memory volume slot")?;
	}
	send_cap(&pm_boot_kernel, b"SERVICES", services_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"USBBUS", usb_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"PROCESS", process_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"SERVE", perm_server, Rights::ALL)?;
	// END the run, the way the supervisor does. PermissionManager takes its capabilities by name
	// out of a set read up to this terminator, so without it the manager waits for a message that
	// never comes and does nothing at all - which is how this harness first failed after that
	// migration. Being a hand-written third sender of a handshake is exactly why the ordered
	// version of it kept drifting.
	pm_boot_kernel.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).map_err(|_| "could not end PermissionManager's bootstrap")?;

	sched::run_until_idle();
	let open_request = net_server.recv().map_err(|_| "PermissionManager did not request a fresh NetworkService client")?;

	if open_request.bytes.len() != 6 || le_u16(&open_request.bytes, 0) != 6 {
		return Err("PermissionManager sent an invalid NetworkService open request");
	}
	let (tool_net_server, tool_net_client) = Channel::create();
	let mut open_reply = alloc::vec::Vec::new();
	open_reply.extend_from_slice(&open_request.bytes[2..6]);
	open_reply.push(1);
	open_reply.extend_from_slice(&0u32.to_le_bytes());
	send_cap(&net_server, &open_reply, tool_net_client, Rights::ALL)?;
	sched::run_until_idle();
	let info_request = tool_net_server.recv().map_err(|_| "governed ip did not query its fresh NetworkService client")?;
	if info_request.bytes.len() != 6 || le_u16(&info_request.bytes, 0) != 1 {
		return Err("governed ip sent an invalid NetworkService info request");
	}
	// THE GENERATED ENCODER, NOT A HAND-WRITTEN COPY OF THE WIRE FORMAT. This stands in for
	// NetworkService so a governed `ip` has something to query, and the bytes it answers with are
	// the same bytes the real service would produce - which is the only way this harness cannot
	// drift from the contract it is imitating.
	let mut info_reply = alloc::vec::Vec::new();
	info_reply.extend_from_slice(&info_request.bytes[2..6]);
	info_reply.push(1);
	info_reply.extend_from_slice(&network_info_reply());
	tool_net_server.send(Message::new(info_reply, alloc::vec::Vec::new())).map_err(|_| "could not answer governed ip NetworkService request")?;
	sched::run_until_idle();

	// A two-stage pipeline through the SAME broker: `echo` writes into the edge and `readln`
	// reads it back out, so this proves the transaction end to end - both stages authorized,
	// the edge allocated by the broker, the stages released together, and data actually
	// crossing from one to the other. `readln` prefixes each line it reads with `in> `, so
	// the reply distinguishes "the consumer read the producer's bytes" from "the producer's
	// bytes reached the terminal directly".
	let (pipeline_read_end, pipeline_write_end) = Channel::create();
	let mut pipeline_request: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	pipeline_request.extend_from_slice(&4u16.to_le_bytes());
	pipeline_request.extend_from_slice(&0u32.to_le_bytes());
	pipeline_request.extend_from_slice(&2u16.to_le_bytes());
	for (name, args) in [(&b"echo"[..], &b"hello"[..]), (&b"readln"[..], &b""[..])] {
		for value in [name, args] {
			pipeline_request.extend_from_slice(&(value.len() as u16).to_le_bytes());
			pipeline_request.extend_from_slice(value);
		}
		// `merge-errors`: this stage's diagnostics go to the terminal, the ordinary case.
		pipeline_request.push(0);
	}
	pipeline_request.extend_from_slice(&(b"vol://system".len() as u16).to_le_bytes());
	pipeline_request.extend_from_slice(b"vol://system");
	pipeline_request.extend_from_slice(&0u16.to_le_bytes()); // an empty environment
	pipeline_request.extend_from_slice(&0u32.to_le_bytes());
	send_cap(&perm_client, &pipeline_request, pipeline_write_end, Rights::ALL)?;
	sched::run_until_idle();
	let pipeline_reply = perm_client.recv().map_err(|_| "PermissionManager did not answer the pipeline request")?;
	let pipeline_started: bool = pipeline_reply.bytes.len() >= 5 && pipeline_reply.bytes[4] != 0;
	// Drained rather than read once: `readln` prints its prefix and the line it read as two
	// separate writes, so the consumer's output arrives as two messages. Reading one and
	// comparing would fail on an otherwise working pipeline.
	let mut pipeline_read: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	if pipeline_started {
		for _ in 0..8 {
			sched::run_until_idle();
			match pipeline_read_end.recv() {
				Ok(message) => pipeline_read.extend_from_slice(&message.bytes),
				Err(_) => break,
			}
		}
	}
	// REDIRECTION AS A PIPELINE STAGE, end to end through the broker.
	//
	// `cat < hello.txt` is `redirect_in hello.txt | cat` after the shell expands it, and this drives
	// the expansion's product directly: `redirect_in hello.txt | readln`. What it proves is the
	// whole design - `redirect_in` was authorized against its own manifest, opened the file with the
	// `volumes` grant that manifest gives it, and pushed the bytes down an edge the broker
	// allocated, while the consumer holds no storage capability of any kind and reads a stream.
	//
	// `readln` prefixes each line with `in> `, which is what tells "the consumer read the file's
	// bytes" from "the bytes reached the terminal some other way".
	let (redirect_read_end, redirect_write_end) = Channel::create();
	let mut redirect_request: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	redirect_request.extend_from_slice(&4u16.to_le_bytes());
	redirect_request.extend_from_slice(&2u32.to_le_bytes());
	redirect_request.extend_from_slice(&2u16.to_le_bytes());
	for (name, args) in [(&b"redirect_in"[..], &b"hello.txt"[..]), (&b"readln"[..], &b""[..])] {
		for value in [name, args] {
			redirect_request.extend_from_slice(&(value.len() as u16).to_le_bytes());
			redirect_request.extend_from_slice(value);
		}
		// `merge-errors`: this stage's diagnostics go to the terminal, the ordinary case.
		redirect_request.push(0);
	}
	redirect_request.extend_from_slice(&(b"vol://system".len() as u16).to_le_bytes());
	redirect_request.extend_from_slice(b"vol://system");
	redirect_request.extend_from_slice(&0u16.to_le_bytes());
	redirect_request.extend_from_slice(&0u32.to_le_bytes());
	send_cap(&perm_client, &redirect_request, redirect_write_end, Rights::ALL)?;
	sched::run_until_idle();
	let _ = perm_client.recv();
	let mut redirect_read: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	for _ in 0..8 {
		sched::run_until_idle();
		match redirect_read_end.recv() {
			Ok(message) => redirect_read.extend_from_slice(&message.bytes),
			Err(_) => break,
		}
	}

	// A pipeline whose PRODUCER fails: its diagnostic belongs on the terminal, not in the pipe.
	//
	// `cat` refuses a path no volume can name and says so. Every stage but the last writes into an
	// edge, so without an error endpoint that sentence goes to stdout - the edge - and `readln`
	// reads it as input and echoes it behind its own `in> ` prefix. With one, the terminal sees the
	// message itself and the pipe carries nothing.
	let (diagnostic_read_end, diagnostic_write_end) = Channel::create();
	let mut diagnostic_request: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	diagnostic_request.extend_from_slice(&4u16.to_le_bytes());
	diagnostic_request.extend_from_slice(&1u32.to_le_bytes());
	diagnostic_request.extend_from_slice(&2u16.to_le_bytes());
	for (name, args) in [(&b"cat"[..], &b"::not-a-path"[..]), (&b"readln"[..], &b""[..])] {
		for value in [name, args] {
			diagnostic_request.extend_from_slice(&(value.len() as u16).to_le_bytes());
			diagnostic_request.extend_from_slice(value);
		}
		// `merge-errors`: this stage's diagnostics go to the terminal, the ordinary case.
		diagnostic_request.push(0);
	}
	diagnostic_request.extend_from_slice(&(b"vol://system".len() as u16).to_le_bytes());
	diagnostic_request.extend_from_slice(b"vol://system");
	diagnostic_request.extend_from_slice(&0u16.to_le_bytes());
	diagnostic_request.extend_from_slice(&0u32.to_le_bytes());
	send_cap(&perm_client, &diagnostic_request, diagnostic_write_end, Rights::ALL)?;
	sched::run_until_idle();
	let _ = perm_client.recv();
	let mut diagnostic_read: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	for _ in 0..16 {
		sched::run_until_idle();
		match diagnostic_read_end.recv() {
			Ok(message) => diagnostic_read.extend_from_slice(&message.bytes),
			Err(_) => break,
		}
	}

	// THE SAME LINE WITH `2>&1`, which is the previous scenario with one byte of the request flipped.
	//
	// That is the point of it. `cat ::not-a-path | readln` above proves the diagnostic reaches the
	// terminal and NOT the pipe; this is the identical request, the identical stages, the identical
	// failure - and `merge-errors` set on the producer. The sentence now arrives at the consumer,
	// behind `readln`'s `in> ` prefix, which is the prefix that distinguishes "read as input" from
	// "printed to the terminal".
	//
	// AND IT COULD NOT HAVE BEEN A STAGE. Every other redirection expands into a program because it
	// names a file, and a file is authority somebody has to be granted. This one names the stage's
	// own output edge - a handle the broker allocates inside this very transaction, which the shell
	// never sees and cannot pass. So it travels as a flag on the record and the broker duplicates
	// the handle it just made, which is what this exercises.
	let (merged_read_end, merged_write_end) = Channel::create();
	let mut merged_request: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	merged_request.extend_from_slice(&4u16.to_le_bytes());
	merged_request.extend_from_slice(&3u32.to_le_bytes());
	merged_request.extend_from_slice(&2u16.to_le_bytes());
	for (name, args, merge) in [(&b"cat"[..], &b"::not-a-path"[..], 1u8), (&b"readln"[..], &b""[..], 0u8)] {
		for value in [name, args] {
			merged_request.extend_from_slice(&(value.len() as u16).to_le_bytes());
			merged_request.extend_from_slice(value);
		}
		merged_request.push(merge);
	}
	merged_request.extend_from_slice(&(b"vol://system".len() as u16).to_le_bytes());
	merged_request.extend_from_slice(b"vol://system");
	merged_request.extend_from_slice(&0u16.to_le_bytes());
	merged_request.extend_from_slice(&0u32.to_le_bytes());
	send_cap(&perm_client, &merged_request, merged_write_end, Rights::ALL)?;
	sched::run_until_idle();
	let _ = perm_client.recv();
	let mut merged_read: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	for _ in 0..16 {
		sched::run_until_idle();
		match merged_read_end.recv() {
			Ok(message) => merged_read.extend_from_slice(&message.bytes),
			Err(_) => break,
		}
	}

	// THE MIGRATED STREAM TOOLS, reading a pipeline instead of a path.
	//
	// This is what the migration is FOR, and each of the three asks a different question.
	//
	// `redirect_in motd.txt | wc` - a tool that was given no path at all counts the bytes that
	// arrived on its input. `motd.txt` has two lines, so a leading "2" says it counted the whole
	// stream: a `wc` that read nothing would print zeros and one that lost a window would print one.
	//
	// `redirect_in motd.txt | head -n 1` - the early-closing consumer this milestone asks for.
	// `head` stops after one line and drops its source, which closes the read end; the producer
	// learns at its next write. Nothing in `head` does that explicitly - it falls out of owning the
	// endpoint - so what this really pins is that the pipeline ENDS rather than hanging with a
	// producer blocked on a consumer that is gone.
	//
	// `redirect_in motd.txt | tee <path> | wc` - the fan-out, on a scenario whose volume is a
	// read-only archive. So the destination CANNOT be opened, which makes this the test for the
	// decision `tee` documents: a destination that fails is reported and abandoned, and the stream
	// the rest of the line is built on carries on. `wc` still counts two lines.
	let mut stream_reads: alloc::vec::Vec<alloc::vec::Vec<u8>> = alloc::vec::Vec::new();
	for (correlation, stages) in [
		(4u32, &[(&b"redirect_in"[..], &b"motd.txt"[..]), (&b"tee"[..], &b"teed.txt"[..]), (&b"wc"[..], &b""[..])][..]),
		(5u32, &[(&b"redirect_in"[..], &b"motd.txt"[..]), (&b"head"[..], &b"-n 1"[..])][..]),
		(6u32, &[(&b"redirect_in"[..], &b"motd.txt"[..]), (&b"wc"[..], &b""[..])][..]),
	] {
		let (read_end, write_end) = Channel::create();
		let mut request: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
		request.extend_from_slice(&4u16.to_le_bytes());
		request.extend_from_slice(&correlation.to_le_bytes());
		request.extend_from_slice(&(stages.len() as u16).to_le_bytes());
		for (name, args) in stages {
			for value in [name, args] {
				request.extend_from_slice(&(value.len() as u16).to_le_bytes());
				request.extend_from_slice(value);
			}
			request.push(0);
		}
		request.extend_from_slice(&(b"vol://system".len() as u16).to_le_bytes());
		request.extend_from_slice(b"vol://system");
		request.extend_from_slice(&0u16.to_le_bytes());
		request.extend_from_slice(&0u32.to_le_bytes());
		send_cap(&perm_client, &request, write_end, Rights::ALL)?;
		sched::run_until_idle();
		let _ = perm_client.recv();
		let mut read: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
		for _ in 0..16 {
			sched::run_until_idle();
			match read_end.recv() {
				Ok(message) => read.extend_from_slice(&message.bytes),
				Err(_) => break,
			}
		}
		stream_reads.push(read);
	}

	if scenario == PermissionScenario::GovernedTools {
		// The independent Bluetooth gate creates this exact payload before its OPP send. The
		// complete pipeline request exceeds the old 512-byte receive buffer. Write through the
		// real broker and redirect_out, then read through a fresh governed pipeline after the
		// writer has committed; a successful launch alone does not prove the bytes were stored.
		if program_elf(&package, volume, b"redirect_out").is_none() {
			return Err("redirect_out is not staged in the volume");
		}
		let large_payload = b"independent-opp-payload-".repeat(48);
		for (correlation, stages) in [
			(7u32, &[(&b"echo"[..], large_payload.as_slice()), (&b"redirect_out"[..], &b"vol://media/bt-oracle-out.txt"[..])][..]),
			(8u32, &[(&b"redirect_in"[..], &b"vol://media/bt-oracle-out.txt"[..])][..]),
			(9u32, &[(&b"echo"[..], &b"permission-manager-still-serving"[..])][..]),
		] {
			let (read_end, write_end) = Channel::create();
			let request = permission_pipeline_request(correlation, stages);
			send_cap(&perm_client, &request, write_end, Rights::ALL)?;
			sched::run_until_idle();
			let reply = perm_client.recv().map_err(|_| "PermissionManager did not answer the large-redirection sequence")?;
			if reply.bytes.get(4) != Some(&1) || le_u32(&reply.bytes, 0) != correlation {
				return Err("PermissionManager refused the large-redirection sequence");
			}
			let group = reply.caps.first().ok_or("the redirection sequence has no process group")?.object().into_any_arc().downcast::<object::process_group::ProcessGroup>().map_err(|_| "the redirection sequence returned no process group")?;
			let mut read = alloc::vec::Vec::new();
			let mut records = [None; 2];
			for _ in 0..256 {
				sched::run_until_idle();
				if let Some((_, block, disk, capacity)) = &mut writable_media {
					pump_block_stand_in(block, disk, *capacity);
				}
				while let Ok(message) = read_end.recv() {
					read.extend_from_slice(&message.bytes);
				}
				// The exit flag precedes publication of the group's completion record.
				if group.finished() && group.records_into(&mut records) == stages.len() && records[..stages.len()].iter().all(Option::is_some) {
					break;
				}
			}
			if !group.finished() {
				return Err("the large-redirection sequence did not finish");
			}
			// A last write may have arrived between the drain above and the completed exit.
			while let Ok(message) = read_end.recv() {
				read.extend_from_slice(&message.bytes);
			}
			if group.records_into(&mut records) != stages.len() || records[..stages.len()].iter().any(|record| !matches!(record, Some(record) if record.state == syscall::PROC_STATE_STOPPED && record.completion_valid == 1 && record.completion == 0)) {
				return Err("a large-redirection stage did not exit successfully");
			}
			stream_reads.push(read);
		}
		// Losing this manager used to close all three minting roots and take those services
		// down with it. These stand-in peers must remain live after the real launch/readback.
		if display_admin_server.is_peer_closed() || input_admin_server.is_peer_closed() || audio_admin_server.is_peer_closed() {
			return Err("the large-redirection sequence closed a service minting root");
		}
	}

	// The text-processing command tools, through the same governed path as everything else.
	//
	// `pwd` holds NO capability: its answer comes from the launch context, so this is the one
	// launch here that proves a tool can be useful with nothing granted at all. `wc` and `head`
	// hold the volume bundle and read `hello.txt` through the bounded `volume.read` - the window
	// path, not `open`, which is the difference between a tool that streams and one that maps.
	// EACH ONE IS STAGED WHERE THE LAUNCHER WILL LOOK. Asserted before any of them is launched,
	// because a tool that is not in the volume is refused by PermissionManager with the same reply
	// as one that is refused by policy - and because the coverage model reads these lookups to know
	// what this test reaches.
	for staged in [
		program_elf(&package, volume, b"pwd"),
		program_elf(&package, volume, b"wc"),
		program_elf(&package, volume, b"head"),
		program_elf(&package, volume, b"tail"),
		program_elf(&package, volume, b"hexdump"),
		program_elf(&package, volume, b"which"),
		program_elf(&package, volume, b"grep"),
		program_elf(&package, volume, b"sort"),
		program_elf(&package, volume, b"cut"),
	] {
		if staged.is_none() {
			return Err("a text-processing command tool is not staged in the volume");
		}
	}
	let mut command_read: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	for (index, (name, args)) in [
		(&b"pwd"[..], &b""[..]),
		(&b"wc"[..], &b"hello.txt"[..]),
		(&b"head"[..], &b"-n 1 hello.txt"[..]),
		(&b"tail"[..], &b"-n 1 hello.txt"[..]),
		(&b"hexdump"[..], &b"-n 4 hello.txt"[..]),
		(&b"which"[..], &b"cat"[..]),
		(&b"find"[..], &b"vol://system --name hello.txt"[..]),
		(&b"grep"[..], &b"-c e hello.txt"[..]),
		(&b"sort"[..], &b"hello.txt"[..]),
		(&b"cut"[..], &b"-c 1-3 hello.txt"[..]),
		// NO DIRECTORY-WALKING TOOL IS IN THIS LIST, and the reason is the harness rather than the
		// tools: a listing is a sub-channel the storage service pumps between passes, and
		// `run_until_idle` returns while that is still in flight - so a governed `ls` prints
		// nothing here either, which is how this was told apart from a defect in the walker.
		// `tree` and `find` are covered by the walker's own bounds instead.
	]
	.iter()
	.enumerate()
	{
		let (output, stdout) = Channel::create();
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&3u16.to_le_bytes());
		request.extend_from_slice(&(0x101 + index as u32).to_le_bytes());
		for value in [*name, *args, &b"vol://system"[..]] {
			request.extend_from_slice(&(value.len() as u16).to_le_bytes());
			request.extend_from_slice(value);
		}
		// ONE VARIABLE: `PATH`, which is what `which` resolves through. It is the whole environment
		// because this is the only field any of these tools reads, and an empty one is what every
		// other launch in this scenario sends.
		request.extend_from_slice(&1u16.to_le_bytes());
		for value in [&b"PATH"[..], &b"vol://system/bin"[..]] {
			request.extend_from_slice(&(value.len() as u16).to_le_bytes());
			request.extend_from_slice(value);
		}
		request.extend_from_slice(&0u32.to_le_bytes());
		send_cap(&perm_client, &request, stdout, Rights::ALL)?;
		sched::run_until_idle();
		let reply = perm_client.recv().map_err(|_| "PermissionManager did not answer a command tool run")?;
		if reply.bytes.len() < 5 || reply.bytes[4] == 0 {
			return Err("PermissionManager refused a text-processing command tool");
		}
		// A tool writes its answer in as many messages as it likes, AND a tool that walks a
		// directory does not produce its first message on the first pass: a listing is a
		// sub-channel the storage service pumps between passes, and `run_until_idle` returns while
		// that is still in flight. So this pumps a fixed number of times and takes what arrives
		// rather than stopping at the first empty receive - which is what made `find` and `tree`
		// look like tools that printed nothing.
		for _ in 0..256 {
			sched::run_until_idle();
			while let Ok(message) = output.recv() {
				command_read.extend_from_slice(&message.bytes);
			}
		}
	}

	// THE GOVERNED `kill`, WHICH RECEIVES A SESSION CLIENT AND SIGNALS A JOB WITH IT.
	//
	// `kill` is granted exactly `session`, reads that one grant by name, and asks the session to
	// signal a job by id - it never holds the job's Process handle. This test IS the session: the
	// grant the manager hands `kill` is a duplicate of the client whose server end is
	// `session_server`, so the job-signal request arrives here, is answered as the session would
	// answer it, and what `kill` prints afterwards is the proof that the grant was live and
	// correctly tagged. A `kill` that received nothing under `SESSION` says "no session" and exits.
	let (kill_output, kill_stdout) = Channel::create();
	send_cap(&perm_client, &permission_run_request(0x201, b"kill", b"--kill 1"), kill_stdout, Rights::ALL)?;
	sched::run_until_idle();
	let kill_reply = perm_client.recv().map_err(|_| "PermissionManager did not answer the kill run")?;
	if kill_reply.bytes.len() < 5 || kill_reply.bytes[4] == 0 {
		return Err("PermissionManager refused the governed kill");
	}
	let kill_request = session_server.recv().map_err(|_| "the governed kill made no job-signal request through its session grant")?;
	// The reply the session gives: the job as it looks afterwards. Encoded as `job-info`.
	let mut kill_answer: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	kill_answer.extend_from_slice(&kill_request.bytes[2..6]);
	kill_answer.push(1);
	kill_answer.extend_from_slice(&1u32.to_le_bytes());
	kill_answer.extend_from_slice(&(b"sleep".len() as u16).to_le_bytes());
	kill_answer.extend_from_slice(b"sleep");
	kill_answer.push(0);
	kill_answer.push(0);
	session_server.send(Message::new(kill_answer, alloc::vec::Vec::new())).map_err(|_| "could not answer the governed kill's job-signal request")?;
	let mut kill_read: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	for _ in 0..16 {
		sched::run_until_idle();
		while let Ok(message) = kill_output.recv() {
			kill_read.extend_from_slice(&message.bytes);
		}
	}

	// THE GOVERNED `lsdev`, WHICH RECEIVES THE POLICY ENDPOINT AND WHOSE CONFIG READ STAYS ALIGNED.
	//
	// `lsdev` reads three grants by position - `DEVICE`, `DEVPOLICY`, `CONFIG` - and a manager that
	// skipped the middle one would hand it the configuration client under the policy tag, which is
	// exactly how this defect presented: every operator verb answered "no device-policy authority"
	// while the read that came after it took the wrong message. `--incident 0` is the verb that
	// exercises BOTH halves: it asks the policy endpoint first, and when that endpoint does not
	// answer it falls back to a configuration read for the persisted copy. So the policy request
	// arriving here proves the second grant was delivered under the right tag, and the config
	// request arriving on the config connection AFTERWARDS proves the third was still aligned.
	//
	// The device and config grants are fresh sub-connections the manager mints with CONNECT on the
	// held clients, whose server ends this test holds - so each mint is answered here with a channel
	// the test keeps the other end of. The config connection is SEALED by the manager before it is
	// handed over (a status tool gets a read, never a write), and the seal is answered here too.
	let (lsdev_output, lsdev_stdout) = Channel::create();
	send_cap(&perm_client, &permission_run_request(0x202, b"lsdev", b"--incident 0"), lsdev_stdout, Rights::ALL)?;
	sched::run_until_idle();
	let device_mint = device_server.recv().map_err(|_| "PermissionManager did not mint a device sub-connection for lsdev")?;
	if device_mint.bytes.len() != 2 || le_u16(&device_mint.bytes, 0) != abi::CONNECT_OP {
		return Err("PermissionManager sent something other than CONNECT to mint lsdev's device grant");
	}
	let (lsdev_device_server, lsdev_device_client) = Channel::create();
	send_cap(&device_server, &[], lsdev_device_client, Rights::ALL)?;
	sched::run_until_idle();
	let config_mint = config_server.recv().map_err(|_| "PermissionManager did not mint a config sub-connection for lsdev")?;
	if config_mint.bytes.len() != 2 || le_u16(&config_mint.bytes, 0) != abi::CONNECT_OP {
		return Err("PermissionManager sent something other than CONNECT to mint lsdev's config grant");
	}
	let (lsdev_config_server, lsdev_config_client) = Channel::create();
	send_cap(&config_server, &[], lsdev_config_client, Rights::ALL)?;
	sched::run_until_idle();
	let seal = lsdev_config_server.recv().map_err(|_| "PermissionManager did not seal lsdev's configuration grant")?;
	if seal.bytes.len() < 6 || le_u16(&seal.bytes, 0) != 5 {
		return Err("PermissionManager's first request on lsdev's config grant was not a seal");
	}
	lsdev_config_server.send(Message::new([&seal.bytes[2..6], &[1u8]].concat(), alloc::vec::Vec::new())).map_err(|_| "could not answer the seal")?;
	sched::run_until_idle();
	let lsdev_reply = perm_client.recv().map_err(|_| "PermissionManager did not answer the lsdev run")?;
	if lsdev_reply.bytes.len() < 5 || lsdev_reply.bytes[4] == 0 {
		return Err("PermissionManager refused the governed lsdev");
	}
	// `lsdev` asks the policy endpoint for the incident. The endpoint GOES AWAY without answering -
	// which is the case the fallback exists for, DeviceManager being gone - and the request it made
	// is kept as the proof the grant reached it.
	let lsdev_policy_request = device_policy_server.recv().map_err(|_| "the governed lsdev made no request on its device-policy grant")?;
	core::mem::drop(device_policy_server);
	sched::run_until_idle();
	// The fallback resolves the row through the device grant first; a `not-found` there sends it
	// to the configuration listing, which is the read this fixture is about.
	let lookup = lsdev_device_server.recv().map_err(|_| "lsdev did not ask its device grant to resolve the row")?;
	if lookup.bytes.len() < 6 {
		return Err("lsdev's device request is malformed");
	}
	lsdev_device_server.send(Message::new([&lookup.bytes[2..6], &[0u8, 1u8]].concat(), alloc::vec::Vec::new())).map_err(|_| "could not answer lsdev's device lookup")?;
	sched::run_until_idle();
	let lsdev_config_request = lsdev_config_server.recv().map_err(|_| "lsdev made no configuration read after its policy endpoint went away - the CONFIG grant was not where lsdev expected it")?;
	if lsdev_config_request.bytes.len() >= 6 {
		// An empty tree: nothing is stored, which is the answer `lsdev` then reports.
		lsdev_config_server.send(Message::new([&lsdev_config_request.bytes[2..6], &[1u8], &0u16.to_le_bytes()].concat(), alloc::vec::Vec::new())).map_err(|_| "could not answer lsdev's configuration read")?;
	}
	let mut lsdev_read: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	for _ in 0..16 {
		sched::run_until_idle();
		while let Ok(message) = lsdev_output.recv() {
			lsdev_read.extend_from_slice(&message.bytes);
		}
	}

	// A GROUP RELEASE ACROSS TWO CONNECTIONS IS REFUSED, against the REAL ProcessService.
	//
	// The manager prepares, seals and group-releases a pipeline on ONE connection, and this is the
	// negative that makes that a rule rather than a habit: two independent connections are two
	// owners, and a group release that names a launch prepared on the other one is refused with
	// nothing started - the prepared launches are then cancelled by their owners and the process
	// list shows neither ever ran. Driven here with the shell's client to the service, which the
	// manager is not using at this moment.
	let mint_connection = |root: &Channel| -> Result<alloc::sync::Arc<Channel>, &'static str> {
		root.send(Message::new(abi::CONNECT_OP.to_le_bytes().to_vec(), alloc::vec::Vec::new())).map_err(|_| "could not ask ProcessService for a connection")?;
		sched::run_until_idle();
		let minted = root.recv().map_err(|_| "ProcessService did not answer CONNECT")?;
		minted.caps.first().ok_or("ProcessService's CONNECT reply carried no channel")?.object().into_any_arc().downcast::<Channel>().map_err(|_| "ProcessService's CONNECT reply was not a channel")
	};
	let owner_a = mint_connection(&process_client_for_shell)?;
	let owner_b = mint_connection(&process_client_for_shell)?;
	let prepare_on = |owner: &Channel, corr: u32, name: &[u8]| -> Result<u64, &'static str> {
		let (_manager_side, child_side) = Channel::create();
		let mut request: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
		request.extend_from_slice(&6u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(name.len() as u16).to_le_bytes());
		request.extend_from_slice(name);
		request.extend_from_slice(&0u32.to_le_bytes());
		send_cap(owner, &request, child_side, Rights::ALL)?;
		sched::run_until_idle();
		let reply = owner.recv().map_err(|_| "ProcessService did not answer a prepare")?;
		if reply.bytes.len() < 17 || reply.bytes[4] != 1 {
			return Err("ProcessService refused a prepare this fixture needs");
		}
		Ok(le_u64(&reply.bytes, 9))
	};
	let koid_a = prepare_on(&owner_a, 0x301, b"echo")?;
	let koid_b = prepare_on(&owner_b, 0x302, b"readln")?;
	let mut group_release: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	group_release.extend_from_slice(&8u16.to_le_bytes());
	group_release.extend_from_slice(&0x303u32.to_le_bytes());
	group_release.extend_from_slice(&2u16.to_le_bytes());
	group_release.extend_from_slice(&koid_a.to_le_bytes());
	group_release.extend_from_slice(&koid_b.to_le_bytes());
	owner_a.send(Message::new(group_release, alloc::vec::Vec::new())).map_err(|_| "could not send the cross-owner group release")?;
	sched::run_until_idle();
	let cross_owner_release = owner_a.recv().map_err(|_| "ProcessService did not answer the cross-owner group release")?.bytes;
	let cancel_on = |owner: &Channel, corr: u32, koid: u64| -> Result<bool, &'static str> {
		let mut request: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
		request.extend_from_slice(&9u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&koid.to_le_bytes());
		owner.send(Message::new(request, alloc::vec::Vec::new())).map_err(|_| "could not send a cancel")?;
		sched::run_until_idle();
		let reply = owner.recv().map_err(|_| "ProcessService did not answer a cancel")?;
		Ok(reply.bytes.len() >= 6 && reply.bytes[4] == 1 && reply.bytes[5] == 1)
	};
	let cross_owner_cancels: alloc::vec::Vec<bool> = alloc::vec![cancel_on(&owner_a, 0x304, koid_a)?, cancel_on(&owner_b, 0x305, koid_b)?];
	core::mem::drop(owner_a);
	core::mem::drop(owner_b);
	sched::run_until_idle();
	process_client_for_shell.send(Message::new([2u16.to_le_bytes().as_slice(), &0x306u32.to_le_bytes()].concat(), alloc::vec::Vec::new())).map_err(|_| "could not ask ProcessService for its list")?;
	sched::run_until_idle();
	let listed = process_client_for_shell.recv().map_err(|_| "ProcessService did not answer the list")?;
	let cross_owner_listed: alloc::vec::Vec<alloc::string::String> = process_list_names(&listed.bytes);

	// PermissionManager reports its "online" line, then each governed component's proof and
	// decisions summary: the bytes sandbox_probe read through its one granted storage
	// capability and its summary, the instant `date` printed through its one granted time
	// capability and its summary, then request_probe's verdict on its runtime request for an
	// undeclared capability and its summary (which marks that refused request as dynamic) -
	// exactly which capabilities each component was and was not given - and finally the bytes
	// the on-demand `cat` tool printed through its storage grant to the forwarded stdout.
	let _online = pm_boot_kernel.recv().map_err(|_| "PermissionManager reported nothing")?;
	let probe_read = pm_boot_kernel.recv().map_err(|_| "PermissionManager reported no sandbox read-back")?;
	let probe_summary = pm_boot_kernel.recv().map_err(|_| "PermissionManager reported no sandbox decisions summary")?;
	let date_read = pm_boot_kernel.recv().map_err(|_| "PermissionManager reported no date read-back")?;
	let date_summary = pm_boot_kernel.recv().map_err(|_| "PermissionManager reported no date decisions summary")?;
	let request_read = pm_boot_kernel.recv().map_err(|_| "PermissionManager reported no dynamic-request verdict")?;
	let request_summary = pm_boot_kernel.recv().map_err(|_| "PermissionManager reported no dynamic-request decisions summary")?;
	let cat_read = pm_boot_kernel.recv().map_err(|_| "PermissionManager reported no cat output")?;
	let ip_read = pm_boot_kernel.recv().map_err(|_| "PermissionManager reported no ip output")?;
	let ip_summary = pm_boot_kernel.recv().map_err(|_| "PermissionManager reported no ip decisions summary")?;
	// THE SHELL ITSELF, driven by a typed line - the one layer the rest of this scenario skips.
	//
	// Every pipeline above is a hand-written request to PermissionManager, which is the transaction
	// and not the shell: the parse, the redirection expansion, the launch and the status report are
	// the half above it, and the defects found in this milestone lived there. So this spawns the
	// real `shell` binary against the services already running here, types one line at its console
	// and reads what comes back.
	//
	// LAST IN THE SCENARIO on purpose. The shell needs a client to PermissionManager, and this test
	// holds the only one; a second handle to the same endpoint is a second holder of one reply
	// queue, which is the exact hazard `volume.connect` was added to end. Running the shell after
	// the test has finished asking its own questions means the two never overlap.
	let shell_read: alloc::vec::Vec<u8> = {
		let shell_elf = program_elf(&package, volume, b"shell").ok_or("shell in the package or volume")?;
		let (shell_boot_kernel, shell_boot_user) = Channel::create();
		// One full-duplex channel, because that is what a console IS to a shell: it prints to the
		// same endpoint it reads keystrokes from. The test holds the other end and plays the
		// terminal.
		let (terminal, shell_console) = Channel::create();
		let (_terminal_control, shell_control) = Channel::create();
		// Required at bootstrap and unused by anything typed here. A dead peer is the honest stand-in:
		// the net builtins would report the service unavailable, which is true.
		let (_dead_net, shell_net) = Channel::create();
		// THE SHELL BELONGS TO THE FIXTURE TOO. It was spawned into the root domain
		// while the comment above the services claimed everything this scenario starts lands in the
		// fixture's own - true of the tools, which ProcessService creates and which therefore
		// inherit the caller's domain, and not true of this one, which the test starts itself. So
		// the one process the milestone names explicitly was the one the teardown never reached: not
		// killed with the group, not counted in the leak check, and still running afterwards.
		let _shell = spawn_dynamic_test_process(domain.clone(), shell_elf, shell_boot_user);
		send_cap(&shell_boot_kernel, b"STORAGE", shell_storage_client, Rights::ALL)?;
		send_cap(&shell_boot_kernel, b"PROCESS", process_client_for_shell, Rights::ALL)?;
		send_cap(&shell_boot_kernel, b"NET", shell_net, Rights::ALL)?;
		send_cap(&shell_boot_kernel, b"PERM", perm_client_for_shell, Rights::ALL)?;
		send_cap(&shell_boot_kernel, b"CONSOLE", shell_console, Rights::ALL)?;
		send_cap(&shell_boot_kernel, b"CONTROL", shell_control, Rights::ALL)?;
		shell_boot_kernel.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).map_err(|_| "could not end the shell's bootstrap")?;
		sched::run_until_idle();
		// WHAT THE SHELL SAID ON ITS BOOTSTRAP, kept for the failure message. A shell that could not
		// start writes the reason there and exits, and without this a missing capability looks
		// exactly like a shell that ran and printed nothing.
		let mut announced: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
		while let Ok(message) = shell_boot_kernel.recv() {
			announced.extend_from_slice(&message.bytes);
			sched::run_until_idle();
		}
		// The banner and the first prompt, discarded: what this test is about is what comes back
		// AFTER the line, and leaving the greeting in the buffer would let a test pass on it.
		while terminal.recv().is_ok() {
			sched::run_until_idle();
		}
		// THE LINES, EACH AS ONE MESSAGE, which is what a line discipline delivers: the shell's read
		// loop takes a whole submitted line including its newline. Everything they print is
		// concatenated, because what each one proves is a distinct string in the output and the
		// order they arrive in is the order they were typed.
		//
		// Together they are the forms this milestone added, at the layer a person reaches them:
		//   - a two-stage pipeline of a redirection and a migrated tool, which is the whole chain;
		//   - `<` and `>` in one line, whose destination is a read-only archive here, so what it
		//     proves is that the refusal reaches the terminal rather than the pipe;
		//   - `2>&1`, folding a failing stage's diagnostic into the stream so `wc` counts it;
		//   - three lines the grammar refuses, each of which used to be RUN as an ordinary command:
		//     an unsupported descriptor, a state-mutating builtin in a pipeline, and a redirection
		//     target that expanded to nothing.
		let mut read: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
		for line in [
			&b"redirect_in motd.txt | wc\n"[..],
			&b"cat < motd.txt > copied.txt\n"[..],
			&b"cat ::not-a-path 2>&1 | wc\n"[..],
			&b"cat 3>&1\n"[..],
			&b"cd x | grep y\n"[..],
			&b"cat < $NOTHING\n"[..],
			// THE TEXT-PROCESSING TOOLS, at the layer a person reaches them. `watch` and `less`
			// own the terminal while they run, so they are not typed here - a test that took the
			// alternate screen would be reading its own redraws. `tee` is the one of the three that
			// composes, and this is it in the shape it is for: a producer, a copy to a file, and a
			// consumer that still sees the stream.
			&b"redirect_in motd.txt | tee teed.txt | wc\n"[..],
			// THE COMMAND WORD ON ITS OWN. An argument-taking tool matched only `name <rest>`, so a
			// line that was just the name fell past every shape to "unknown command" - about a name
			// in the shell's own table, help and completion. `which` is typed rather than `lico`
			// because the interactive shapes take the terminal and this test would then be reading
			// its own redraws; both shapes ask the same matcher, and it is the matcher that was
			// wrong. What is asserted is that it LAUNCHED - the tool's own usage line - and not
			// merely that a particular error went missing.
			&b"which\n"[..],
		] {
			terminal.send(Message::new(line.to_vec(), alloc::vec::Vec::new())).map_err(|_| "could not type at the shell")?;
			for _ in 0..24 {
				sched::run_until_idle();
				match terminal.recv() {
					Ok(message) => read.extend_from_slice(&message.bytes),
					Err(_) => continue,
				}
			}
		}
		if read.is_empty() {
			read.extend_from_slice(b"<the shell printed nothing; its bootstrap said: ");
			read.extend_from_slice(&announced);
			read.extend_from_slice(b">");
		}
		read
	};

	if scenario != PermissionScenario::ScopedGrants {
		record_permission_setup(PermissionCohort::Base);
		return Ok(PermissionScenarioResult { pipeline_read: pipeline_read.clone(), pipeline_started, diagnostic_read: diagnostic_read.clone(), redirect_read: redirect_read.clone(), merged_read: merged_read.clone(), stream_reads: stream_reads.clone(), shell_read: shell_read.clone(), expected, probe_read: probe_read.bytes, probe_summary: probe_summary.bytes, date_read: date_read.bytes, date_summary: date_summary.bytes, command_read: command_read.clone(), request_read: request_read.bytes, request_summary: request_summary.bytes, cat_read: cat_read.bytes, ip_read: ip_read.bytes, ip_summary: ip_summary.bytes, graphics_read: alloc::vec::Vec::new(), graphics_start_ns: 0, kill_read, kill_request: kill_request.bytes, lsdev_read, lsdev_policy_request: lsdev_policy_request.bytes, lsdev_config_request: lsdev_config_request.bytes, cross_owner_release, cross_owner_cancels, cross_owner_listed });
	}

	// Prequeue one successful admin mint on each private connection. PermissionManager's
	// generated clients all start at correlation id 0; DisplayService additionally receives
	// the exact Process handle in the bind request queued at `display_admin_server`.
	let admin_reply = |channel: &Channel, capability: alloc::sync::Arc<dyn object::KernelObject>, corr: u32| -> Result<(), &'static str> {
		let mut bytes = alloc::vec::Vec::new();
		bytes.extend_from_slice(&corr.to_le_bytes());
		bytes.push(1);
		bytes.extend_from_slice(&0u32.to_le_bytes());
		send_cap(channel, &bytes, capability, Rights::ALL)
	};
	admin_reply(&display_admin_server, display_scope_client, 0)?;
	admin_reply(&input_admin_server, input_scope_client, 0)?;
	admin_reply(&audio_admin_server, audio_scope_client, 0)?;

	let (graphics_output, graphics_stdout) = Channel::create();
	let mut run = alloc::vec::Vec::new();
	run.extend_from_slice(&3u16.to_le_bytes());
	run.extend_from_slice(&0u32.to_le_bytes());
	for value in [&b"graphics_probe"[..], &b""[..], &b"vol://system"[..]] {
		run.extend_from_slice(&(value.len() as u16).to_le_bytes());
		run.extend_from_slice(value);
	}
	run.extend_from_slice(&0u16.to_le_bytes()); // an empty environment
	run.extend_from_slice(&0u32.to_le_bytes());
	let graphics_start = arch::tsc::now();
	send_cap(&perm_client, &run, graphics_stdout, Rights::ALL)?;
	sched::run_until_idle();
	let run_reply = perm_client.recv().map_err(|_| "PermissionManager did not answer graphics_probe run")?;
	// A REFUSAL IS ALSO AN OBSERVATION. Whether the manager starts `graphics_probe` at
	// all is one of the decisions `permission_manager_mints_scoped_application_grants` exists to
	// assert, and this used to return Err - so every focused mutation of the scoped mint made the
	// SCENARIO fail and the test's own assertions were never reached. A mint that comes back empty
	// makes the manager refuse the launch, which is precisely the case the test must be able to
	// see. A malformed reply is still a fixture failure: that is the transport, not a decision.
	if run_reply.bytes.len() < 5 {
		return Err("PermissionManager's graphics_probe run reply is malformed");
	}
	let graphics_started = run_reply.bytes[4] != 0;
	// AN EMPTY READ IS AN OBSERVATION, NOT A FIXTURE FAILURE.
	//
	// This was `?` with `map_err`, so a `graphics_probe` whose scoped grants were incomplete failed
	// the SCENARIO - and `permission_manager_mints_scoped_application_grants`, whose entire job is
	// to assert what those grants are, never reached its own assertion. A focused mutation that
	// narrowed the display grant was therefore invisible to the one test that exists to catch it:
	// the helper judged first and reported a broken fixture. The bytes the probe did or did not
	// send are what the test is entitled to judge, so they are carried out rather than ruled on.
	let graphics_read = if graphics_started { graphics_output.recv().map(|message| message.bytes).unwrap_or_default() } else { alloc::vec::Vec::new() };
	let graphics_start_ns = arch::tsc::cycles_to_ns(arch::tsc::now().wrapping_sub(graphics_start));
	crate::serial_println!("app-start-perf: graphics_probe={}ns", graphics_start_ns);

	// Launch the real image viewer through the same governed path. Each scoped grant uses a
	// fresh generated admin client, so its correlation id starts at zero; their server ends
	// are the focused stand-ins below, so the test observes the exact app-side protocol.
	let (view_display_server, view_display_client) = Channel::create();
	let (view_input_server, view_input_client) = Channel::create();
	admin_reply(&display_admin_server, view_display_client, 0)?;
	admin_reply(&input_admin_server, view_input_client, 0)?;
	let (view_output, view_stdout) = Channel::create();
	let mut view_run = alloc::vec::Vec::new();
	view_run.extend_from_slice(&3u16.to_le_bytes());
	view_run.extend_from_slice(&1u32.to_le_bytes());
	for value in [&b"imgview"[..], &b"vol://system/wallpapers/logo.webp"[..], &b"vol://system"[..]] {
		view_run.extend_from_slice(&(value.len() as u16).to_le_bytes());
		view_run.extend_from_slice(value);
	}
	view_run.extend_from_slice(&0u16.to_le_bytes()); // an empty environment
	view_run.extend_from_slice(&0u32.to_le_bytes());
	send_cap(&perm_client, &view_run, view_stdout, Rights::ALL)?;
	sched::run_until_idle();
	let view_reply = perm_client.recv().map_err(|_| "PermissionManager did not answer imgview run")?;
	if view_reply.bytes.len() < 5 || view_reply.bytes[4] == 0 {
		return Err("PermissionManager refused imgview");
	}
	let view_process = view_reply.caps.first().ok_or("imgview run returned no Process handle")?.object().into_any_arc().downcast::<Process>().map_err(|_| "imgview run handle was not a Process")?;

	// THE DISPLAY HALF IS A PRESENT QUEUE, so this stand-in is one. A 1x1 surface is the smallest
	// thing a viewer can be given, which is all this scenario needs: what it is here to prove is
	// that a GOVERNED launch reaches a display and an input service at all, and that the focus proof
	// the surface minted is the one the viewer hands on.
	let mut view_host = SurfaceHost::new(view_display_server, 1, 1);
	view_host.settle(HostCall::Presented, "imgview did not present its decoded image")?;
	// THE FIRST PRESENT OF A GENERATION IS THE WHOLE SURFACE, spelled as the variant rather than as
	// a rectangle covering the extent - a rectangle can be wrong by a pixel and a variant cannot.
	if !view_host.last_whole {
		return Err("imgview's first present was not the whole surface");
	}
	if !read_from_object(&view_host.image(0), 4).iter().any(|byte| *byte != 0) {
		return Err("imgview presented a blank decoded image");
	}

	view_host.settle(HostCall::Focus, "imgview did not request input focus")?;
	let focus_client = view_host.focus_proof.clone().ok_or("imgview's surface minted no focus proof")?;

	// The subscription is the NEXT thing the viewer does with the proof it was just handed, and it
	// goes to a different service - so the scheduler runs on rather than the answer being expected
	// to have arrived already.
	let subscribe = {
		let mut arrived = None;
		for _ in 0..4_000 {
			sched::run_until_idle();
			view_host.poll();
			if let Ok(request) = view_input_server.recv() {
				arrived = Some(request);
				break;
			}
		}
		arrived.ok_or("imgview did not subscribe to focused keys")?
	};
	if subscribe.bytes.len() < 10 || le_u16(&subscribe.bytes, 0) != 2 || subscribe.caps.is_empty() {
		return Err("imgview sent an invalid key subscription");
	}
	let transferred_focus = subscribe.caps[0].object().into_any_arc().downcast::<Channel>().map_err(|_| "imgview key subscription did not transfer focus proof")?;
	if !alloc::sync::Arc::ptr_eq(&transferred_focus, &focus_client) {
		return Err("imgview transferred the wrong focus proof");
	}
	let subscribe_corr = le_u32(&subscribe.bytes, 2);
	let (key_producer, key_consumer) = Channel::create();
	send_cap(&view_input_server, &subscribe_corr.to_le_bytes(), key_consumer, Rights::ALL)?;
	sched::run_until_idle();
	// Zoom in before panning, because `imgview` fits the image to the framebuffer when it opens:
	// at the initial zoom the image is never larger than the viewport, `can_pan` is false, and an
	// arrow key correctly redraws nothing. Panning only becomes possible once the image exceeds
	// the viewport, so asserting a pan present without zooming first asked for the impossible -
	// which is what this scenario did, and why it had never passed.
	let zoom_frame = [0, 0, 0, 0, 0x2e, 0, 1];
	key_producer.send(Message::new(zoom_frame.to_vec(), alloc::vec::Vec::new())).map_err(|_| "failed to send imgview zoom key")?;
	view_host.settle(HostCall::Presented, "imgview did not present after zoom-in")?;

	let pan_frame = [0, 0, 0, 0, 0x4f, 0, 1];
	key_producer.send(Message::new(pan_frame.to_vec(), alloc::vec::Vec::new())).map_err(|_| "failed to send imgview pan key")?;
	view_host.settle(HostCall::Presented, "imgview did not present after arrow-key pan")?;
	// Release the arrow, because panning is continuous while a key is held: a press that is
	// never released keeps producing presents, and how many arrive before the next step is a
	// matter of how fast the target runs. Emulated riscv64 is roughly twenty-five times slower
	// than x86_64 here, which is enough for the difference to change what the next receive sees.
	let pan_release = [0, 0, 0, 0, 0x4f, 0, 0];
	key_producer.send(Message::new(pan_release.to_vec(), alloc::vec::Vec::new())).map_err(|_| "failed to release imgview pan key")?;
	sched::run_until_idle();
	let quit_frame = [1, 0, 0, 0, 0x14, 0, 1];
	key_producer.send(Message::new(quit_frame.to_vec(), alloc::vec::Vec::new())).map_err(|_| "failed to send imgview quit key")?;
	// Presents still in flight before the release are answered on the way, which is what `settle`
	// does: requiring the close to be the very next message would make this scenario depend on the
	// target's speed rather than on `imgview` giving the surface back, which is what it is here for.
	view_host.settle(HostCall::Closed, "imgview did not close its surface after q")?;
	core::mem::drop(view_output);
	sched::run_until_idle();
	if !view_process.is_terminated() {
		return Err("imgview did not exit after closing the surface");
	}

	let (mp3_audio_server, mp3_audio_client) = Channel::create();
	admin_reply(&audio_admin_server, mp3_audio_client, 0)?;
	let (mp3_output, mp3_stdout) = Channel::create();
	let mut mp3_run = alloc::vec::Vec::new();
	mp3_run.extend_from_slice(&3u16.to_le_bytes());
	mp3_run.extend_from_slice(&11u32.to_le_bytes());
	for value in [&b"play"[..], &b"vol://system/audio/test.mp3"[..], &b"vol://system"[..]] {
		mp3_run.extend_from_slice(&(value.len() as u16).to_le_bytes());
		mp3_run.extend_from_slice(value);
	}
	mp3_run.extend_from_slice(&0u16.to_le_bytes()); // an empty environment
	mp3_run.extend_from_slice(&0u32.to_le_bytes());
	send_cap(&perm_client, &mp3_run, mp3_stdout, Rights::ALL)?;
	sched::run_until_idle();
	let mp3_reply = perm_client.recv().map_err(|_| "PermissionManager did not answer MP3 play run")?;
	if mp3_reply.bytes.len() < 5 || mp3_reply.bytes[4] == 0 {
		return Err("PermissionManager refused MP3 play");
	}
	let mp3_process = mp3_reply.caps.first().ok_or("MP3 play returned no Process handle")?.object().into_any_arc().downcast::<Process>().map_err(|_| "MP3 play handle was not a Process")?;
	let mp3_open = mp3_audio_server.recv().map_err(|_| "MP3 play did not open an audio stream")?;
	if mp3_open.bytes.len() < 11 || le_u16(&mp3_open.bytes, 0) != 2 || le_u32(&mp3_open.bytes, 6) != 44_100 || mp3_open.bytes[10] != 1 {
		return Err("MP3 play opened the wrong format");
	}
	let (mp3_stream_server, mp3_stream_client) = Channel::create();
	let mp3_open_corr = le_u32(&mp3_open.bytes, 2);
	let mut mp3_open_reply = alloc::vec::Vec::new();
	mp3_open_reply.extend_from_slice(&mp3_open_corr.to_le_bytes());
	mp3_open_reply.push(1);
	mp3_open_reply.extend_from_slice(&0u32.to_le_bytes());
	send_cap(&mp3_audio_server, &mp3_open_reply, mp3_stream_client, Rights::ALL)?;
	sched::run_until_idle();
	let mut heard_audio = false;
	for _ in 0..8 {
		let write = mp3_stream_server.recv().map_err(|_| "MP3 play sent too few PCM writes")?;
		if write.bytes.len() < 14 || le_u16(&write.bytes, 0) != 1 || le_u64(&write.bytes, 6) != 2_048 || write.caps.len() != 1 {
			return Err("MP3 play sent invalid decoded PCM");
		}
		let buffer = write.caps[0].object().into_any_arc().downcast::<MemoryObject>().map_err(|_| "MP3 play did not transfer PCM memory")?;
		heard_audio |= read_from_object(&buffer, 2_048).iter().any(|byte| *byte != 0);
		if heard_audio {
			mp3_process.set_int_pending();
			for thread in mp3_process.live_threads() {
				sched::wake_thread(&thread);
			}
		}
		let correlation = le_u32(&write.bytes, 2);
		mp3_stream_server.send(Message::new([correlation.to_le_bytes().as_slice(), &[1], &1_024u32.to_le_bytes()].concat(), alloc::vec::Vec::new())).map_err(|_| "MP3 PCM reply failed")?;
		sched::run_until_idle();
		if heard_audio {
			break;
		}
	}
	if !heard_audio {
		return Err("MP3 play decoded only silence after its bounded delay");
	}
	let mp3_close = mp3_stream_server.recv().map_err(|_| "MP3 play did not close")?;
	let mp3_close_corr = le_u32(&mp3_close.bytes, 2);
	mp3_stream_server.send(Message::new([mp3_close_corr.to_le_bytes().as_slice(), &[1]].concat(), alloc::vec::Vec::new())).map_err(|_| "MP3 close reply failed")?;
	core::mem::drop(mp3_output);
	sched::run_until_idle();
	if !mp3_process.is_terminated() {
		return Err("MP3 play did not exit");
	}
	record_permission_setup(PermissionCohort::Scoped);
	Ok(PermissionScenarioResult { pipeline_read, pipeline_started, diagnostic_read, redirect_read, merged_read, stream_reads, shell_read, expected, probe_read: probe_read.bytes, probe_summary: probe_summary.bytes, date_read: date_read.bytes, date_summary: date_summary.bytes, command_read: command_read.clone(), request_read: request_read.bytes, request_summary: request_summary.bytes, cat_read: cat_read.bytes, ip_read: ip_read.bytes, ip_summary: ip_summary.bytes, graphics_read, graphics_start_ns, kill_read, kill_request: kill_request.bytes, lsdev_read, lsdev_policy_request: lsdev_policy_request.bytes, lsdev_config_request: lsdev_config_request.bytes, cross_owner_release, cross_owner_cancels, cross_owner_listed })
}

// A `run` request as the shell sends it: op 3, a correlation id, the name, the arguments, the
// working directory, an empty environment, and the placeholder for the stdout capability that
// travels beside the bytes.
fn permission_run_request(corr: u32, name: &[u8], args: &[u8]) -> alloc::vec::Vec<u8> {
	let mut request: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	request.extend_from_slice(&3u16.to_le_bytes());
	request.extend_from_slice(&corr.to_le_bytes());
	for value in [name, args, &b"vol://system"[..]] {
		request.extend_from_slice(&(value.len() as u16).to_le_bytes());
		request.extend_from_slice(value);
	}
	request.extend_from_slice(&0u16.to_le_bytes());
	request.extend_from_slice(&0u32.to_le_bytes());
	request
}

// A `run-pipeline` request: op 4, the stages with `merge-errors` clear, the working directory, an
// empty environment and the terminal placeholder.
fn permission_pipeline_request(corr: u32, stages: &[(&[u8], &[u8])]) -> alloc::vec::Vec<u8> {
	let mut request: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	request.extend_from_slice(&4u16.to_le_bytes());
	request.extend_from_slice(&corr.to_le_bytes());
	request.extend_from_slice(&(stages.len() as u16).to_le_bytes());
	for (name, args) in stages {
		for value in [*name, *args] {
			request.extend_from_slice(&(value.len() as u16).to_le_bytes());
			request.extend_from_slice(value);
		}
		request.push(0);
	}
	request.extend_from_slice(&(b"vol://system".len() as u16).to_le_bytes());
	request.extend_from_slice(b"vol://system");
	request.extend_from_slice(&0u16.to_le_bytes());
	request.extend_from_slice(&0u32.to_le_bytes());
	request
}

// A `run-with-file` request: op 6, name, arguments, working directory, the file, `writable` and the
// stdout placeholder.
fn permission_run_with_file_request(corr: u32, name: &[u8], file: &[u8]) -> alloc::vec::Vec<u8> {
	let mut request: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
	// `run-with-file` is op 5 of `liber:security@1.permission`; op 6 is `run-interactive`, whose
	// shape this request does not decode as - and a request the dispatch cannot decode is answered
	// with nothing at all, which is how this encoder's first version hung the selected-file case.
	request.extend_from_slice(&5u16.to_le_bytes());
	request.extend_from_slice(&corr.to_le_bytes());
	for value in [name, &b""[..], &b"vol://system"[..], file] {
		request.extend_from_slice(&(value.len() as u16).to_le_bytes());
		request.extend_from_slice(value);
	}
	request.push(0);
	request.extend_from_slice(&0u32.to_le_bytes());
	request
}

// The names in a `process.list` reply.
fn process_list_names(reply: &[u8]) -> alloc::vec::Vec<alloc::string::String> {
	let mut names: alloc::vec::Vec<alloc::string::String> = alloc::vec::Vec::new();
	if reply.len() < 7 || reply[4] != 1 {
		return names;
	}
	let count = le_u16(reply, 5) as usize;
	let mut at = 7usize;
	for _ in 0..count {
		if at + 10 > reply.len() {
			break;
		}
		let len = le_u16(reply, at + 8) as usize;
		at += 10;
		if at + len > reply.len() {
			break;
		}
		names.push(alloc::string::String::from_utf8_lossy(&reply[at..at + len]).into_owned());
		at += len;
	}
	names
}

// ---- THE FAULT COHORT: the launch transaction, observed from ProcessService's side ----
//
// PermissionManager runs every launch as one transaction on one connection to ProcessService, and
// what it does at each way a call can END is the whole of its rollback. A real ProcessService
// cannot be told to lose a reply, answer garbage or refuse a release on demand, so this scenario
// PLAYS ProcessService: the manager's `PROCESS` capability is a channel this test serves, and every
// request the manager makes - the CONNECT that mints a transaction, each prepare, each release, each
// cancel, the group release and the reaping `list` - arrives here, where the test decides how it
// ends and records what the manager did next.
//
// The "processes" a prepare answers with are real kernel Process objects with no thread, created
// in the fixture's own domain, so a `SIG_KILL` the manager sends in recovery is observable as
// `is_killed()` and a launch it did NOT kill is observable as the opposite.

// How the stand-in ends one request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StandInEnding {
	// Answer as a healthy service would.
	Answer,
	// A typed `not-found`: nothing was prepared, or no such launch.
	Refuse,
	// Close the connection without answering: the peer is gone.
	Vanish,
	// Answer with bytes the client cannot decode.
	Garble,
	// Answer a release with `false`: no such prepared launch of yours.
	Deny,
	// Answer a release with `invalid`: the token was taken and the start failed.
	Fail,
}

// One case's script and what the stand-in observed while running it.
pub(crate) struct FaultCase {
	pub(crate) label: &'static str,
	// The request the manager is driven with.
	request: alloc::vec::Vec<u8>,
	// Whether a CONNECT is answered with a connection at all.
	mint: bool,
	// How each prepare ends, in order; a prepare past the end of the list is answered.
	prepares: alloc::vec::Vec<StandInEnding>,
	// How the (single or group) release ends.
	release: StandInEnding,
	// Arm the kernel's one-shot group-creation fault before the request.
	fail_group_creation: bool,
	// Whether the stand-in DROPS the bootstrap end a prepare carried instead of holding it: the
	// prepared launch is gone on the service's side, so the next grant the manager sends cannot be
	// delivered. That is the one way a grant of the volume bundle fails - a missing volume is
	// granted as zero by design - and it is the fault the bounded tool's case injects.
	drop_bootstrap: bool,
	// OBSERVATIONS.
	// The manager's reply: `[corr][tag]...`.
	pub(crate) reply: alloc::vec::Vec<u8>,
	// Every request the stand-in saw, as (connection index, opcode); the root is index 0 and every
	// minted transaction connection numbers from 1 in the order it was minted.
	pub(crate) requests: alloc::vec::Vec<(usize, u16)>,
	// Whether each process a prepare answered with was killed by the time the reply arrived.
	pub(crate) killed: alloc::vec::Vec<bool>,
	// The fixture domain's handle count before the request and after the reply.
	pub(crate) handles_before: u64,
	pub(crate) handles_after: u64,
	// For the garbled case: whether a well-formed LATE reply, sent after the manager gave up, could
	// still be delivered on that connection.
	pub(crate) late_reply_delivered: Option<bool>,
}

impl FaultCase {
	fn new(label: &'static str, request: alloc::vec::Vec<u8>, prepares: &[StandInEnding], release: StandInEnding) -> FaultCase {
		FaultCase { label, request, mint: true, prepares: prepares.to_vec(), release, fail_group_creation: false, drop_bootstrap: false, reply: alloc::vec::Vec::new(), requests: alloc::vec::Vec::new(), killed: alloc::vec::Vec::new(), handles_before: 0, handles_after: 0, late_reply_delivered: None }
	}
}

pub(crate) fn permission_fault_cases() -> alloc::vec::Vec<FaultCase> {
	use StandInEnding::*;
	let mut cases: alloc::vec::Vec<FaultCase> = alloc::vec::Vec::new();
	let mut mint_refused = FaultCase::new("mint refused", permission_run_request(0x401, b"date", b""), &[], Answer);
	mint_refused.mint = false;
	cases.push(mint_refused);
	cases.push(FaultCase::new("prepare refused", permission_run_request(0x402, b"date", b""), &[Refuse], Answer));
	cases.push(FaultCase::new("prepare reply lost", permission_run_request(0x403, b"date", b""), &[Vanish], Answer));
	cases.push(FaultCase::new("prepare reply garbled, then late", permission_run_request(0x404, b"date", b""), &[Garble], Answer));
	cases.push(FaultCase::new("grant fails after prepare", permission_run_request(0x405, b"lsusb", b""), &[Answer], Answer));
	// THE BOUNDED TOOL'S OWN ENDING. `imgconv` is the one tool prepared under a memory limit, and
	// its manifest grants the volume bundle. A volume this manager holds no client for is granted
	// as ZERO by design, so the bundle itself never refuses; what makes the grant fail AFTER the
	// prepare is the prepared launch being gone on the service's side - the stand-in drops the
	// bootstrap end the prepare carried, and the first grant the manager sends has no peer. That is
	// the case the bounded path exists for: a live bounded launch could not roll a failed grant
	// back to "it never ran", and a prepared one cancels. The refused-release ending of the same
	// code path is the `date` case below; a second copy of it under a limit would prove the limit
	// and nothing else.
	let mut bounded = FaultCase::new("bounded prepare, then a grant fails", permission_run_request(0x406, b"imgconv", b"a b"), &[Answer], Answer);
	bounded.drop_bootstrap = true;
	cases.push(bounded);
	cases.push(FaultCase::new("selected-file grant fails after prepare", permission_run_with_file_request(0x407, b"licoview", b"vol://system/not-there.txt"), &[Answer], Answer));
	cases.push(FaultCase::new("release refused", permission_run_request(0x408, b"date", b""), &[Answer], Deny));
	cases.push(FaultCase::new("release start failed", permission_run_request(0x409, b"date", b""), &[Answer], Fail));
	cases.push(FaultCase::new("release reply lost", permission_run_request(0x40a, b"date", b""), &[Answer], Vanish));
	cases.push(FaultCase::new("group release refused", permission_pipeline_request(0x40b, &[(b"echo", b"hi"), (b"readln", b"")]), &[Answer, Answer], Deny));
	cases.push(FaultCase::new("group release partial", permission_pipeline_request(0x40c, &[(b"echo", b"hi"), (b"readln", b"")]), &[Answer, Answer], Fail));
	cases.push(FaultCase::new("group release reply lost", permission_pipeline_request(0x40d, &[(b"echo", b"hi"), (b"readln", b"")]), &[Answer, Answer], Vanish));
	let mut group_creation = FaultCase::new("group creation fails", permission_pipeline_request(0x40e, &[(b"echo", b"hi"), (b"readln", b"")]), &[Answer, Answer], Answer);
	group_creation.fail_group_creation = true;
	cases.push(group_creation);
	cases.push(FaultCase::new("pipeline committed", permission_pipeline_request(0x40f, &[(b"echo", b"hi"), (b"readln", b"")]), &[Answer, Answer], Answer));
	cases
}

// The stand-in's connections: the root the manager was given, and every transaction it minted.
struct ProcessStandIn {
	root: alloc::sync::Arc<object::channel::Channel>,
	// The time service's root, held so the manager's TIME client has a live peer. `date`'s one
	// grant is a narrowed DUPLICATE of that client - no mint, nothing to answer here.
	time: alloc::sync::Arc<object::channel::Channel>,
	connections: alloc::vec::Vec<Option<alloc::sync::Arc<object::channel::Channel>>>,
	// The processes handed out by prepares in the current case, in order.
	processes: alloc::vec::Vec<alloc::sync::Arc<object::process::Process>>,
	// EVERY PREPARE REQUEST, HELD FOR THE CASE. A prepare carries the CHILD'S END of the bootstrap
	// channel, which the real ProcessService keeps in the prepared record until the launch is
	// released or cancelled. Dropping the message dropped that end, so the manager's next send on
	// its own end - the stdout console, READY, the launch context - failed with a closed peer and
	// every case that should have reached a release cancelled first, for a fault the script never
	// injected. The one that is scripted arrives through the connection's ending, not through the
	// bootstrap.
	held: alloc::vec::Vec<object::channel::Message>,
	domain: alloc::sync::Arc<object::domain::Domain>,
}

impl ProcessStandIn {
	// Serve requests until the manager answers on `answer_on`, or nothing moves for a while.
	fn serve(&mut self, case: &mut FaultCase, answer_on: &object::channel::Channel, script_prepares: bool) -> Result<alloc::vec::Vec<u8>, &'static str> {
		use object::channel::Message;
		use object::rights::Rights;
		let mut prepared: usize = 0;
		let mut quiet_rounds: usize = 0;
		loop {
			sched::run_until_idle();
			let mut progressed = false;
			// Nothing is expected on the time root - the grant is a duplicate of the held client -
			// and anything that does arrive is drained rather than left to fill the queue.
			while self.time.recv().is_ok() {
				progressed = true;
			}
			while let Ok(message) = self.root.recv() {
				progressed = true;
				let op = if message.bytes.len() >= 2 { le_u16(&message.bytes, 0) } else { 0 };
				case.requests.push((0, op));
				if op == abi::CONNECT_OP {
					if case.mint {
						let (mine, theirs) = object::channel::Channel::create();
						self.connections.push(Some(mine));
						send_cap(&self.root, &[], theirs, Rights::ALL)?;
					} else {
						self.root.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).map_err(|_| "could not refuse a CONNECT")?;
					}
				} else if op == 2 {
					// `list`: an empty tree, which is what a reap sees when nothing is running.
					self.root.send(Message::new([&message.bytes[2..6], &[1u8], &0u16.to_le_bytes()].concat(), alloc::vec::Vec::new())).map_err(|_| "could not answer list")?;
				} else {
					return Err("the manager sent something other than CONNECT or list on the root");
				}
			}
			for index in 0..self.connections.len() {
				let Some(connection) = self.connections[index].clone() else { continue };
				while let Ok(message) = connection.recv() {
					progressed = true;
					let op = if message.bytes.len() >= 2 { le_u16(&message.bytes, 0) } else { 0 };
					case.requests.push((index + 1, op));
					let corr = &message.bytes[2..6];
					match op {
						6 | 10 => {
							let ending = if script_prepares { case.prepares.get(prepared).copied().unwrap_or(StandInEnding::Answer) } else { StandInEnding::Refuse };
							prepared += 1;
							match ending {
								StandInEnding::Answer => {
									let space = object::address_space::AddressSpace::create_in(&self.domain).ok_or("no address space for a stand-in process")?;
									let process = object::process::Process::new(space, self.domain.clone()).ok_or("no stand-in process")?;
									let koid = object::KernelObject::header(&*process).koid();
									let name = &message.bytes[8..8 + le_u16(&message.bytes, 6) as usize];
									// THE ARTIFACT'S NAME, as the real service reports it: `date.lsexe`, not
									// `date`. The manager derives the policy name from the start-result by
									// stripping the executable suffix, and a bare name has none to strip -
									// so echoing the request's name back cancelled every launch before a
									// grant was minted, for a fault no case had scripted.
									let mut artifact: alloc::vec::Vec<u8> = name.to_vec();
									artifact.extend_from_slice(abi::EXECUTABLE_SUFFIX.as_bytes());
									let mut reply: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
									reply.extend_from_slice(corr);
									reply.push(1);
									reply.extend_from_slice(&0u32.to_le_bytes());
									reply.extend_from_slice(&koid.to_le_bytes());
									reply.extend_from_slice(&(artifact.len() as u16).to_le_bytes());
									reply.extend_from_slice(&artifact);
									send_cap(&connection, &reply, process.clone(), Rights::ALL)?;
									self.processes.push(process);
									if !case.drop_bootstrap {
										self.held.push(message);
									}
								}
								StandInEnding::Refuse => connection.send(Message::new([corr, &[0u8, 1u8]].concat(), alloc::vec::Vec::new())).map_err(|_| "could not refuse a prepare")?,
								StandInEnding::Vanish => {
									self.connections[index] = None;
								}
								StandInEnding::Garble => connection.send(Message::new(alloc::vec![0xde, 0xad], alloc::vec::Vec::new())).map_err(|_| "could not garble a prepare")?,
								StandInEnding::Deny | StandInEnding::Fail => return Err("a prepare cannot be denied or failed the way a release can"),
							}
						}
						7 | 8 => match case.release {
							StandInEnding::Answer => connection.send(Message::new([corr, &[1u8, 1u8]].concat(), alloc::vec::Vec::new())).map_err(|_| "could not answer a release")?,
							StandInEnding::Deny => connection.send(Message::new([corr, &[1u8, 0u8]].concat(), alloc::vec::Vec::new())).map_err(|_| "could not deny a release")?,
							StandInEnding::Fail => connection.send(Message::new([corr, &[0u8, 2u8]].concat(), alloc::vec::Vec::new())).map_err(|_| "could not fail a release")?,
							StandInEnding::Vanish => {
								self.connections[index] = None;
							}
							StandInEnding::Refuse | StandInEnding::Garble => return Err("a release is not scripted to be refused or garbled here"),
						},
						9 => connection.send(Message::new([corr, &[1u8, 1u8]].concat(), alloc::vec::Vec::new())).map_err(|_| "could not answer a cancel")?,
						_ => return Err("the manager sent an opcode the stand-in does not serve on a transaction connection"),
					}
				}
			}
			if let Ok(reply) = answer_on.recv() {
				return Ok(reply.bytes);
			}
			if progressed {
				quiet_rounds = 0;
			} else {
				quiet_rounds += 1;
				if quiet_rounds > 64 {
					crate::serial_println!("fault case {}: the stand-in saw {:?} and no answer arrived", case.label, case.requests);
					return Err("the manager neither asked the stand-in anything nor answered");
				}
			}
		}
	}
}

// What the fault scenario observed: every scripted transaction case, and the generated guard's
// own resource baseline - a `run` whose stdout capability lacks the `send` right the schema demands
// is refused by the generated dispatch before the manager's own code runs, and the handle the
// refused request carried must be gone from the manager's table afterwards. Repeated, because one
// leaked capability per refused request is the shape of the defect.
pub(crate) struct FaultReport {
	pub(crate) cases: alloc::vec::Vec<FaultCase>,
	// Per refused request: the reply bytes, and the domain's handle count before and after.
	pub(crate) rights_denials: alloc::vec::Vec<(alloc::vec::Vec<u8>, u64, u64)>,
}

// Build the fault scenario and run every case. The result carries observations only.
pub(crate) fn run_permission_fault_scenario() -> Result<FaultReport, &'static str> {
	let domain = object::domain::Domain::new(PERMISSION_FIXTURE_MEMORY, object::domain::UNLIMITED, object::domain::UNLIMITED);
	let before = (domain.account().memory().used(), domain.account().handles().used(), domain.account().threads().used());
	let outcome = run_permission_fault_scenario_in(&domain);
	let reaped = reap_permission_fixture(&domain, before, 5);
	match (outcome, reaped) {
		(Err(diagnostic), _) => Err(diagnostic),
		(Ok(_), Err(diagnostic)) => Err(diagnostic),
		(Ok(report), Ok(())) => Ok(report),
	}
}

fn run_permission_fault_scenario_in(domain: &alloc::sync::Arc<object::domain::Domain>) -> Result<FaultReport, &'static str> {
	use object::channel::{Channel, Message};
	use object::rights::Rights;

	let (volume, package) = scenario_packages()?;
	let pm_elf = program_elf(&package, volume, b"permission_manager").ok_or("permission_manager missing from the package or volume")?;
	let (pm_boot_kernel, pm_boot_user) = Channel::create();
	let (perm_server, perm_client) = Channel::create();
	// THE STAND-IN'S ROOT: the manager's `PROCESS` capability.
	let (process_server, process_client) = Channel::create();
	// THE TIME SERVICE'S ROOT, held by the stand-in so the manager's TIME client has a peer. `date`'s
	// one grant is a narrowed duplicate of that client, so nothing is ever asked on it; what the
	// release endings below need from the stand-in is the bootstrap end every prepare carries, kept
	// for the case rather than dropped with the request.
	let (time_server, time_client) = Channel::create();
	// A dead-peer client for the USB bus: `lsusb`'s grant is the one this scenario wants to FAIL.
	let (usb_server, usb_client) = Channel::create();
	core::mem::drop(usb_server);
	// The storage-admin endpoint the selected-file path mints from: this test answers its
	// `open-file` with a refusal, which is the fault that case injects.
	let (storage_admin_server, storage_admin_client) = Channel::create();

	let _permission_manager = spawn_dynamic_test_process(domain.clone(), pm_elf, pm_boot_user);
	send_cap(&pm_boot_kernel, b"TIME", time_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"USBBUS", usb_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"STORAGE_ADMIN", storage_admin_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"PROCESS", process_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"SERVE", perm_server, Rights::ALL)?;
	pm_boot_kernel.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).map_err(|_| "could not end PermissionManager's bootstrap")?;

	let mut stand_in = ProcessStandIn { root: process_server, time: time_server, connections: alloc::vec::Vec::new(), processes: alloc::vec::Vec::new(), held: alloc::vec::Vec::new(), domain: domain.clone() };
	// THE MANAGER'S OWN START-UP LAUNCHES, refused. It launches its probes and demonstration tools
	// through the same client before it reports online, and each of those is a transaction the
	// stand-in refuses at the prepare - so the manager comes up having run nothing, and reports so.
	let mut startup = FaultCase::new("startup", alloc::vec::Vec::new(), &[], StandInEnding::Answer);
	let _online = stand_in.serve(&mut startup, &pm_boot_kernel, false)?;
	stand_in.connections.clear();

	// THE GUARD'S RESOURCE BASELINE. `run` declares `@rights(send)` on its stdout capability; a
	// request whose capability carries everything but `send` is refused by the generated dispatch
	// and never reaches a transaction - so the stand-in must see no CONNECT, and the handle the
	// refused request carried must be closed, which the domain's handle count is the witness of.
	let mut rights_denials: alloc::vec::Vec<(alloc::vec::Vec<u8>, u64, u64)> = alloc::vec::Vec::new();
	for attempt in 0..8u32 {
		sched::run_until_idle();
		let handles_before = domain.account().handles().used();
		let (_output, stdout) = Channel::create();
		send_cap(&perm_client, &permission_run_request(0x500 + attempt, b"date", b""), stdout, Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER)?;
		let mut refused = FaultCase::new("refused by rights", alloc::vec::Vec::new(), &[], StandInEnding::Answer);
		let reply = stand_in.serve(&mut refused, &perm_client, true)?;
		if !refused.requests.is_empty() {
			return Err("a request the guard refused still reached ProcessService");
		}
		sched::run_until_idle();
		let handles_after = domain.account().handles().used();
		rights_denials.push((reply, handles_before, handles_after));
	}

	let mut cases = permission_fault_cases();
	for case in cases.iter_mut() {
		// Named on the console as it starts, so a case that hangs is a case whose label the log
		// carries rather than a timeout the reader has to attribute by counting.
		crate::serial_println!("fault case: {}", case.label);
		stand_in.connections.clear();
		stand_in.processes.clear();
		stand_in.held.clear();
		sched::run_until_idle();
		case.handles_before = domain.account().handles().used();
		if case.fail_group_creation {
			crate::syscall::FAIL_NEXT_GROUP_CREATE.store(true, core::sync::atomic::Ordering::Release);
		}
		let (output, stdout) = Channel::create();
		send_cap(&perm_client, &case.request, stdout, Rights::ALL)?;
		// The selected-file case: the manager asks the storage-admin stand-in for the file, and is
		// refused. Served inside the same pump, so the order of requests is the manager's.
		let reply = loop {
			match stand_in.serve(case, &perm_client, true) {
				Ok(reply) => break reply,
				Err(diagnostic) => {
					// A pause with nothing on the process side may be the admin mint waiting.
					let Ok(open) = storage_admin_server.recv() else { return Err(diagnostic) };
					storage_admin_server.send(Message::new([&open.bytes[2..6], &[0u8, 1u8]].concat(), alloc::vec::Vec::new())).map_err(|_| "could not refuse the selected file")?;
				}
			}
		};
		case.reply = reply;
		// A committed pipeline hands its group back; the test holds it only long enough to end the
		// stand-in processes the way the shell would, then lets go. Nothing else is running.
		for process in &stand_in.processes {
			if !process.is_killed() && case.label == "pipeline committed" {
				process.terminate();
			}
		}
		core::mem::drop(output);
		sched::run_until_idle();
		case.killed = stand_in.processes.iter().map(|process| process.is_killed()).collect();
		if case.prepares.first() == Some(&StandInEnding::Garble) {
			// The late reply: well-formed, on the connection the manager gave up on. It must land
			// nowhere - the manager has closed its end - and the manager's next transaction must
			// begin with a fresh CONNECT rather than a call on this channel.
			let late = stand_in.connections.first().cloned().flatten().ok_or("the garbled case minted no connection")?;
			let delivered = late.send(Message::new(alloc::vec![0u8, 0, 0, 0, 0, 1], alloc::vec::Vec::new())).is_ok();
			case.late_reply_delivered = Some(delivered);
		}
		stand_in.processes.clear();
		stand_in.connections.clear();
		stand_in.held.clear();
		sched::run_until_idle();
		case.handles_after = domain.account().handles().used();
		if case.fail_group_creation {
			crate::syscall::FAIL_NEXT_GROUP_CREATE.store(false, core::sync::atomic::Ordering::Release);
		}
	}
	core::mem::drop(perm_client);
	Ok(FaultReport { cases, rights_denials })
}

// ---- THE RESOLVED GRANTS: PermissionManager's decision, observed from the launched component's side ----
//
// The production manager, with this fixture playing ProcessService (the stand-in above), the broker on the
// manager's bootstrap channel, and the roots of SpoolService and MediaImportService. `spool_probe`'s row grants
// `spool`, `import_probe`'s grants `media-import` and the system volume, and `date`'s grants neither: what
// arrives on each prepared launch's bootstrap is the evidence - together with where the manager got it: each
// root resolved BY NAME, once, and a fresh connection minted from it for EVERY launch, so two launches are two
// client contexts and never one connection shared.

// One launch, as the component would have received it.
pub(crate) struct GrantedLaunch {
	// The manager's answer to `run`.
	pub(crate) reply: alloc::vec::Vec<u8>,
	// Every message on the component's bootstrap: its bytes, and whether it carried a capability.
	pub(crate) messages: alloc::vec::Vec<(alloc::vec::Vec<u8>, bool)>,
	// Which minted connection each resolved grant reaches: the tag, and its index in `minted`.
	pub(crate) reaches: alloc::vec::Vec<(alloc::vec::Vec<u8>, Option<usize>)>,
}

pub(crate) struct ResolvedGrantReport {
	pub(crate) launches: alloc::vec::Vec<GrantedLaunch>,
	// The names the manager asked the broker to resolve.
	pub(crate) resolves: alloc::vec::Vec<alloc::vec::Vec<u8>>,
	// Every connection the manager minted on a played root, by the root's name.
	pub(crate) minted: alloc::vec::Vec<alloc::vec::Vec<u8>>,
}

pub(crate) fn run_permission_resolved_grant_scenario() -> Result<ResolvedGrantReport, &'static str> {
	let domain = object::domain::Domain::new(PERMISSION_FIXTURE_MEMORY, object::domain::UNLIMITED, object::domain::UNLIMITED);
	let before = (domain.account().memory().used(), domain.account().handles().used(), domain.account().threads().used());
	let outcome = run_permission_resolved_grant_scenario_in(&domain);
	let reaped = reap_permission_fixture(&domain, before, 5);
	match (outcome, reaped) {
		(Err(diagnostic), _) => Err(diagnostic),
		(Ok(_), Err(diagnostic)) => Err(diagnostic),
		(Ok(report), Ok(())) => Ok(report),
	}
}

fn run_permission_resolved_grant_scenario_in(domain: &alloc::sync::Arc<object::domain::Domain>) -> Result<ResolvedGrantReport, &'static str> {
	use object::channel::{Channel, Message};
	use object::rights::Rights;

	let (volume, package) = scenario_packages()?;
	let pm_elf = program_elf(&package, volume, b"permission_manager").ok_or("permission_manager missing from the package or volume")?;
	let (pm_boot_kernel, pm_boot_user) = Channel::create();
	let (perm_server, perm_client) = Channel::create();
	let (process_server, process_client) = Channel::create();
	// `date`'s one grant is a narrowed duplicate of the TIME client, and `import_probe`'s destination one of the
	// STORAGE client, so their roots need a peer and nothing more.
	let (time_server, time_client) = Channel::create();
	let (_storage_server, storage_client) = Channel::create();
	// THE TWO ROOTS, played here. The manager holds neither at bring-up: the broker hands it each client end when
	// it asks by name.
	let roots: [(&[u8], alloc::sync::Arc<Channel>, alloc::sync::Arc<Channel>); 2] = {
		let (spool_root, spool_client) = Channel::create();
		let (import_root, import_client) = Channel::create();
		[(b"SPOOL", spool_root, spool_client), (b"IMPORT", import_root, import_client)]
	};
	let mut handed: alloc::vec::Vec<&[u8]> = alloc::vec::Vec::new();

	let _permission_manager = spawn_dynamic_test_process(domain.clone(), pm_elf, pm_boot_user);
	send_cap(&pm_boot_kernel, b"STORAGE", storage_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"TIME", time_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"PROCESS", process_client, Rights::ALL)?;
	send_cap(&pm_boot_kernel, b"SERVE", perm_server, Rights::ALL)?;
	pm_boot_kernel.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).map_err(|_| "could not end PermissionManager's bootstrap")?;

	let mut stand_in = ProcessStandIn { root: process_server, time: time_server, connections: alloc::vec::Vec::new(), processes: alloc::vec::Vec::new(), held: alloc::vec::Vec::new(), domain: domain.clone() };
	// The manager's own start-up launches, refused at the prepare as in the fault scenario.
	let mut startup = FaultCase::new("startup", alloc::vec::Vec::new(), &[], StandInEnding::Answer);
	let _online = stand_in.serve(&mut startup, &pm_boot_kernel, false)?;
	// AND THE REST OF ITS START-UP REPORT, drained: the online line is the first of ten, and the nine behind it
	// - its probes' reads and their summaries - arrive on the channel this scenario then reads as the broker,
	// where the first of them was taken for a request that was not a RESOLVE.
	sched::run_until_idle();
	while pm_boot_kernel.recv().is_ok() {}
	stand_in.connections.clear();

	let mut resolves: alloc::vec::Vec<alloc::vec::Vec<u8>> = alloc::vec::Vec::new();
	let mut minted: alloc::vec::Vec<(alloc::vec::Vec<u8>, alloc::sync::Arc<Channel>)> = alloc::vec::Vec::new();
	let mut launches: alloc::vec::Vec<GrantedLaunch> = alloc::vec::Vec::new();
	for (corr, name) in [(0x600u32, &b"spool_probe"[..]), (0x601, b"spool_probe"), (0x602, b"import_probe"), (0x603, b"import_probe"), (0x604, b"date")] {
		stand_in.connections.clear();
		stand_in.processes.clear();
		stand_in.held.clear();
		let (_output, stdout) = Channel::create();
		send_cap(&perm_client, &permission_run_request(corr, name, b""), stdout, Rights::ALL)?;
		let mut case = FaultCase::new("resolved grant", alloc::vec::Vec::new(), &[StandInEnding::Answer], StandInEnding::Answer);
		let reply = loop {
			match stand_in.serve(&mut case, &perm_client, true) {
				Ok(reply) => break reply,
				Err(diagnostic) => {
					// A PAUSE WITH NOTHING ON THE PROCESS SIDE is the manager waiting on the broker or on a root,
					// which the stand-in does not serve.
					let mut answered = false;
					while let Ok(request) = pm_boot_kernel.recv() {
						if request.bytes.len() < 2 || le_u16(&request.bytes, 0) != abi::RESOLVE_OP {
							return Err("the manager sent its broker something other than a RESOLVE");
						}
						let name = request.bytes[2..].to_vec();
						resolves.push(name.clone());
						match roots.iter().find(|(root, _, _)| *root == name.as_slice() && !handed.contains(root)) {
							Some((root, _, client)) => {
								handed.push(root);
								send_cap(&pm_boot_kernel, b"OK", client.clone(), Rights::ALL)?
							}
							None => pm_boot_kernel.send(Message::new(b"DENIED".to_vec(), alloc::vec::Vec::new())).map_err(|_| "could not refuse a RESOLVE")?,
						}
						answered = true;
					}
					for (root, server, _) in roots.iter() {
						while let Ok(request) = server.recv() {
							if request.bytes.len() < 2 || le_u16(&request.bytes, 0) != abi::CONNECT_OP {
								return Err("the manager asked a played root for something other than a connection");
							}
							let (mine, theirs) = Channel::create();
							minted.push((root.to_vec(), mine));
							send_cap(server, &[], theirs, Rights::ALL)?;
							answered = true;
						}
					}
					if !answered {
						return Err(diagnostic);
					}
				}
			}
		};
		// WHAT THE COMPONENT WOULD HAVE READ: the bootstrap end the prepare carried, drained.
		let mut messages: alloc::vec::Vec<(alloc::vec::Vec<u8>, bool)> = alloc::vec::Vec::new();
		let mut reaches: alloc::vec::Vec<(alloc::vec::Vec<u8>, Option<usize>)> = alloc::vec::Vec::new();
		if let Some(child) = stand_in.held.first().and_then(|prepare| prepare.caps.first()).and_then(|cap| cap.object().into_any_arc().downcast::<Channel>().ok()) {
			while let Ok(message) = child.recv() {
				if roots.iter().any(|(root, _, _)| *root == message.bytes.as_slice())
					&& let Some(granted) = message.caps.first().and_then(|cap| cap.object().into_any_arc().downcast::<Channel>().ok())
				{
					granted.send(Message::new(b"granted".to_vec(), alloc::vec::Vec::new())).map_err(|_| "a granted connection had no peer")?;
					let reached = minted.iter().position(|(_, server)| server.recv().is_ok_and(|seen| seen.bytes.as_slice() == b"granted"));
					reaches.push((message.bytes.clone(), reached));
				}
				messages.push((message.bytes.clone(), !message.caps.is_empty()));
			}
		}
		launches.push(GrantedLaunch { reply, messages, reaches });
	}
	stand_in.processes.clear();
	stand_in.connections.clear();
	stand_in.held.clear();
	core::mem::drop(perm_client);
	Ok(ResolvedGrantReport { launches, resolves, minted: minted.into_iter().map(|(root, _)| root).collect() })
}

// Build the component topology and run it to completion. A StorageService serves
// the ramdisk volume and a LogService holds the journal; the component_host is given
// exactly two capabilities - a StorageService client and a LogService client - and
// nothing else. It loads a real Wasm component (built by the Rust SDK, served from
// storage as vol://system/components/liber_component/app.wasm rather than embedded in the kernel image) and runs
// it: the component's three imports are wired by name to the two services - `read` /
// `write` to StorageService, `log` to LogService - with no ambient authority. The
// component reads its one granted file, upper-cases it, logs the result through
// LogService, writes it back, and returns the count; the host also calls the
// component's float `score` export. The kernel only brokers the initial capabilities.
// Returns (expected, content, logged, score): the upper-cased granted file, the bytes
// the component produced, whether the log grant was reached, and the float result.
fn run_component_scenario() -> Result<ComponentRun, &'static str> {
	use object::channel::Channel;
	use object::rights::Rights;

	let (volume, package) = scenario_packages()?;
	let raw = volume_file(volume, b"hello.txt")?;
	let expected: alloc::vec::Vec<u8> = raw.iter().map(|b: &u8| b.to_ascii_uppercase()).collect();
	let storage_elf = package.lookup(b"storage_service.lsexe").ok_or("storage_service.lsexe missing from the init package")?;
	let log_elf = package.lookup(b"log_service.lsexe").ok_or("log_service.lsexe missing from the init package")?;
	let host_elf = program_elf(&package, volume, b"component_host").ok_or("component_host missing from the package or volume")?;

	let (storage_boot_kernel, storage_boot_user) = Channel::create();
	let (log_boot_kernel, log_boot_user) = Channel::create();
	let (host_boot_kernel, host_boot_user) = Channel::create();
	let (storage_server, storage_client) = Channel::create();
	let (log_server, log_client) = Channel::create();

	let domain = sched::root_domain();
	loader::spawn_elf_process(domain.clone(), storage_elf, storage_boot_user, Rights::ALL).map_err(|_| "failed to load StorageService")?;
	loader::spawn_elf_process(domain.clone(), log_elf, log_boot_user, Rights::ALL).map_err(|_| "failed to load LogService")?;
	let _host = spawn_dynamic_test_process(domain, host_elf, host_boot_user);

	// StorageService: the ramdisk volume and its service channel. LogService: its
	// service channel. component_host: the StorageService client, then the LogService
	// client - exactly the two capabilities its world is wired to, and nothing else.
	send_ramdisk(&storage_boot_kernel, volume)?;
	send_cap(&storage_boot_kernel, b"SERVE", storage_server, Rights::ALL)?;
	// THE RIGHTS THE SUPERVISOR HANDS, not everything the pair was made with. A serve root reaches
	// a real service narrowed to send, receive, wait and transfer, and LogService now checks that -
	// so a harness granting `ALL` is refused, correctly, and the component behind it reads nothing.
	// This is the harness standing in for a supervisor, so it stands in accurately.
	send_cap(&log_boot_kernel, b"SERVE", log_server, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER)?;
	send_cap(&host_boot_kernel, b"STORAGE", storage_client, Rights::ALL)?;
	send_cap(&host_boot_kernel, b"LOG", log_client, Rights::ALL)?;

	sched::run_until_idle();
	let result = host_boot_kernel.recv().map_err(|_| "the host reported no result")?;
	let report = parse_component_report(&result.bytes)?;
	Ok(ComponentRun { expected, report })
}

// What component_host sends back: a log-grant flag, the two scores, `run`'s return value, the
// output file read back off the volume AFTER the run, and the copy the component handed to its
// write import.
//
// ONE PARSER, because there are two readers - this scenario and the volume-layout suite - and the
// report has grown three times. The second reader was left on a stale offset by the last growth and
// compared four bytes of score against the file's contents; a positional tuple did the same thing
// inside this function.
pub struct ComponentReport {
	pub logged: bool,
	pub score: i32,
	pub score_negative: i32,
	pub count: i32,
	pub readback: alloc::vec::Vec<u8>,
	pub output: alloc::vec::Vec<u8>,
}

pub fn parse_component_report(bytes: &[u8]) -> Result<ComponentReport, &'static str> {
	if bytes.len() < 17 {
		return Err("the host report was too short");
	}
	let word = |at: usize| i32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
	let written: usize = word(13) as u32 as usize;
	if bytes.len() < 17 + written {
		return Err("the host report claimed more written bytes than it carried");
	}
	Ok(ComponentReport {
		logged: bytes[0] != 0,
		score: word(1),
		// The negative case, where truncation and flooring differ - see the host, and `score`'s
		// comment.
		score_negative: word(5),
		// What `run` returned: the byte count it processed, or one of the world's negative statuses.
		// This was read into `_count` in the host and dropped, so nothing checked the export's
		// return ABI on either side.
		count: word(9),
		// The FILE, read back through StorageService after the run - the only thing that can prove
		// the write happened.
		readback: bytes[17..17 + written].to_vec(),
		// And the copy the component handed to its write import, which says the bytes reached the
		// granted path at all.
		output: bytes[17 + written..].to_vec(),
	})
}

// What one run of the SDK component produced: the bytes the granted file should have become, and
// everything the host reported.
pub struct ComponentRun {
	pub expected: alloc::vec::Vec<u8>,
	pub report: ComponentReport,
}

// Build the resource topology and run it to completion. The resource_manager
// (ResourceManager) is given the init package (to launch the component it governs from) and
// the channel its clients reach it on - nothing more, since it governs through the kernel's
// resource syscalls, not by brokering service connections. ResourceManager creates a
// bounded sub-Domain, launches its one governed component (resource_probe) into that Domain,
// caps the Domain's memory, drives the probe to fill the budget and be refused once (the
// over-budget allocation is contained to that Domain with RESOURCE_EXHAUSTED rather than
// crashing the probe or the system), then raises the cap at runtime and drives the probe
// into the new headroom. The kernel only charges and enforces the per-Domain budget.
// Returns the manager's budget summary: the pages granted under the cap, the contained
// refusal, and the pages regranted after the runtime raise.
fn run_resource_scenario() -> Result<alloc::vec::Vec<u8>, &'static str> {
	use object::channel::Channel;
	use object::rights::Rights;

	let (volume, package) = scenario_packages()?;
	let init = init_package_bytes().ok_or("init package module not found")?;
	let rm_elf = program_elf(&package, volume, b"resource_manager").ok_or("resource_manager missing from the package or volume")?;

	let (rm_boot_kernel, rm_boot_user) = Channel::create();
	let (resource_server, _resource_client) = Channel::create();

	let domain = sched::root_domain();
	let _resource_manager = spawn_dynamic_test_process(domain, rm_elf, rm_boot_user);

	// ResourceManager: the init package (to launch the probe from), the channel its clients
	// reach it on, and a ProcessService client. The order matches ResourceManager's receive
	// order: PACKAGE, SERVE, PROCESS, CATALOGUE.
	//
	// The process client's peer is dropped, the idiom this harness already uses for the
	// capabilities no scenario here answers on: a bootstrap reads its handoffs in order and
	// each read consumes whatever arrived, so a skipped one is not skipped - it swallows the
	// next message and blocks forever. That is how adding a capability to a service breaks
	// every caller that starts it, this harness included. The catalogue connection for the
	// balloon policy is the same idiom: a peer dropped, so the policy finds no balloon.
	let (process_peer, process_client) = Channel::create();
	core::mem::drop(process_peer);
	let (catalogue_peer, catalogue_client) = Channel::create();
	core::mem::drop(catalogue_peer);
	send_package(&rm_boot_kernel, init)?;
	send_cap(&rm_boot_kernel, b"SERVE", resource_server, Rights::ALL)?;
	send_cap(&rm_boot_kernel, b"PROCESS", process_client, Rights::ALL)?;
	send_cap(&rm_boot_kernel, b"CATALOGUE", catalogue_client, Rights::ALL)?;

	sched::run_until_idle();

	// ResourceManager reports its "online" line, then the budget proof: the pages it granted
	// under the cap, the contained over-budget refusal, and the pages it regranted after
	// raising the budget at runtime.
	let _online = rm_boot_kernel.recv().map_err(|_| "ResourceManager reported nothing")?;
	let summary = rm_boot_kernel.recv().map_err(|_| "ResourceManager reported no budget summary")?;
	Ok(summary.bytes)
}

// Read a file from a vol:// volume by driving the StorageService as the kernel's
// own client (the kernel storage self-test). Spawns the service, hands
// it the ramdisk and a service channel, sends one open request plus an empty quit
// sentinel (so the service exits and the cooperative schedule drains), runs the
// schedule to completion, then receives the reply and reads the returned shared
// buffer through the HHDM. Returns the file's bytes, or an error string.
fn storage_read(uri: &[u8]) -> Result<alloc::vec::Vec<u8>, &'static str> {
	use alloc::sync::Arc;
	use object::KernelObject;
	use object::channel::{Channel, Message};
	use object::handle::Capability;
	use object::memory_object::MemoryObject;
	use object::rights::Rights;

	let volume = volume_package_bytes().ok_or("volume package module not found")?;
	let init = init_package_bytes().ok_or("init package module not found")?;
	let package = pkg::Package::parse(init).ok_or("init package is malformed")?;
	let service_elf = package.lookup(b"storage_service.lsexe").ok_or("storage_service.lsexe missing from the init package")?;

	// the ramdisk: a MemoryObject filled with the volume archive via the HHDM
	let ramdisk = MemoryObject::create(volume.len()).ok_or("no memory for the ramdisk")?;
	copy_into_object(&ramdisk, volume);

	let (service_boot_kernel, service_boot_user) = Channel::create();
	let (service_server, service_client) = Channel::create();

	loader::spawn_elf_process(sched::root_domain(), service_elf, service_boot_user, Rights::ALL).map_err(|_| "failed to load StorageService")?;

	// bootstrap the service: the ramdisk (with its length) and the service endpoint
	let mut ramdisk_msg = alloc::vec::Vec::with_capacity(7 + 8);
	ramdisk_msg.extend_from_slice(b"RAMDISK");
	ramdisk_msg.extend_from_slice(&(volume.len() as u64).to_le_bytes());
	let ramdisk_cap = Capability::new(ramdisk as Arc<dyn KernelObject>, Rights::READ | Rights::MAP);
	service_boot_kernel.send(Message::new(ramdisk_msg, alloc::vec![ramdisk_cap])).map_err(|_| "service ramdisk bootstrap failed")?;
	let service_server_cap = Capability::new(service_server as Arc<dyn KernelObject>, Rights::ALL);
	service_boot_kernel.send(Message::new(b"SERVE".to_vec(), alloc::vec![service_server_cap])).map_err(|_| "service serve bootstrap failed")?;

	// the generated volume.open request - [op u16][corr u32][open-opts] where
	// open-opts = [path: [len u16][utf8]][write u8][create u8] - then an empty quit
	// sentinel, which the service treats as end-of-session and exits on.
	let corr: u32 = 1;
	let mut request = alloc::vec::Vec::new();
	request.extend_from_slice(&1u16.to_le_bytes()); // OP_OPEN
	request.extend_from_slice(&corr.to_le_bytes());
	request.extend_from_slice(&(uri.len() as u16).to_le_bytes());
	request.extend_from_slice(uri);
	request.push(0); // write = false
	request.push(0); // create = false
	service_client.send(Message::new(request, alloc::vec::Vec::new())).map_err(|_| "open request failed")?;
	service_client.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).map_err(|_| "quit sentinel failed")?;

	sched::run_until_idle();

	let reply = service_client.recv().map_err(|_| "the service sent no reply")?;
	// the generated reply - [corr u32][is_ok u8] then, on ok, the open-result record
	// [file placeholder u32][size u64] with the file capability transferred
	// out-of-band; the handle itself rides reply.caps, not the byte stream.
	if reply.bytes.len() < 5 {
		return Err("malformed reply");
	}
	if reply.bytes[4] != 1 {
		return Err("the service denied or could not find the file");
	}
	if reply.bytes.len() < 17 {
		return Err("malformed reply");
	}
	let size = u64::from_le_bytes([reply.bytes[9], reply.bytes[10], reply.bytes[11], reply.bytes[12], reply.bytes[13], reply.bytes[14], reply.bytes[15], reply.bytes[16]]) as usize;
	let cap = reply.caps.first().ok_or("the service granted no buffer")?;
	let object = cap.object();
	let memory = object.as_any().downcast_ref::<MemoryObject>().ok_or("the granted capability was not a buffer")?;
	Ok(read_from_object(memory, size))
}

// Read `len` bytes out of a MemoryObject's frames through the HHDM (the reverse of
// copy_into_object). The object need not be mapped: its physical frames are read
// directly.
// The mirror of `read_from_object`, and it has to be a mirror: a memory object of more than one page
// is a LIST OF FRAMES that need not be contiguous, so filling one through its first frame writes
// past that frame into whatever physically follows it.
fn write_to_object(object: &object::memory_object::MemoryObject, bytes: &[u8]) {
	let hhdm = mem::hhdm_offset();
	let page = mem::frame::PAGE_SIZE as usize;
	for (i, &phys) in object.frames().iter().enumerate() {
		let start = i * page;
		if start >= bytes.len() {
			break;
		}
		let end = core::cmp::min(start + page, bytes.len());
		unsafe { core::ptr::copy_nonoverlapping(bytes[start..end].as_ptr(), (hhdm + phys) as *mut u8, end - start) };
	}
}

fn read_from_object(object: &object::memory_object::MemoryObject, len: usize) -> alloc::vec::Vec<u8> {
	let hhdm = mem::hhdm_offset();
	let page = mem::frame::PAGE_SIZE as usize;
	let mut out = alloc::vec::Vec::with_capacity(len);
	for (i, &phys) in object.frames().iter().enumerate() {
		let start = i * page;
		if start >= len {
			break;
		}
		let end = core::cmp::min(start + page, len);
		let chunk = unsafe { core::slice::from_raw_parts((hhdm + phys) as *const u8, end - start) };
		out.extend_from_slice(chunk);
	}
	out
}

// Statics the fault-probe body records into; read back by the fault-isolation test.
static FAULT_GOT: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);
static FAULT_KIND: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static FAULT_ADDR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// Kernel-thread body that drops to ring 3 running the fault-probe program. Before
// entering it opens a MemoryObject - charging its Domain's memory and a handle -
// and deliberately leaves it open, so that tearing the process down (when this
// thread is reaped) is what refunds it. The ring-3 program writes to an unmapped
// address and faults; the kernel records the fault, terminates the process, and
// longjmps back here, where we read the recorded fault and free the user mapping.
extern "C" fn user_fault_thread_body(_arg: u64) {
	use core::sync::atomic::Ordering;
	use mem::frame::{self, PAGE_SIZE};
	let _mo = unsafe { arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, PAGE_SIZE, 0, 0, 0) };
	let code = frame::allocate().expect("user code frame");
	let stack = frame::allocate().expect("user stack frame");
	let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
	arch::paging::map_page(USER_CODE_VA, code, flags);
	arch::paging::map_page(USER_STACK_VA, stack, flags | arch::paging::NO_EXECUTE);
	let program = arch::usermode::program_fault_bytes();
	unsafe {
		arch::paging::copy_to_user_page(USER_CODE_VA, program);
		// Drops to ring 3; the program faults and the kernel returns control here.
		arch::usermode::enter(USER_CODE_VA, USER_STACK_VA + PAGE_SIZE, 0);
	}
	// Back from the ring-3 fault: read the fault the kernel recorded for us.
	let mut info = fault::FaultInfo { kind: 0, error_code: 0, address: 0, instruction_pointer: 0 };
	let got = unsafe { arch::syscall::invoke(syscall::SYS_FAULT_INFO_GET, &mut info as *mut fault::FaultInfo as u64, core::mem::size_of::<fault::FaultInfo>() as u64, 0, 0) };
	FAULT_GOT.store(got as i64, Ordering::SeqCst);
	FAULT_KIND.store(info.kind, Ordering::SeqCst);
	FAULT_ADDR.store(info.address, Ordering::SeqCst);
	// Tear the user mapping down. The MemoryObject handle stays open on purpose, so
	// process teardown is what frees it.
	arch::paging::unmap_page(USER_CODE_VA);
	arch::paging::unmap_page(USER_STACK_VA);
	unsafe { frame::deallocate(code) };
	unsafe { frame::deallocate(stack) };
}

// The vector a crashing "driver" holds before it faults: its platform row's line, ISA IRQ 13 - which nothing on
// the test machine raises - at `IRQ_BASE + 13`.
#[cfg(target_arch = "x86_64")]
const DRIVER_IRQ_VECTOR: u64 = 0x2d;

// The crashing driver's device: a platform row whose one resource is that line. Published once; the second
// crash test finds the same row by its identity.
#[cfg(target_arch = "x86_64")]
fn driver_crash_row() -> u64 {
	let mut description = synthetic_platform_description(b"kernel:test-crash-line");
	assert!(description.add_line(arch::platform::isa_irq_line(13)), "the line fits the row");
	publish_synthetic_platform(description).expect("the crashing driver's row is published") as u64
}

// A PLATFORM DESCRIPTION THE SUITE PUBLISHES: claimable, and answering to the hardware id the suite's DMA entry
// declares for - so a test claims it by name the way DeviceManager would.
pub(crate) fn synthetic_platform_description(identity: &[u8]) -> platform::Description {
	let mut description = platform::Description::new(abi::PLATFORM_SOURCE_KERNEL, abi::PLATFORM_STATE_CLAIMABLE, identity).expect("a test identity fits the bound");
	assert!(description.add_match(abi::MATCH_ID_HID, dma_policy::SYNTHETIC_PLATFORM_HID), "the test id fits the row");
	description
}

// Publish it through the checks and the placement a boot's description goes through: the row it became or
// joined, or None where it was refused.
pub(crate) fn publish_synthetic_platform(description: platform::Description) -> Option<usize> {
	device::add_synthetic_platform_row(device::Described { description, properties: Vec::new(), targets: Vec::new(), registers: Vec::new() })
}

// Where the no-execute probe's recorded fault lands (mirrors the FAULT_* statics).
static NX_GOT: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);
static NX_KIND: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static NX_ADDR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static NX_CODE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// Where the stack-growth probe's outcome lands: whether a fault was recorded (0 =
// clean exit), its kind/address/code, and the Domain's mapped stack bytes observed
// while the process was still alive.
static STACK_GOT: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);
static STACK_KIND: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static STACK_ADDR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static STACK_CODE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static STACK_USED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// Kernel-thread body that drops to ring 3 running the stack-growth probe with
// `pages` touches. Only the code page is mapped up front - the stack region below
// USER_STACK_TOP starts entirely unmapped, so even the probe's first store
// demand-pages. After the excursion the touched span is unmapped from the shared
// test address space (the frames themselves belong to the process, which frees
// them when it is dropped).
extern "C" fn user_stack_probe_thread_body(pages: u64) {
	use core::sync::atomic::Ordering;
	use mem::frame::{self, PAGE_SIZE};
	let code = frame::allocate().expect("user code frame");
	let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
	arch::paging::map_page(USER_CODE_VA, code, flags);
	let program = arch::usermode::program_stack_probe_bytes();
	unsafe {
		arch::paging::copy_to_user_page(USER_CODE_VA, program);
		arch::usermode::enter(USER_CODE_VA, memlayout::USER_STACK_TOP, pages);
	}
	let mut info = fault::FaultInfo { kind: 0, error_code: 0, address: 0, instruction_pointer: 0 };
	let got = unsafe { arch::syscall::invoke(syscall::SYS_FAULT_INFO_GET, &mut info as *mut fault::FaultInfo as u64, core::mem::size_of::<fault::FaultInfo>() as u64, 0, 0) };
	STACK_GOT.store(got as i64, Ordering::SeqCst);
	STACK_KIND.store(info.kind, Ordering::SeqCst);
	STACK_ADDR.store(info.address, Ordering::SeqCst);
	STACK_CODE.store(info.error_code, Ordering::SeqCst);
	if let Some(thread) = sched::current_thread() {
		STACK_USED.store(thread.process().domain().account().stack().used(), Ordering::SeqCst);
	}
	arch::paging::unmap_page(USER_CODE_VA);
	unsafe { frame::deallocate(code) };
	// Unmap whatever the probe grew (up to the whole requested span; pages past
	// the kill point were never mapped and unmap is a no-op there).
	for i in 1..=pages {
		arch::paging::unmap_page(memlayout::USER_STACK_TOP - i * PAGE_SIZE);
	}
}

// Where the register-scrub probe's outcome lands: the first 64 words of the page the ring-3 program
// wrote - on aarch64 the first is the OR of every user-visible register it could see, on riscv64 each
// word is one register - and the bitmask of kernel FP canaries the excursion failed to give back.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
static SCRUB_WORDS: [core::sync::atomic::AtomicU64; 64] = [const { core::sync::atomic::AtomicU64::new(u64::MAX) }; 64];
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
static SCRUB_FP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(u64::MAX);
// The page it writes: above the code and stack pages, and clear of the spin probe's flag page.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
const SCRUB_DATA_VA: u64 = 0x0000_0000_4000_3000;

// Kernel-thread body for the register-scrub probe (KERN-ARCH-002). It maps a third page the ring-3
// program can write its verdict into, enters ring 3 with canaries in the kernel's callee-saved FP
// registers, and records both halves of the measurement: what ring 3 could see of the kernel, and
// what the kernel got back from ring 3.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
extern "C" fn user_register_scrub_thread_body(_arg: u64) {
	use core::sync::atomic::Ordering;
	use mem::frame::{self, PAGE_SIZE};
	let code = frame::allocate().expect("user code frame");
	let stack = frame::allocate().expect("user stack frame");
	let data = frame::allocate().expect("user data frame");
	// Zeroed, so a recycled frame cannot pass for a clean verdict.
	unsafe { core::ptr::write_bytes((mem::hhdm_offset() + data) as *mut u8, 0, PAGE_SIZE as usize) };
	let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
	arch::paging::map_page(USER_CODE_VA, code, flags);
	arch::paging::map_page(USER_STACK_VA, stack, flags | arch::paging::NO_EXECUTE);
	arch::paging::map_page(SCRUB_DATA_VA, data, flags | arch::paging::NO_EXECUTE);
	let program = arch::usermode::program_register_scrub_bytes();
	let mismatch = unsafe {
		arch::paging::copy_to_user_page(USER_CODE_VA, program);
		arch::usermode::enter_measuring_fp(USER_CODE_VA, USER_STACK_VA + PAGE_SIZE, SCRUB_DATA_VA)
	};
	let page = (mem::hhdm_offset() + data) as *const u64;
	for (at, word) in SCRUB_WORDS.iter().enumerate() {
		word.store(unsafe { core::ptr::read_volatile(page.add(at)) }, Ordering::SeqCst);
	}
	SCRUB_FP.store(mismatch, Ordering::SeqCst);
	arch::paging::unmap_page(USER_CODE_VA);
	arch::paging::unmap_page(USER_STACK_VA);
	arch::paging::unmap_page(SCRUB_DATA_VA);
	unsafe { frame::deallocate(code) };
	unsafe { frame::deallocate(stack) };
	unsafe { frame::deallocate(data) };
}

// Kernel-thread body that drops to ring 3 running the no-execute probe: the
// program jumps into its writable, no-execute stack page, so the instruction
// fetch itself must page-fault (W^X). Mirrors user_fault_thread_body.
extern "C" fn user_nx_thread_body(_arg: u64) {
	use core::sync::atomic::Ordering;
	use mem::frame::{self, PAGE_SIZE};
	let code = frame::allocate().expect("user code frame");
	let stack = frame::allocate().expect("user stack frame");
	let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
	arch::paging::map_page(USER_CODE_VA, code, flags);
	arch::paging::map_page(USER_STACK_VA, stack, flags | arch::paging::NO_EXECUTE);
	let program = arch::usermode::program_nx_bytes();
	unsafe {
		arch::paging::copy_to_user_page(USER_CODE_VA, program);
		arch::usermode::enter(USER_CODE_VA, USER_STACK_VA + PAGE_SIZE, 0);
	}
	let mut info = fault::FaultInfo { kind: 0, error_code: 0, address: 0, instruction_pointer: 0 };
	let got = unsafe { arch::syscall::invoke(syscall::SYS_FAULT_INFO_GET, &mut info as *mut fault::FaultInfo as u64, core::mem::size_of::<fault::FaultInfo>() as u64, 0, 0) };
	NX_GOT.store(got as i64, Ordering::SeqCst);
	NX_KIND.store(info.kind, Ordering::SeqCst);
	NX_ADDR.store(info.address, Ordering::SeqCst);
	NX_CODE.store(info.error_code, Ordering::SeqCst);
	arch::paging::unmap_page(USER_CODE_VA);
	arch::paging::unmap_page(USER_STACK_VA);
	unsafe { frame::deallocate(code) };
	unsafe { frame::deallocate(stack) };
}

// Where an exception probe's recorded fault lands (KERN-ARCH-003, -004).
#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
static EXC_GOT: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);
#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
static EXC_KIND: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// Run one ring-3 program that raises a synchronous exception, and record what the kernel made of
// it. `arg` selects the probe: 0 is `ud2`, 1 is a divide by zero.
//
// The whole point is that reaching the end of this function AT ALL is the result: before
// KERN-ARCH-004 the exception took the fatal halt path and no core ran again.
#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
extern "C" fn user_exception_thread_body(arg: u64) {
	use core::sync::atomic::Ordering;
	use mem::frame::{self, PAGE_SIZE};
	let code = frame::allocate().expect("user code frame");
	let stack = frame::allocate().expect("user stack frame");
	let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
	arch::paging::map_page(USER_CODE_VA, code, flags);
	arch::paging::map_page(USER_STACK_VA, stack, flags | arch::paging::NO_EXECUTE);
	#[cfg(target_arch = "x86_64")]
	let program = if arg == 0 { arch::usermode::program_ud2_bytes() } else { arch::usermode::program_divide_bytes() };
	#[cfg(target_arch = "riscv64")]
	let program = match arg {
		0 => arch::usermode::program_illegal_bytes(),
		1 => arch::usermode::program_ebreak_bytes(),
		_ => arch::usermode::program_compressed_ebreak_bytes(),
	};
	unsafe {
		arch::paging::copy_to_user_page(USER_CODE_VA, program);
		arch::usermode::enter(USER_CODE_VA, USER_STACK_VA + PAGE_SIZE, 0);
	}
	let mut info = fault::FaultInfo { kind: 0, error_code: 0, address: 0, instruction_pointer: 0 };
	let got = unsafe { arch::syscall::invoke(syscall::SYS_FAULT_INFO_GET, &mut info as *mut fault::FaultInfo as u64, core::mem::size_of::<fault::FaultInfo>() as u64, 0, 0) };
	EXC_GOT.store(got as i64, Ordering::SeqCst);
	EXC_KIND.store(info.kind, Ordering::SeqCst);
	arch::paging::unmap_page(USER_CODE_VA);
	arch::paging::unmap_page(USER_STACK_VA);
	unsafe { frame::deallocate(code) };
	unsafe { frame::deallocate(stack) };
}

// A DeviceManager privilege in the calling thread's handle table.
//
// `SYS_DEVICE_CLAIM` and `SYS_DEVICE_MSIX_ACQUIRE` require one: ungated, they minted a capability to any
// device's BAR for any caller that named an index. The suite drives
// syscalls from kernel threads and there is no ring-0 exemption - a gate every test walks around is
// a gate nobody has walked through - so a test that means to acquire a device holds the authority
// like the one program that legitimately does.
pub(crate) fn device_privilege() -> u64 {
	use object::privilege::{Privilege, PrivilegeKind};
	let thread = sched::current_thread().expect("a current thread");
	let privilege = Privilege::create(PrivilegeKind::DeviceManager).expect("a test privilege");
	thread.handles().lock().try_insert_object(privilege, object::rights::Rights::ALL).expect("the privilege installs").raw()
}

// Take a device the way DeviceManager takes it, and answer with everything one binding needs.
//
// `SYS_DEVICE_ACQUIRE` is retired: it minted a `DeviceMemory` for anyone with the privilege who
// named an index, counted owners instead of having one, and answered with nothing the caller could
// later release the device by. Every test that used to call it goes through here.
//
// UNDER THE ENTRY THE REGISTRY DECLARES FOR THE DEVICE, resolved the way DeviceManager resolves it -
// the first entry whose rules admit the device - so a test claims by name like the manager does and
// the kernel's identity check is exercised rather than bypassed. A device nothing declares for is a
// device the manager could not bind either, and the claim is refused by name.
pub(crate) fn claim_device(index: u64) -> Result<abi::ClaimGrant, i64> {
	let entry = entry_for_device(index).unwrap_or([0; abi::ENTRY_NAME_LEN]);
	claim_device_as(index, &entry)
}

// The same claim, under a NAMED entry - for the fixtures whose subject is the name.
pub(crate) fn claim_device_as(index: u64, entry: &[u8; abi::ENTRY_NAME_LEN]) -> Result<abi::ClaimGrant, i64> {
	let mut grant = abi::ClaimGrant::default();
	let result = unsafe { arch::syscall::invoke(syscall::SYS_DEVICE_CLAIM, index, device_privilege(), &mut grant as *mut _ as u64, entry.as_ptr() as u64) } as i64;
	if result < 0 { Err(result) } else { Ok(grant) }
}

// Which registry entry a test would claim the device at `index` under. The synthetic devices are
// declared for by the synthetic entries; a real device by the manifest's rows.
pub(crate) fn entry_for_device(index: u64) -> Option<[u8; abi::ENTRY_NAME_LEN]> {
	let discovered = device::discovered_at(index as usize)?;
	dma_policy::entry_matching(&discovered)
}

// AND GIVE IT BACK, which the old call had no way of doing and no need to.
//
// A claim is exclusive now, so a test that takes a device and walks away leaves every later test
// that names it refused - which would be one test silently deciding what another can check.
pub(crate) fn release_device(grant: &abi::ClaimGrant) {
	unsafe { arch::syscall::invoke(syscall::SYS_DEVICE_RELEASE, grant.claim, 0, 0, 0) };
}

// Kernel-thread body for the driver-crash test: it claims its device (`row`) and acquires real driver
// resources - the row's wired line and a DMA buffer - then drops to ring 3 and faults, leaving all of it open
// so the kernel's crash cleanup is what releases the claim, silences the line and refunds the DMA. Mirrors
// user_fault_thread_body's ring-3 fault, plus the held driver resources. x86-only: its line is an ISA IRQ.
#[cfg(target_arch = "x86_64")]
extern "C" fn driver_crash_thread_body(row: u64) {
	use mem::frame::{self, PAGE_SIZE};
	let grant = claim_device(row).expect("the driver claims its device");
	unsafe {
		let irq = arch::syscall::invoke(abi::SYS_DEVICE_RESOURCE_ACQUIRE, grant.claim, abi::RESOURCE_KIND_LINE, 0, 0);
		assert!((irq as i64) > 0, "driver should bind its line");
		let dma = arch::syscall::invoke(syscall::SYS_DMA_BUFFER_CREATE, PAGE_SIZE, 0, 0, 0);
		assert!((dma as i64) > 0, "driver should create its DMA buffer");
	}
	let code = frame::allocate().expect("user code frame");
	let stack = frame::allocate().expect("user stack frame");
	let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
	arch::paging::map_page(USER_CODE_VA, code, flags);
	arch::paging::map_page(USER_STACK_VA, stack, flags | arch::paging::NO_EXECUTE);
	let program = arch::usermode::program_fault_bytes();
	unsafe {
		arch::paging::copy_to_user_page(USER_CODE_VA, program);
		arch::usermode::enter(USER_CODE_VA, USER_STACK_VA + PAGE_SIZE, 0);
	}
	// Back from the crash: drop the raw code/stack mappings. The claim, line and DMA handles
	// stay open, so the kernel's process teardown is what releases them.
	arch::paging::unmap_page(USER_CODE_VA);
	arch::paging::unmap_page(USER_STACK_VA);
	unsafe { frame::deallocate(code) };
	unsafe { frame::deallocate(stack) };
}

// A kernel thread that holds a resource and parks until its Domain is killed. It
// opens a MemoryObject (charged to its Domain) and then yields forever; once its
// Domain is killed, it observes the kill at the next yield and exits, releasing
// the object. Used by the domain-kill test.
extern "C" fn domain_parker(_arg: u64) {
	let _mo = unsafe { arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, mem::frame::PAGE_SIZE, 0, 0, 0) };
	loop {
		sched::yield_now();
	}
}

// test harness (custom_test_frameworks, runs under `cargo test` in QEMU)
pub(crate) trait Testable {
	fn run(&self);
	fn tags(&self) -> &'static [TestTag];
	// The stable identity an exact selection names. Defaults to the function name; `id = "..."`
	// overrides it so a rename does not zero the test's history.
	fn id(&self) -> &'static str;
}

macro_rules! define_test_tags {
	($($variant:ident => $name:literal),+ $(,)?) => {
		#[derive(Clone, Copy, PartialEq, Eq)]
		pub(crate) enum TestTag {
			$($variant),+
		}

		impl TestTag {
			const ALL: &'static [Self] = &[$(Self::$variant),+];

			const fn as_str(self) -> &'static str {
				match self {
					$(Self::$variant => $name),+
				}
			}

			fn parse(value: &str) -> Option<Self> {
				Self::ALL.iter().copied().find(|tag| tag.as_str() == value)
			}
		}
	};
}

define_test_tags! {
	Apic => "apic",
	ArchAarch64 => "arch-aarch64",
	ArchRiscv64 => "arch-riscv64",
	ArchX86_64 => "arch-x86_64",
	Audio => "audio",
	AudioService => "audio-service",
	Boot => "boot",
	CapabilityTcb => "capability-tcb",
	Channel => "channel",
	Component => "component",
	Console => "console",
	Config => "config",
	Dma => "dma",
	Display => "display",
	Domain => "domain",
	Drivers => "drivers",
	Dynamic => "dynamic",
	DynamicReject => "dynamic-reject",
	Filesystem => "filesystem",
	Frame => "frame",
	Handle => "handle",
	I2c => "i2c",
	Image => "image",
	Idt => "idt",
	Imgview => "imgview",
	Input => "input",
	Interrupt => "interrupt",
	Ipc => "ipc",
	Kernel => "kernel",
	Lico => "lico",
	LicoLoad => "lico-load",
	Memory => "memory",
	Mouse => "mouse",
	Network => "network",
	Numa => "numa",
	Object => "object",
	Paging => "paging",
	Pci => "pci",
	Process => "process",
	ProcessService => "process-service",
	PermissionService => "permission-service",
	Scheduler => "scheduler",
	Service => "service",
	Shell => "shell",
	Smp => "smp",
	Smoke => "smoke",
	Slow => "slow",
	Storage => "storage",
	Stress => "stress",
	Syscall => "syscall",
	Text => "text",
	Usb => "usb",
	VolumeLayout => "volume-layout",
	VolumeScope => "volume-scope",
}

pub(crate) struct TaggedTest {
	// The identity everything OUTSIDE the guest keys on: age, cost, shadow and regression history.
	//
	// It defaults to the function name and can be overridden with `id = "..."`, and the difference
	// matters the day a test is renamed - a name-derived identity zeroes all four records, silently,
	// and the graph of what has been verified starts again from nothing. An explicit id survives the
	// rename; changing one is then a deliberate act rather than a side effect of tidying.
	pub(crate) id: &'static str,
	pub(crate) tags: &'static [TestTag],
	pub(crate) run: fn(),
}

impl Testable for TaggedTest {
	fn id(&self) -> &'static str {
		self.id
	}

	fn run(&self) {
		// The ID, not the function name. Everything else that names a test - an exact selection, a
		// plan key, a history record, a shadow comparison - uses the id, and a log that used the
		// other name meant the shadow comparison had to STRIP a prefix to line the two up. That
		// worked only while the two strings differed by exactly that prefix; the moment ids became
		// namespaced it would have silently matched nothing, which is a comparison that reports
		// agreement because it compared nothing.
		serial_print!("{}...\t", self.id);
		// The clock, read either side, so "slow" and "stuck" stop being a judgement call somebody
		// makes by watching a log.
		//
		// They were exactly that, and it cost two hours: a riscv64 run that stopped producing output
		// for ten minutes was read as a livelock and chased through four subsystems, when the region
		// it was in genuinely takes minutes per test. The evidence that would have settled it in one
		// glance - how long the LAST test took - was never on the line.
		//
		// Printed only when it is worth reading. A suite where every line carries `(0.2 s)` is a
		// suite nobody reads the timings in, and the emulated targets are where the question arises.
		let started = crate::arch::tsc::now();
		(self.run)();
		let elapsed_ns = crate::arch::tsc::cycles_to_ns(crate::arch::tsc::now().wrapping_sub(started));
		// The frame allocator's two views of the pool, compared after every test.
		//
		// A bitmap allocator can hand one page to two owners, and the run table it replaced could
		// not - so this is a class of defect the suite had never had to look for. It does not show
		// up where it happens: it showed up once as an ELF header of sixteen zero bytes, in a
		// different test, four hundred allocations later. Comparing here costs a few milliseconds
		// and names the test that did it.
		if let Some((pages, first)) = crate::mem::frame::audit() {
			serial_println!("[failed]");
			panic!("the frame allocator's bitmap and its ownership record disagree about {pages} page(s) after this test, first at {first:#x}");
		}
		// One second is the threshold: below it the number is noise, above it the number is the
		// reason the suite is taking as long as it is.
		if elapsed_ns >= 1_000_000_000 {
			serial_println!("[ok] ({} s)", elapsed_ns / 1_000_000_000);
		} else {
			serial_println!("[ok]");
		}
	}

	fn tags(&self) -> &'static [TestTag] {
		self.tags
	}
}

// `covers` says what a test would CATCH, and it is read on the host rather than in the guest.
//
// `covers: X` means the test contains an assertion able to detect a regression in X's contract. It
// does NOT mean the execution path goes through X: every integration test here runs the scheduler,
// the allocator, IPC and the loader, so if touching counted, every test would cover everything and
// a selection would be the full suite wearing new metadata.
//
// The names are string literals because components are not Rust identifiers - `bin.audioconv`,
// `base-proto`. Nothing in the guest reads them; `verify-model` parses them out of this source and
// checks each one against the component graph, so a typo fails the model's gate rather than
// silently narrowing a selection. They cost no image bytes.
//
// The clause is OPTIONAL, and that is the migration rather than an oversight: a test with no
// `covers` is treated as covering everything and is therefore ALWAYS selected. Annotating a test
// can only ever make the suite cheaper, never less safe, so this can be done a file at a time
// instead of as one change to 209 call sites.
//
// TAGS AND `covers` ARE DIFFERENT INSTRUMENTS, AND THIS IS WHERE THE DIFFERENCE IS WRITTEN DOWN.
//
// `covers` answers WHAT WOULD THIS TEST CATCH. It is the change selector's handle and the only one:
// `verify-model`'s `select` reads `covers` and never looks at a tag, so retagging a test cannot move
// a `verify.sh` plan by one key.
//
// A TAG answers WHAT GROUP DOES THIS TEST BELONG TO, for a person or a gate asking for one, and it
// is what `./test.sh --tags` pulls on. Most tags are subjects; some honestly are not - `Smoke`,
// `Slow`, `Stress` and the `arch-*` tags describe how a test RUNS or where, which is a second
// legitimate kind of group. The rule is that a tag says something TRUE about the test, not that
// every tag is a subject. A test may carry several.
//
// NEITHER IS AN ASSERTION, and that is the mistake both of them get used for. Writing `covers` on a
// test that never asserts anything which fails when that component breaks moves the plan and catches
// nothing. Asking for a whole subject tag when what is wanted is five named tests buys every test
// that subject will ever acquire - which is how a gate about interrupt controllers came to run a
// 1149-second image-conversion measurement eight times. A gate that wants N named things asks for
// those N things: `TEST_SELECTION` takes ids and hard-fails on one it does not have, and
// `check-gate-oracles.sh` refuses a gate that names an id this tree no longer declares.
#[macro_export]
macro_rules! tagged_test {
	// One internal rule builds the descriptor and the four public shapes feed it, so there is
	// exactly ONE `#[test_case]` in this file however many optional clauses exist. The alternative -
	// an arm per combination - grows a descriptor per arm, and `check-test-tags.sh` exists precisely
	// to notice a `#[test_case]` that the macro did not generate.
	(@build $(#[$attr:meta])* $name:ident, [$first_tag:ident $(, $tag:ident)* $(,)?], $id:expr, $covers:expr) => {
		$(#[$attr])*
		mod $name {
			// ANONYMOUS AND DELIBERATE: it makes the covers literals part of the compile, so a
			// malformed list is a build error here rather than a parse failure on the host. It had
			// a name once, which made it look like something a reader could reach.
			const _: &[&str] = $covers;
			#[test_case]
			static CASE: $crate::tests::TaggedTest = $crate::tests::TaggedTest {
				id: $id,
				tags: &[$crate::tests::TestTag::$first_tag $(, $crate::tests::TestTag::$tag)*],
				run: super::$name,
			};
		}
	};
	// There is deliberately NO arm without `id`. It used to default to `stringify!($name)`, and all
	// 209 tests took the default - so a test's identity WAS its function name, and renaming one
	// retired its history and started a fresh key with no evidence behind it. Not a false green: the
	// loss is of trust rather than of coverage. But the design called for an identity that a rename
	// cannot destroy, and a default nobody overrides is not one.
	//
	// A missing `id` is now a compile error naming the test, which is the only enforcement that
	// cannot be forgotten.
	($(#[$attr:meta])* $name:ident, [$first_tag:ident $(, $tag:ident)* $(,)?], id = $id:literal) => {
		$crate::tagged_test!(@build $(#[$attr])* $name, [$first_tag $(, $tag)*], $id, &[]);
	};
	($(#[$attr:meta])* $name:ident, [$first_tag:ident $(, $tag:ident)* $(,)?], id = $id:literal, covers = [$($covers:literal),* $(,)?]) => {
		$crate::tagged_test!(@build $(#[$attr])* $name, [$first_tag $(, $tag)*], $id, &[$($covers),*]);
	};
}

// THE BASELINE A SUITE RUN CANNOT OTHERWISE PUBLISH.
//
// `boot_main` prints the retirement and loss counters at the end of an ordinary boot, and it is
// compiled only under `cfg(not(test))` - so a TEST kernel exits through `test_runner` and the numbers
// are never said. A gate that boots the test kernel to prove a machine "loses nothing" then had no
// value to assert and was reduced to grepping for one spelling of one warning, which the batched
// retirement path does not print and the other retirement paths do not print at all.
//
// One line, on every successful suite exit, so a gate asserts a NUMBER rather than the absence of a
// sentence. Same wording as the boot report, so one grep reads either.
fn report_retirement() {
	serial_println!("memory: {} page(s) retired for good, {} page(s) lost in all, {} free(s) refused", crate::mem::frame::retired_pages(), crate::mem::frame::lost_pages(), crate::mem::frame::refused_frees());
}

pub(crate) fn test_runner(all: &[&dyn Testable]) {
	// A RESUMED RUN: the tests after the one that failed, in a boot of their own (`TEST_AFTER`). A failed
	// test stops the suite - the panic handler reports it and exits - so a flaky test hid every test
	// after it, and the harness boots again with the ones after it, of whatever this run selected. The
	// order is the suite's own. An id this kernel does not have is a hard failure, as a selection's is.
	let tests: &[&dyn Testable] = match option_env!("TEST_AFTER").map(str::trim).filter(|value| !value.is_empty()) {
		Some(after) => match all.iter().position(|test| test.id() == after) {
			Some(at) => {
				serial_println!("resuming after {after}: the {} test(s) up to it ran in an earlier boot", at + 1);
				&all[at + 1..]
			}
			None => {
				serial_println!("test resume error: no test with id '{after}'");
				arch::exit_qemu(false);
			}
		},
		None => all,
	};
	// Exact selection first: a list of stable IDs, which is the machine's execution interface.
	//
	// Tags are the human one and they answer a different question - "everything to do with audio" -
	// which is why they cannot express a selector's answer. `verify.sh` computes an exact set of
	// PlanItemKeys and had no way to hand it over, so a scoped kernel selection ran the whole suite:
	// safe, and the reason the selection dimension paid nothing.
	//
	// An unknown ID is a HARD FAILURE. Silently running fewer tests than were asked for is the same
	// false green this whole mechanism exists against, and a renamed test is exactly how a selection
	// comes to name something that no longer exists.
	if let Some(list) = option_env!("TEST_SELECTION").filter(|value| !value.trim().is_empty()) {
		let named: Vec<&str> = list.split(',').map(str::trim).filter(|value| !value.is_empty()).collect();
		for name in &named {
			if !all.iter().any(|test| test.id() == *name) {
				serial_println!("test selection error: no test with id '{name}'");
				arch::exit_qemu(false);
			}
		}
		// The selected tests still to run: on a resumed run, the ones after the test that failed.
		let wanted: Vec<&str> = named.into_iter().filter(|name| tests.iter().any(|test| test.id() == *name)).collect();
		let mut ran = 0usize;
		serial_println!("running {} selected tests ({} total)", wanted.len(), tests.len());
		for test in tests {
			if wanted.contains(&test.id()) {
				test.run();
				ran += 1;
			}
		}
		if ran != wanted.len() {
			serial_println!("test selection error: asked for {} tests and ran {ran}", wanted.len());
			arch::exit_qemu(false);
		}
		serial_println!("test suite complete: {ran} passed");
		report_retirement();
		arch::exit_qemu(true);
	}

	let Some(filter) = option_env!("TEST_TAGS").filter(|value| !value.trim().is_empty()) else {
		serial_println!("running {} tests (all tags)", tests.len());
		for test in tests {
			test.run();
		}
		serial_println!("test suite complete: {} passed", tests.len());
		report_retirement();
		arch::exit_qemu(true);
	};

	let mut requested: Vec<TestTag> = Vec::new();
	for value in filter.split(',').map(str::trim) {
		let Some(tag) = TestTag::parse(value) else {
			serial_println!("test filter error: unknown tag '{value}'");
			arch::exit_qemu(false);
		};
		if !requested.contains(&tag) {
			requested.push(tag);
		}
	}
	serial_print!("test tags: requested={filter}, effective={filter}");
	if !requested.contains(&TestTag::Smoke) {
		serial_print!(",smoke");
	}
	serial_println!();

	let allow_slow = requested.contains(&TestTag::Slow);
	let allow_stress = requested.contains(&TestTag::Stress);
	let mut selected = 0usize;
	let mut selected_non_smoke = 0usize;
	for test in tests {
		let tags = test.tags();
		let gated = (tags.contains(&TestTag::Slow) && !allow_slow) || (tags.contains(&TestTag::Stress) && !allow_stress);
		let requested_match = tags.iter().any(|tag| requested.contains(tag));
		let smoke_match = tags.contains(&TestTag::Smoke);
		if !gated && (requested_match || smoke_match) {
			selected += 1;
			if requested_match && tags.iter().any(|tag| *tag != TestTag::Smoke) {
				selected_non_smoke += 1;
			}
		}
	}
	// A RESUMED RUN IS PAST ITS CHECK (2026-11-03): the filter's tags were held to it over the whole suite in the boot
	// that failed, and the tests after a failure may be smoke tests alone - refused here, they never ran.
	let resumed = option_env!("TEST_AFTER").is_some_and(|value| !value.trim().is_empty());
	if selected_non_smoke == 0 && !resumed {
		serial_println!("test filter error: requested tags selected no non-smoke tests");
		arch::exit_qemu(false);
	}
	serial_println!("running {selected} tests ({} skipped, {} total)", tests.len() - selected, tests.len());
	for test in tests {
		let tags = test.tags();
		let gated = (tags.contains(&TestTag::Slow) && !allow_slow) || (tags.contains(&TestTag::Stress) && !allow_stress);
		if !gated && (tags.contains(&TestTag::Smoke) || tags.iter().any(|tag| requested.contains(tag))) {
			test.run();
		}
	}
	serial_println!("test suite complete: {selected} passed");
	report_retirement();
	arch::exit_qemu(true);
}

#[cfg(target_arch = "x86_64")]
const TEST_ELF_MACHINE: u16 = 62;
#[cfg(target_arch = "aarch64")]
const TEST_ELF_MACHINE: u16 = 183;
#[cfg(target_arch = "riscv64")]
const TEST_ELF_MACHINE: u16 = 243;

#[cfg(target_arch = "x86_64")]
const TEST_RELATIVE_RELOCATION: u32 = 8;
#[cfg(target_arch = "aarch64")]
const TEST_RELATIVE_RELOCATION: u32 = 1027;
#[cfg(target_arch = "riscv64")]
const TEST_RELATIVE_RELOCATION: u32 = 3;

#[cfg(target_arch = "x86_64")]
const TEST_IMPORT_RELOCATION: u32 = 6;
#[cfg(target_arch = "aarch64")]
const TEST_IMPORT_RELOCATION: u32 = 1026;
#[cfg(target_arch = "riscv64")]
const TEST_IMPORT_RELOCATION: u32 = 5;

const fn elf_machine() -> u16 {
	TEST_ELF_MACHINE
}

const fn relative_relocation_type() -> u32 {
	TEST_RELATIVE_RELOCATION
}

const fn import_relocation_type() -> u32 {
	TEST_IMPORT_RELOCATION
}

// Spawn a userspace service from the init package and hand it the channel its
// clients reach it on ("SERVE"). Returns (boot_kernel, service_client): the report
// channel the kernel reads the service's "online" report on, and the client end the
// kernel-as-client drives the generated bindings over. The shared setup of the
// service integration tests.
fn spawn_service(name: &[u8]) -> (alloc::sync::Arc<object::channel::Channel>, alloc::sync::Arc<object::channel::Channel>) {
	use object::channel::Channel;
	use object::rights::Rights;
	let init = init_package_bytes().expect("init package module not found");
	let volume = volume_package_bytes().expect("volume package module not found");
	let package = pkg::Package::parse(init).expect("init package parses");
	let service_elf = program_elf(&package, volume, name).expect("service in the init package or volume");
	let (boot_kernel, boot_user) = Channel::create();
	let (service_server, service_client) = Channel::create();
	let _service = if bootproto::elf::Elf::parse(service_elf).is_some_and(|elf| elf.image_type == bootproto::elf::ET_DYN) {
		Some(spawn_dynamic_test_process(sched::root_domain(), service_elf, boot_user))
	} else {
		loader::spawn_elf_process(sched::root_domain(), service_elf, boot_user, Rights::ALL).expect("spawn service");
		None
	};
	// THE RIGHTS THE SUPERVISOR HANDS. A serve root reaches a real service narrowed to send,
	// receive, wait and transfer, and a service that checks its bootstrap against the generated
	// plan refuses anything wider - correctly. A harness standing in for the supervisor has to
	// stand in accurately, or the test agrees with nothing that happens on a real boot.
	send_cap(&boot_kernel, b"SERVE", service_server, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("serve bootstrap");
	// AN OPTIONAL ROLE'S TAG STILL TRAVELS, carrying nothing.
	//
	// `Optional` is not "may be omitted": these are read POSITIONALLY, so a missing message shifts
	// every read after it. DeviceService takes a DeviceManager catalogue connection it forwards the
	// binding snapshot over, and this harness has no DeviceManager - which is exactly the boot that
	// grants none, and the service answers that query with an error rather than an empty list.
	if name == b"device_service" {
		boot_kernel.send(object::channel::Message::new(b"BINDINGS".to_vec(), alloc::vec::Vec::new())).expect("bindings bootstrap");
	}
	(boot_kernel, service_client)
}

// Like `spawn_service`, but also hands the service a read-only copy of the init
// package ("PACKAGE" + length) and a placeholder "STORAGE" message with no client
// (so it falls back to loading from that package) before the serve channel - the
// bootstrap a service that launches programs (ProcessService) needs.
fn spawn_service_with_package(name: &[u8]) -> (alloc::sync::Arc<object::channel::Channel>, alloc::sync::Arc<object::channel::Channel>) {
	use object::channel::{Channel, Message};
	use object::rights::Rights;
	let init = init_package_bytes().expect("init package module not found");
	let volume = volume_package_bytes().expect("volume package module not found");
	let package = pkg::Package::parse(init).expect("init package parses");
	let service_elf = program_elf(&package, volume, name).expect("service in the init package or volume");
	let (boot_kernel, boot_user) = Channel::create();
	let (service_server, service_client) = Channel::create();
	loader::spawn_elf_process(sched::root_domain(), service_elf, boot_user, Rights::ALL).expect("spawn service");
	let pkg_obj = object::memory_object::MemoryObject::create(init.len()).expect("memory for the package");
	copy_into_object(&pkg_obj, init);
	let mut pkg_msg = alloc::vec::Vec::new();
	pkg_msg.extend_from_slice(b"PACKAGE");
	pkg_msg.extend_from_slice(&(init.len() as u64).to_le_bytes());
	send_cap(&boot_kernel, &pkg_msg, pkg_obj, Rights::READ | Rights::MAP | Rights::TRANSFER).expect("package bootstrap");
	// A "STORAGE" message carrying no client (handle 0): ProcessService reads it, finds
	// no storage client, and loads programs from the package instead.
	boot_kernel.send(Message::new(b"STORAGE".to_vec(), alloc::vec::Vec::new())).expect("storage bootstrap");
	// The same for "REGISTRY": no development registry answers here, so every launch
	// reads the volume. The message still has to arrive - the bootstrap reads its
	// handoffs in order and each read consumes whatever arrived, so a skipped one is
	// not skipped at all, it swallows the next message and then blocks forever.
	boot_kernel.send(Message::new(b"REGISTRY".to_vec(), alloc::vec::Vec::new())).expect("registry bootstrap");
	// THE RIGHTS THE SUPERVISOR HANDS. A serve root reaches a real service narrowed to send,
	// receive, wait and transfer, and a service that checks its bootstrap against the generated
	// plan refuses anything wider - correctly. A harness standing in for the supervisor has to
	// stand in accurately, or the test agrees with nothing that happens on a real boot.
	send_cap(&boot_kernel, b"SERVE", service_server, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("serve bootstrap");
	send_supervise_root(&boot_kernel).expect("supervise bootstrap");
	(boot_kernel, service_client)
}

// Little-endian field readers for decoding the proto reply bytes in the tests.
// The interface snapshot this harness answers `network.info` with: one IPv4 address, the on-link
// route it implies, a default route through the gateway, that gateway as a router, the resolver, and
// no neighbours - the shape an ordinary boot produces before anything has been resolved.
fn network_info_reply() -> alloc::vec::Vec<u8> {
	use network_proto::generated::liber::network::v1 as net;
	let scope = net::InterfaceId { index: 0, generation: 1 };
	let v4 = |a: u8, b: u8, c: u8, d: u8| net::IpAddress::V4(net::Ipv4Addr { a, b, c, d });
	let info = net::NetInfo {
		scope: scope.clone(),
		name: alloc::string::String::from("net0"),
		mac: net::MacAddr::from_octets([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]),
		mtu: 1500,
		addresses: alloc::vec![net::InterfaceAddress { addr: v4(10, 0, 2, 15), prefix_len: 24, state: net::AddressState::Preferred, preferred_seconds: u32::MAX, valid_seconds: u32::MAX }],
		routes: alloc::vec![
			net::RouteEntry { destination: v4(10, 0, 2, 0), prefix_len: 24, scope: scope.clone(), preference: net::RoutePreference::Medium, lifetime_seconds: u32::MAX, hop: net::NextHop::Direct },
			net::RouteEntry { destination: v4(0, 0, 0, 0), prefix_len: 0, scope: scope.clone(), preference: net::RoutePreference::Medium, lifetime_seconds: u32::MAX, hop: net::NextHop::Via(v4(10, 0, 2, 2)) },
		],
		routers: alloc::vec![net::RouterEntry { addr: v4(10, 0, 2, 2), scope: scope.clone(), preference: net::RoutePreference::Medium, state: net::Reachability::Reachable, lifetime_seconds: u32::MAX }],
		dns: alloc::vec![net::DnsServer { addr: v4(10, 0, 2, 3), scope: scope.clone() }],
		neighbors: alloc::vec::Vec::new(),
	};
	info.encode_vec().expect("the interface snapshot encodes")
}

fn le_u16(b: &[u8], off: usize) -> u16 {
	u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}
fn le_u32(b: &[u8], off: usize) -> u32 {
	u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}
fn le_u64(b: &[u8], off: usize) -> u64 {
	u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

#[derive(Clone, Copy)]
enum AudioServiceScenario {
	ScopeAndMixing,
	Backpressure,
	Mp3Continuity,
	DriverLoss,
	Inventory,
	MicrophoneVolume,
}

// THE CATALOGUE'S CONVERSATION, KEPT OPEN: as `serve_provider_catalogue`, but the subscription's stream is handed back
// so a scenario can publish a second provider and withdraw it.
fn serve_provider_catalogue_kept(server: &object::channel::Channel, kind: device_proto::generated::liber::device::v1::ProviderKind, provider: alloc::sync::Arc<dyn object::KernelObject>) -> Result<alloc::sync::Arc<object::channel::Channel>, &'static str> {
	use object::channel::{Channel, Message};
	use object::handle::Capability;
	use object::rights::Rights;
	let request = server.recv().map_err(|_| "no subscribe request")?;
	let corr = subscribe_correlation(&request.bytes).ok_or("the subscribe request did not decode")?;
	let (stream_server, stream_client) = Channel::create();
	let mut reply = alloc::vec::Vec::new();
	reply.extend_from_slice(&corr.to_le_bytes());
	server.send(Message::new(reply, alloc::vec![Capability::new(stream_client, Rights::ALL)])).map_err(|_| "the subscribe reply was refused")?;
	publish_provider(server, &stream_server, kind, 0, true, Some(provider))?;
	Ok(stream_server)
}

// ONE PUBLICATION ON A KEPT SUBSCRIPTION: a provider at `slot` going live - and its connection answered when the
// service asks for it - or withdrawn.
fn publish_provider(server: &object::channel::Channel, stream: &object::channel::Channel, kind: device_proto::generated::liber::device::v1::ProviderKind, slot: u32, live: bool, provider: Option<alloc::sync::Arc<dyn object::KernelObject>>) -> Result<(), &'static str> {
	use device_proto::codec as wire;
	use device_proto::generated::liber::device::v1 as device;
	use object::channel::Message;
	use object::handle::Capability;
	use object::rights::Rights;
	let info = device::ProviderInfo { kind, bus: 0, dev: 4 + slot, func: 0, binding_generation: 1, slot, provider_generation: 1, name: alloc::string::String::new().into(), live, platform: None };
	let mut frame = [0u8; 64];
	let mut frame_handles = wire::Handles::new();
	let len = device::provider_catalogue::subscribe_frame(0, &info, &mut frame, &mut frame_handles).ok_or("the provider frame did not encode")?;
	stream.send(Message::new(frame[..len].to_vec(), alloc::vec::Vec::new())).map_err(|_| "the provider frame was refused")?;
	sched::run_until_idle();
	let Some(provider) = provider else { return Ok(()) };
	let request = server.recv().map_err(|_| "no open request")?;
	let corr = subscribe_correlation(&request.bytes).ok_or("the open request did not decode")?;
	let mut reply = alloc::vec::Vec::new();
	reply.extend_from_slice(&corr.to_le_bytes());
	reply.push(1);
	reply.extend_from_slice(&0u32.to_le_bytes());
	server.send(Message::new(reply, alloc::vec![Capability::new(provider, Rights::ALL)])).map_err(|_| "the open reply was refused")?;
	Ok(())
}

fn run_audio_service_scenario(scenario: AudioServiceScenario) {
	use object::channel::{Channel, Message};
	use object::memory_object::MemoryObject;
	use object::rights::Rights;

	fn open(root: &Channel, corr: u32, rate: u32, channels: u8) -> Result<alloc::sync::Arc<Channel>, u8> {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&2u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&rate.to_le_bytes());
		request.push(channels);
		root.send(Message::new(request, alloc::vec::Vec::new())).expect("open-stream request");
		sched::run_until_idle();
		let reply = root.recv().expect("open-stream reply");
		assert_eq!(le_u32(&reply.bytes, 0), corr);
		if reply.bytes[4] == 0 {
			return Err(reply.bytes[5]);
		}
		let cap = reply.caps.first().expect("PCM stream channel");
		Ok(cap.object().into_any_arc().downcast::<Channel>().expect("PCM stream is a channel"))
	}

	fn open_scope(admin: &Channel, corr: u32) -> alloc::sync::Arc<Channel> {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&1u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		admin.send(Message::new(request, alloc::vec::Vec::new())).expect("open playback-only connection");
		sched::run_until_idle();
		let reply = admin.recv().expect("playback-only connection reply");
		assert_eq!(le_u32(&reply.bytes, 0), corr);
		assert_eq!(reply.bytes[4], 1, "playback-only connection succeeds");
		reply.caps.first().expect("playback-only connection").object().into_any_arc().downcast::<Channel>().expect("audio-stream grant is a channel")
	}

	fn launch_play(process_service: &Channel, storage: alloc::sync::Arc<Channel>, audio: alloc::sync::Arc<Channel>, argument: &[u8]) -> (alloc::sync::Arc<Channel>, alloc::sync::Arc<object::process::Process>) {
		let (bootstrap, child) = Channel::create();
		let (stdout, child_stdout) = Channel::create();
		let mut launch = alloc::vec::Vec::new();
		launch.extend_from_slice(&4u16.to_le_bytes());
		launch.extend_from_slice(&1u32.to_le_bytes());
		launch.extend_from_slice(&4u16.to_le_bytes());
		launch.extend_from_slice(b"play");
		launch.extend_from_slice(&(128u64 * 1024 * 1024).to_le_bytes());
		launch.extend_from_slice(&0u32.to_le_bytes());
		send_cap(process_service, &launch, child, Rights::ALL).expect("bounded play launch request");
		sched::run_until_idle();
		let reply = process_service.recv().expect("bounded play launch reply");
		assert_eq!(le_u32(&reply.bytes, 0), 1);
		assert_eq!(reply.bytes[4], 1, "dynamic play loaded with its providers");
		let process = reply.caps[0].object().into_any_arc().downcast::<object::process::Process>().expect("play launch returns a Process");
		send_cap(&bootstrap, b"STDOUT", child_stdout, Rights::ALL).expect("play stdout bootstrap");
		bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
		bootstrap.send(Message::new(launch_context(argument, b"vol://system"), alloc::vec::Vec::new())).expect("play argument bootstrap");
		send_cap(&bootstrap, b"SYSTEM", storage, Rights::ALL).expect("play system volume bootstrap");
		for tag in [b"MEDIA".as_slice(), b"ISO".as_slice(), b"UDF".as_slice(), b"USB".as_slice(), b"RAM".as_slice(), b"TMP".as_slice()] {
			bootstrap.send(Message::new(tag.to_vec(), alloc::vec::Vec::new())).expect("play absent volume bootstrap");
		}
		bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("volume bundle terminator");
		send_cap(&bootstrap, b"AUDIO_STREAM", audio, Rights::ALL).expect("play audio-stream bootstrap");
		bootstrap.send(Message::new(b"vol://system".to_vec(), alloc::vec::Vec::new())).expect("play cwd bootstrap");
		(stdout, process)
	}

	fn pcm(frames: usize, channels: usize, sample: i16) -> alloc::vec::Vec<u8> {
		let mut bytes = alloc::vec::Vec::with_capacity(frames * channels * 2);
		for _ in 0..frames * channels {
			bytes.extend_from_slice(&sample.to_le_bytes());
		}
		bytes
	}

	fn send_write(stream: &Channel, corr: u32, bytes: &[u8]) {
		let object = MemoryObject::create(bytes.len()).expect("PCM MemoryObject");
		copy_into_object(&object, bytes);
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&1u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
		send_cap(stream, &request, object, Rights::READ | Rights::MAP | Rights::TRANSFER).expect("PCM write request");
	}

	fn write_reply(stream: &Channel, corr: u32, frames: u32) {
		let reply = stream.recv().expect("PCM write reply");
		assert_eq!(le_u32(&reply.bytes, 0), corr);
		assert_eq!(reply.bytes[4], 1, "PCM write succeeds");
		assert_eq!(le_u32(&reply.bytes, 5), frames, "accepted source frames");
	}

	fn close_stream(stream: &Channel, corr: u32) {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&2u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		stream.send(Message::new(request, alloc::vec::Vec::new())).expect("PCM close request");
	}

	fn sample(message: &Message) -> i16 {
		i16::from_le_bytes([message.bytes[0], message.bytes[1]])
	}

	// WHAT THE STAND-IN DRIVER COUNTED, as a counting driver answers `CMD_STATS`.
	const COUNTED: driver_protocol::audio::PlaybackStats = driver_protocol::audio::PlaybackStats { underruns: 2, silent_frames: 960, feedback_q16: 48 << 16, feedback_ignored: 1 };

	// THE STAND-IN DRIVER'S NEXT MESSAGE THAT IS NOT A COUNTERS QUERY. AudioService reads the device's counters
	// when it connects, every few periods while it plays and once a stream stops, and the stand-in answers each
	// the way a counting driver does - so a scenario reads the periods it is about and nothing else.
	fn from_driver(snd: &Channel, what: &str) -> Message {
		loop {
			let message = snd.recv().expect(what);
			if message.bytes[..] != [driver_protocol::audio::CMD_STATS] {
				return message;
			}
			snd.send(Message::new(COUNTED.encode().to_vec(), alloc::vec::Vec::new())).expect("the counters answered");
			sched::run_until_idle();
		}
	}

	// THE FIRST THING A CONNECTED DEVICE IS ASKED: what it is.
	fn answer_format(snd: &Channel, format: &driver_protocol::audio::DeviceFormat) {
		let asked = snd.recv().expect("the format asked for as the device connected");
		assert_eq!(&asked.bytes[..], &[driver_protocol::audio::CMD_FORMAT], "a connected device is asked what it is before anything else");
		snd.send(Message::new(format.encode().to_vec(), alloc::vec::Vec::new())).expect("the format answered");
		sched::run_until_idle();
	}

	// THE OPERATOR'S VIEW, through the control root as `audioctl` holds it.
	fn control(root: &Channel) -> audio_proto::generated::liber::audio::v1::audio_control::Client<hardware::KernelTransport<'_>> {
		audio_proto::generated::liber::audio::v1::audio_control::Client::new(hardware::KernelTransport::new(root, 1_000))
	}

	let init = init_package_bytes().expect("init package module not found");
	let volume = volume_package_bytes().expect("volume package module not found");
	let package = pkg::Package::parse(init).expect("init package parses");
	let service_elf = program_elf(&package, volume, b"audio_service").expect("audio_service in the package or volume");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage_service.lsexe in init package");
	let process_elf = package.lookup(b"process_service.lsexe").expect("process_service.lsexe in init package");
	let (storage_boot_kernel, storage_boot_user) = Channel::create();
	let (storage_server, storage_client) = Channel::create();
	let (process_boot_kernel, process_boot_user) = Channel::create();
	let (process_server, process_client) = Channel::create();
	let (boot_kernel, boot_user) = Channel::create();
	let (service_server, service_client) = Channel::create();
	let (snd_host, snd_service) = Channel::create();
	loader::spawn_elf_process(sched::root_domain(), storage_elf, storage_boot_user, Rights::ALL).expect("spawn StorageService");
	loader::spawn_elf_process(sched::root_domain(), process_elf, process_boot_user, Rights::ALL).expect("spawn ProcessService");
	let _audio_service = spawn_dynamic_test_process(sched::root_domain(), service_elf, boot_user);
	send_ramdisk(&storage_boot_kernel, volume).expect("storage ramdisk bootstrap");
	send_cap(&storage_boot_kernel, b"SERVE", storage_server, Rights::ALL).expect("storage serve bootstrap");
	send_package(&process_boot_kernel, init).expect("process package bootstrap");
	// The development registry channel. ProcessService receives it unconditionally, so it must be
	// sent even here where nothing will ever answer on it: an absent one blocks that service in
	// its bootstrap, and every launch after it waits on a reply that cannot come.
	let (registry_server, registry_client) = Channel::create();
	core::mem::drop(registry_server);
	send_cap(&process_boot_kernel, b"STORAGE", storage_client.clone(), Rights::ALL).expect("process storage bootstrap");
	send_cap(&process_boot_kernel, b"REGISTRY", registry_client, Rights::ALL).expect("process registry bootstrap");
	send_cap(&process_boot_kernel, b"SERVE", process_server, Rights::ALL).expect("process serve bootstrap");
	send_supervise_root(&process_boot_kernel).expect("process supervise bootstrap");
	let (audio_admin, admin) = Channel::create();
	send_cap(&boot_kernel, b"ADMIN", admin, Rights::ALL).expect("audio admin bootstrap");
	// THE RIGHTS THE SUPERVISOR HANDS. A serve root reaches a real service narrowed to send,
	// receive, wait and transfer, and a service that checks its bootstrap against the generated
	// plan refuses anything wider - correctly. A harness standing in for the supervisor has to
	// stand in accurately, or the test agrees with nothing that happens on a real boot.
	send_cap(&boot_kernel, b"SERVE", service_server, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("serve bootstrap");
	// THE PROVIDER CATALOGUE, LAST, and it is how this service reaches its device now. See
	// `serve_provider_catalogue`.
	let (catalogue_server, catalogue_client) = Channel::create();
	send_cap(&boot_kernel, b"CATALOGUE", catalogue_client, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("catalogue bootstrap");
	// THE IDLE-LATENCY PRIVILEGE, which this harness has none of to give - the tag still arrives, carrying
	// nothing, because the bootstrap is read positionally and a role that is not sent swallows the next one or
	// leaves the service waiting for it. Missing, it did the second: the service never reported in.
	boot_kernel.send(Message::new(b"LATENCY".to_vec(), alloc::vec::Vec::new())).expect("latency bootstrap");
	// AND THE OBSERVATION ROOT, LAST, which this harness reads the counters back through as the System Graph does.
	let (stats_root, stats_service) = Channel::create();
	send_cap(&boot_kernel, b"STATS", stats_service, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("stats bootstrap");
	// AND THE OPERATOR ROOT, LAST: the inventory, the defaults and the levels.
	let (control_root, control_service) = Channel::create();
	send_cap(&boot_kernel, b"CONTROL", control_service, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("control bootstrap");
	sched::run_until_idle();
	let storage_online = storage_boot_kernel.recv().expect("StorageService online report");
	assert_eq!(&storage_online.bytes[..], b"StorageService: online (vol://system)");
	let online = boot_kernel.recv().expect("AudioService online report");
	assert_eq!(&online.bytes[..], b"AudioService: online");
	// AND THEN IT ASKS. The report above is sent before the subscription, so the service is parked
	// in its `subscribe` call by here - which is exactly the seam this proves: the device arrives
	// because the service went looking for it.
	let catalogue_stream = serve_provider_catalogue_kept(&catalogue_server, device_proto::generated::liber::device::v1::ProviderKind::Audio, snd_service).expect("the catalogue answered the subscription and the connection");
	sched::run_until_idle();
	// WHAT THE DEVICE IS, FIRST: the fixed 48 kHz stereo every provider spoke before it was asked.
	if matches!(scenario, AudioServiceScenario::MicrophoneVolume) {
		let asked = snd_host.recv().expect("the legacy provider's format request");
		assert_eq!(asked.bytes, [driver_protocol::audio::CMD_FORMAT]);
		snd_host.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("the old provider refuses format negotiation");
		sched::run_until_idle();
	} else {
		answer_format(&snd_host, &driver_protocol::audio::DeviceFormat::LEGACY);
	}
	// THE COUNTERS ARE READ NEXT, before anything plays - and what the observation root answers after that is what
	// the driver said, no older and no invented.
	let asked = snd_host.recv().expect("the counters asked for as the device connected");
	assert_eq!(&asked.bytes[..], &[driver_protocol::audio::CMD_STATS], "a connected device's counters are read before anything is played");
	let observed = |corr: u32| -> audio_proto::generated::liber::audio::v1::AudioResources {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&audio_proto::generated::liber::audio::v1::audio_stats::OP_RESOURCES.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		stats_root.send(Message::new(request, alloc::vec::Vec::new())).expect("an audio resources request");
		sched::run_until_idle();
		let reply = stats_root.recv().expect("an audio resources reply");
		assert_eq!(le_u32(&reply.bytes, 0), corr, "the resources echo their correlation id");
		audio_proto::generated::liber::audio::v1::AudioResources::decode(&reply.bytes[4..]).expect("the resources decode")
	};
	assert!(!observed(90).counted, "nothing is counted before the driver has answered");
	snd_host.send(Message::new(COUNTED.encode().to_vec(), alloc::vec::Vec::new())).expect("the counters answered");
	sched::run_until_idle();
	let counted = observed(91);
	assert_eq!((counted.counted, counted.underruns, counted.silent_frames, counted.feedback_q16, counted.feedback_ignored), (true, 2, 960, 48 << 16, 1), "the observation root answers what the driver counted");
	match scenario {
		AudioServiceScenario::ScopeAndMixing => {
			assert!(open(&service_client, 1, 4_000, 1).is_err(), "unsupported sample rate is refused");
			let scoped = open_scope(&audio_admin, 30);
			let mut denied_beep = alloc::vec::Vec::new();
			denied_beep.extend_from_slice(&1u16.to_le_bytes());
			denied_beep.extend_from_slice(&31u32.to_le_bytes());
			denied_beep.extend_from_slice(&440u16.to_le_bytes());
			denied_beep.extend_from_slice(&10u32.to_le_bytes());
			scoped.send(Message::new(denied_beep, alloc::vec::Vec::new())).expect("scoped beep request");
			sched::run_until_idle();
			let denied = scoped.recv().expect("scoped beep denial");
			assert_eq!(denied.bytes[4], 0, "audio-stream scope denies beep");
			let scoped_stream = open(&scoped, 32, 48_000, 2).expect("audio-stream scope permits playback");
			drop(scoped_stream);

			let stereo = open(&service_client, 2, 48_000, 2).expect("48 kHz stereo stream");
			let mono = open(&service_client, 3, 24_000, 1).expect("24 kHz mono stream");
			send_write(&stereo, 4, &pcm(1_536, 2, 30_000));
			sched::run_until_idle();
			write_reply(&stereo, 4, 1_536);
			let first = from_driver(&snd_host, "first hardware period");
			assert_eq!(first.bytes.len(), 2_048);
			assert_eq!(sample(&first), 30_000, "first stream plays alone");

			send_write(&mono, 5, &pcm(512, 1, 3_000));
			let mut beep = alloc::vec::Vec::new();
			beep.extend_from_slice(&1u16.to_le_bytes());
			beep.extend_from_slice(&6u32.to_le_bytes());
			beep.extend_from_slice(&1_000u16.to_le_bytes());
			beep.extend_from_slice(&30u32.to_le_bytes());
			service_client.send(Message::new(beep, alloc::vec::Vec::new())).expect("beep request");
			sched::run_until_idle();
			write_reply(&mono, 5, 512);
			let beep_reply = service_client.recv().expect("beep reply");
			assert_eq!(beep_reply.bytes[4], 1, "beep queues into the mixer");

			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("first period ACK");
			sched::run_until_idle();
			let second = from_driver(&snd_host, "mixed second period");
			assert_eq!(sample(&second), i16::MAX, "two streams plus beep saturate instead of wrapping");
			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("second period ACK");
			sched::run_until_idle();
			let third = from_driver(&snd_host, "resampled third period");
			assert_eq!(sample(&third), 27_000, "24 kHz mono is duplicated and survives for two output periods");

			close_stream(&stereo, 7);
			close_stream(&mono, 8);
			sched::run_until_idle();
			assert_eq!(stereo.recv().expect("stereo close reply").bytes[4], 1);
			assert_eq!(mono.recv().expect("mono close reply").bytes[4], 1);
			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("third period ACK");
			sched::run_until_idle();
			let fourth = from_driver(&snd_host, "beep tail period");
			assert_eq!(sample(&fourth), 6_000, "beep continues through the shared mixer after streams drain");
			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("fourth period ACK");
			sched::run_until_idle();
			let stop = from_driver(&snd_host, "hardware stop sentinel");
			assert!(stop.bytes.is_empty(), "idle mixer releases the hardware stream");
			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("stop ACK");
			sched::run_until_idle();
		}
		AudioServiceScenario::Backpressure => {
			let bounded = open(&service_client, 9, 48_000, 2).expect("bounded stream");
			send_write(&bounded, 10, &pcm(4_096, 2, 100));
			sched::run_until_idle();
			write_reply(&bounded, 10, 4_096);
			let period = from_driver(&snd_host, "bounded period one");
			assert_eq!(sample(&period), 100);
			send_write(&bounded, 11, &pcm(512, 2, 100));
			sched::run_until_idle();
			write_reply(&bounded, 11, 512);
			send_write(&bounded, 12, &pcm(512, 2, 100));
			sched::run_until_idle();
			assert!(bounded.recv().is_err(), "full queue defers the write reply");
			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("bounded period one ACK");
			sched::run_until_idle();
			let period = from_driver(&snd_host, "bounded period two");
			assert_eq!(sample(&period), 100);
			assert!(bounded.recv().is_err(), "one ACK has not yet made bounded capacity visible");
			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("bounded period two ACK");
			sched::run_until_idle();
			write_reply(&bounded, 12, 512);
			let period = from_driver(&snd_host, "bounded period three");
			assert_eq!(sample(&period), 100);
			drop(bounded);
			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("bounded period three ACK");
			sched::run_until_idle();
			let stop = from_driver(&snd_host, "peer-close stop sentinel");
			assert!(stop.bytes.is_empty(), "peer-close drops queued source frames before another period");
			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("peer-close stop ACK");
			sched::run_until_idle();
		}
		AudioServiceScenario::Mp3Continuity => {
			let mp3_scope = open_scope(&audio_admin, 43);
			let (_mp3_stdout, mp3_process) = launch_play(&process_client, storage_client, mp3_scope, b"vol://system/audio/test.mp3");
			sched::run_until_idle();
			let mut mp3_period = from_driver(&snd_host, "MP3 first hardware period");
			assert!(!mp3_period.bytes.is_empty(), "MP3 starts with an audio period");
			let mut mp3_periods = 1u32;
			while mp3_periods < 12 {
				snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("MP3 period ACK");
				sched::run_until_idle();
				mp3_period = from_driver(&snd_host, "next MP3 period");
				assert!(!mp3_period.bytes.is_empty(), "MP3 queue underrun stopped the hardware stream");
				mp3_periods += 1;
			}
			mp3_process.set_int_pending();
			for thread in mp3_process.live_threads() {
				sched::wake_thread(&thread);
			}
			let mut mp3_tail = 0u32;
			loop {
				snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("MP3 tail ACK");
				sched::run_until_idle();
				mp3_period = from_driver(&snd_host, "MP3 tail period or stop");
				if mp3_period.bytes.is_empty() {
					break;
				}
				mp3_tail += 1;
				assert!(mp3_tail <= 64, "interrupted MP3 leaves at most the bounded accepted queue tail");
			}
			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("MP3 stop ACK");
			sched::run_until_idle();
			assert!(mp3_process.is_terminated(), "interrupted MP3 player closes and exits");
		}
		// A STREAM NEVER ENDS BECAUSE ITS DEVICE LEFT: with no device at all it keeps accepting, and what it plays goes
		// into silence on the host's timer, counted - and a stream opened with no device at all is accepted the same way.
		AudioServiceScenario::DriverLoss => {
			let kept = open(&service_client, 13, 48_000, 2).expect("stream before driver crash");
			send_write(&kept, 14, &pcm(512, 2, 200));
			sched::run_until_idle();
			write_reply(&kept, 14, 512);
			let period = from_driver(&snd_host, "period pending at driver crash");
			assert_eq!(sample(&period), 200);
			drop(snd_host);
			sched::run_until_idle();
			assert!(!kept.is_peer_closed(), "a stream outlives its device");
			send_write(&kept, 15, &pcm(1_024, 2, 200));
			sched::run_until_idle();
			write_reply(&kept, 15, 1_024);
			let late = open(&service_client, 16, 48_000, 2).expect("a stream opens with no device at all");
			assert!(control(&control_root).devices().expect("the inventory").is_empty(), "the device is gone from the inventory");
			for _ in 0..40 {
				advance_clock(1);
				sched::run_until_idle();
			}
			let counters = control(&control_root).counters().expect("the counters");
			assert!(counters.silent_frames >= 1_024, "what the stream played with no device was counted as silence: {}", counters.silent_frames);
			let streams = control(&control_root).streams().expect("the streams");
			assert!(streams.iter().all(|stream| stream.device.is_none()), "every stream plays on no device");
			drop(late);
		}
		AudioServiceScenario::MicrophoneVolume => {
			use audio_proto::generated::liber::audio::v1::{Error, audio, pcm_capture};
			use driver_protocol::audio::{CMD_CAPTURE, CMD_CAPTURE_STOP, DeviceFormat};

			// The real public capture channel is answered by a legacy provider's unscaled samples.
			// Read the complete returned period: a cached getter alone cannot prove gain is applied.
			fn captured(capture: &Channel, snd: &Channel, correlation: u32, expected: i16) {
				let request = [pcm_capture::OP_READ.to_le_bytes().as_slice(), &correlation.to_le_bytes()].concat();
				capture.send(Message::new(request, alloc::vec::Vec::new())).expect("capture read");
				sched::run_until_idle();
				assert_eq!(from_driver(snd, "capture request at the provider").bytes, [CMD_CAPTURE]);
				snd.send(Message::new(pcm(512, 2, 20_000), alloc::vec::Vec::new())).expect("unscaled captured period");
				sched::run_until_idle();
				let reply = capture.recv().expect("captured PCM reaches its public client");
				assert_eq!(le_u32(&reply.bytes, 0), correlation);
				assert_eq!(reply.bytes[4], 1, "capture read succeeds");
				assert_eq!(le_u16(&reply.bytes, 5), 2_048, "the complete stereo period is returned");
				assert_eq!(reply.bytes.len(), 2_055);
				assert!(reply.caps.is_empty(), "capture returns bytes, not capabilities");
				assert!(reply.bytes[7..].chunks_exact(2).all(|pair| i16::from_le_bytes([pair[0], pair[1]]) == expected), "every captured sample has the microphone gain");
			}

			fn played(stream: &Channel, snd: &Channel, correlation: u32, expected: i16) {
				send_write(stream, correlation, &pcm(512, 2, 20_000));
				sched::run_until_idle();
				write_reply(stream, correlation, 512);
				let period = from_driver(snd, "playback period at the provider");
				assert_eq!(period.bytes.len(), 2_048);
				assert!(period.bytes.chunks_exact(2).all(|pair| i16::from_le_bytes([pair[0], pair[1]]) == expected), "playback keeps its own gain");
				snd.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("playback period acknowledged");
				sched::run_until_idle();
				assert!(from_driver(snd, "playback stop").bytes.is_empty());
				snd.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("playback stop acknowledged");
				sched::run_until_idle();
			}

			let first = control(&control_root).devices().expect("the legacy device inventory")[0].id;
			let capture_request = [audio::OP_OPEN_CAPTURE_FROM.to_le_bytes().as_slice(), &70u32.to_le_bytes(), &first.to_le_bytes(), &48_000u32.to_le_bytes(), &[2]].concat();
			service_client.send(Message::new(capture_request, alloc::vec::Vec::new())).expect("open a capture on the named device");
			sched::run_until_idle();
			let opened = service_client.recv().expect("capture open reply");
			assert_eq!(le_u32(&opened.bytes, 0), 70);
			assert_eq!(opened.bytes[4], 1);
			let capture = opened.caps.first().expect("capture capability").object().into_any_arc().downcast::<Channel>().expect("capture channel");
			let playback = open(&service_client, 71, 48_000, 2).expect("playback on the same device");

			assert_eq!(control(&control_root).set_volume(&first, &50), Some(Ok(())));
			assert_eq!(control(&control_root).microphone_volume(&first), Some(Ok(50)), "legacy software capture follows the combined device level");
			captured(&capture, &snd_host, 72, 5_000);
			assert_eq!(control(&control_root).set_volume(&first, &100), Some(Ok(())));
			assert_eq!(control(&control_root).microphone_volume(&first), Some(Ok(100)), "reading the microphone level did not opt into separate control");
			captured(&capture, &snd_host, 73, 20_000);

			assert_eq!(control(&control_root).set_microphone_volume(&first, &50), Some(Ok(())));
			assert_eq!(control(&control_root).microphone_volume(&first), Some(Ok(50)));
			assert_eq!(control(&control_root).devices().expect("inventory after microphone set")[0].volume, 100, "microphone gain does not replace speaker volume");
			captured(&capture, &snd_host, 74, 5_000);
			played(&playback, &snd_host, 75, 20_000);
			assert_eq!(control(&control_root).set_volume(&first, &25), Some(Ok(())));
			assert_eq!(control(&control_root).microphone_volume(&first), Some(Ok(50)), "later speaker changes leave the explicit microphone gain alone");
			captured(&capture, &snd_host, 76, 5_000);
			played(&playback, &snd_host, 77, 1_250);

			assert_eq!(control(&control_root).set_microphone_volume(&first, &101), Some(Err(Error::Invalid)));
			assert_eq!(control(&control_root).microphone_volume(&u32::MAX), Some(Err(Error::NotFound)));
			assert_eq!(control(&control_root).set_microphone_volume(&u32::MAX, &50), Some(Err(Error::NotFound)));
			assert_eq!(control(&control_root).microphone_volume(&first), Some(Ok(50)), "refusals do not change the last valid gain");
			for (correlation, level, sample) in [(78, 0, 0), (79, 100, 20_000)] {
				assert_eq!(control(&control_root).set_microphone_volume(&first, &level), Some(Ok(())));
				assert_eq!(control(&control_root).microphone_volume(&first), Some(Ok(level)));
				captured(&capture, &snd_host, correlation, sample);
			}
			assert_eq!(control(&control_root).devices().expect("inventory after microphone bounds")[0].volume, 25);

			let (output_host, output_service) = Channel::create();
			publish_provider(&catalogue_server, &catalogue_stream, device_proto::generated::liber::device::v1::ProviderKind::Audio, 1, true, Some(output_service)).expect("an output-only provider");
			sched::run_until_idle();
			answer_format(&output_host, &DeviceFormat { input: None, ..DeviceFormat::LEGACY });
			let output = control(&control_root).devices().expect("the output-only device inventory").iter().find(|device| device.id != first).expect("the new device").id;
			assert_eq!(control(&control_root).microphone_volume(&output), Some(Err(Error::Invalid)));
			assert_eq!(control(&control_root).set_microphone_volume(&output, &50), Some(Err(Error::Invalid)));
			assert_eq!(control(&control_root).microphone_volume(&first), Some(Ok(100)), "another device's refusal leaves this microphone alone");

			capture.send(Message::new([pcm_capture::OP_CLOSE.to_le_bytes().as_slice(), &80u32.to_le_bytes()].concat(), alloc::vec::Vec::new())).expect("close capture");
			sched::run_until_idle();
			assert_eq!(capture.recv().expect("capture close reply").bytes[4], 1);
			assert_eq!(from_driver(&snd_host, "capture stop").bytes, [CMD_CAPTURE_STOP]);
			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("capture stop acknowledged");
			sched::run_until_idle();
			publish_provider(&catalogue_server, &catalogue_stream, device_proto::generated::liber::device::v1::ProviderKind::Audio, 0, false, None).expect("the microphone provider leaves");
			sched::run_until_idle();
			assert_eq!(control(&control_root).microphone_volume(&first), Some(Err(Error::NotFound)));
			assert_eq!(control(&control_root).set_microphone_volume(&first, &50), Some(Err(Error::NotFound)));
		}
		// THE INVENTORY AND THE ROUTING RULE: a second provider in a format of its own arrives and takes the default, a
		// stream plays on it at its rate and channel count, its level is applied here, and when it is withdrawn the
		// stream moves back to the first device - never ending.
		AudioServiceScenario::Inventory => {
			use driver_protocol::audio::{DeviceFormat, PcmFormat};
			let voice = PcmFormat { rate: 16_000, channels: 1 };
			let narrow = DeviceFormat { output: Some(voice), input: Some(voice), period_bytes: 320, latency_us: 20_000, hardware_volume: false, volume: 100 };
			let (snd2_host, snd2_service) = Channel::create();
			publish_provider(&catalogue_server, &catalogue_stream, device_proto::generated::liber::device::v1::ProviderKind::Audio, 1, true, Some(snd2_service)).expect("the second provider published and connected");
			sched::run_until_idle();
			answer_format(&snd2_host, &narrow);
			let devices = control(&control_root).devices().expect("the inventory");
			assert_eq!(devices.len(), 2, "both providers are devices");
			let second = devices.iter().find(|device| device.output.as_ref().is_some_and(|format| format.rate == 16_000)).expect("the second device, at its own rate");
			assert!(second.default_output && second.default_input, "the device that arrived is the default");
			assert_eq!(second.latency_us, 20_000);
			let first = devices.iter().find(|device| device.id != second.id).expect("the first device").id;
			let second = second.id;
			let stream = open(&service_client, 40, 48_000, 2).expect("a stream on the default");
			send_write(&stream, 41, &pcm(3_000, 2, 20_000));
			sched::run_until_idle();
			write_reply(&stream, 41, 3_000);
			let period = from_driver(&snd2_host, "a period at the second device's own format");
			assert_eq!(period.bytes.len(), 320, "ten milliseconds of 16 kHz mono");
			assert_eq!(sample(&period), 20_000, "stereo mixed down to the device's one channel");
			assert_eq!(control(&control_root).set_volume(&second, &50), Some(Ok(())), "the level is set");
			snd2_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("the period ACK");
			sched::run_until_idle();
			let period = from_driver(&snd2_host, "a period at half the level");
			assert_eq!(sample(&period), 5_000, "level 50 is a quarter of the amplitude, applied here");
			// THE DRIVER GOES THE WAY A HOT-UNPLUGGED ONE DOES: it answers the period and is gone before the next one is
			// sent - so the service's next request is the one that finds the channel closed - and the withdrawal follows.
			snd2_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("the last period ACK");
			drop(snd2_host);
			sched::run_until_idle();
			publish_provider(&catalogue_server, &catalogue_stream, device_proto::generated::liber::device::v1::ProviderKind::Audio, 1, false, None).expect("the second provider withdrawn");
			sched::run_until_idle();
			let devices = control(&control_root).devices().expect("the inventory");
			assert_eq!(devices.len(), 1, "the withdrawn device left");
			assert!(devices[0].id == first && devices[0].default_output, "the device it displaced is the default again");
			let period = from_driver(&snd_host, "the stream back on the first device");
			assert_eq!(period.bytes.len(), 2_048);
			assert_eq!(sample(&period), 20_000, "at the first device's own level");
			assert!(control(&control_root).counters().expect("the counters").moves >= 1, "the move counted");
			assert!(!stream.is_peer_closed(), "the stream never ended");
			snd_host.send(Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("the period ACK");
			sched::run_until_idle();
		}
	}
}

fn run_process_service_requests(starts: &[(u32, &[u8])], list_correlation: Option<u32>) -> (alloc::vec::Vec<alloc::vec::Vec<u8>>, Option<alloc::vec::Vec<u8>>) {
	use object::channel::Message;

	let (boot_kernel, service_client) = spawn_service_with_package(b"process_service");
	for &(correlation, name) in starts {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&1u16.to_le_bytes());
		request.extend_from_slice(&correlation.to_le_bytes());
		request.extend_from_slice(&(name.len() as u16).to_le_bytes());
		request.extend_from_slice(name);
		service_client.send(Message::new(request, alloc::vec::Vec::new())).expect("start request");
	}
	if let Some(correlation) = list_correlation {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&2u16.to_le_bytes());
		request.extend_from_slice(&correlation.to_le_bytes());
		service_client.send(Message::new(request, alloc::vec::Vec::new())).expect("list request");
	}
	service_client.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("quit sentinel");
	sched::run_until_idle();
	let online = boot_kernel.recv().expect("ProcessService online report");
	assert_eq!(&online.bytes[..], b"ProcessService: online", "ProcessService reports in");
	let replies = starts.iter().map(|_| service_client.recv().expect("start reply").bytes).collect();
	let list = list_correlation.map(|_| service_client.recv().expect("list reply").bytes);
	(replies, list)
}

// How many processes ProcessService reports as live right now. Separate from
// `run_process_service_requests` because that one drives a whole session and reads its
// replies at the end; asking the same question twice around a termination needs the answer
// in hand before the next step runs.
fn process_service_list_len(service_client: &alloc::sync::Arc<object::channel::Channel>, correlation: u32) -> u16 {
	use object::channel::Message;

	let mut request = alloc::vec::Vec::new();
	request.extend_from_slice(&2u16.to_le_bytes());
	request.extend_from_slice(&correlation.to_le_bytes());
	service_client.send(Message::new(request, alloc::vec::Vec::new())).expect("list request");
	sched::run_until_idle();
	let reply = service_client.recv().expect("list reply").bytes;
	assert_eq!(le_u32(&reply, 0), correlation, "list reply echoes the correlation id");
	assert_eq!(reply[4], 1, "list succeeded");
	le_u16(&reply, 5)
}

// The budgets ProcessService reports for the Domains it is accounting, as (name, memory limit)
// per budget. Decoded by hand against the generated wire form rather than through a client,
// because the kernel harness speaks to services over raw channels: a reply is a correlation,
// a success byte, a u16 count, then per budget a length-prefixed name and a u16-counted list
// of {type: u8, used: u64, limit: u64}. Only the memory line is returned, which is the one a
// launch limit is stated in.
fn process_service_accounting(service_client: &alloc::sync::Arc<object::channel::Channel>, correlation: u32) -> alloc::vec::Vec<(alloc::vec::Vec<u8>, u64)> {
	use object::channel::Message;

	let mut request = alloc::vec::Vec::new();
	request.extend_from_slice(&5u16.to_le_bytes());
	request.extend_from_slice(&correlation.to_le_bytes());
	service_client.send(Message::new(request, alloc::vec::Vec::new())).expect("accounting request");
	sched::run_until_idle();
	let reply = service_client.recv().expect("accounting reply").bytes;
	assert_eq!(le_u32(&reply, 0), correlation, "accounting reply echoes the correlation id");
	assert_eq!(reply[4], 1, "accounting succeeded");
	let mut out = alloc::vec::Vec::new();
	let mut at = 7usize;
	for _ in 0..le_u16(&reply, 5) {
		let name_len = le_u16(&reply, at) as usize;
		at += 2;
		let name = reply[at..at + name_len].to_vec();
		at += name_len;
		let lines = le_u16(&reply, at) as usize;
		at += 2;
		let mut memory_limit = 0u64;
		for _ in 0..lines {
			let kind = reply[at];
			let limit = le_u64(&reply, at + 9);
			if kind == 0 {
				memory_limit = limit;
			}
			at += 17;
		}
		out.push((name, memory_limit));
	}
	out
}

fn assert_process_start_reply(reply: &[u8], correlation: u32, artifact: &[u8]) {
	assert_eq!(le_u32(reply, 0), correlation, "start reply echoes the correlation id");
	assert_eq!(reply[4], 1, "start succeeded");
	assert!(le_u64(reply, 5) >= 1, "the started process has a koid");
	let name_len = le_u16(reply, 13) as usize;
	assert_eq!(&reply[15..15 + name_len], artifact, "the launch reports the canonical artifact name");
}

fn start_process_service_from_volume(volume: &[u8]) -> (alloc::sync::Arc<object::channel::Channel>, alloc::sync::Arc<object::channel::Channel>, alloc::sync::Arc<object::channel::Channel>) {
	use object::channel::Channel;
	use object::rights::Rights;

	let (_, package) = scenario_packages().expect("scenario packages");
	let init = init_package_bytes().expect("init package module not found");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage_service.lsexe in the init package");
	let process_elf = package.lookup(b"process_service.lsexe").expect("process_service.lsexe in the init package");

	let (storage_boot_kernel, storage_boot_user) = Channel::create();
	let (process_boot_kernel, process_boot_user) = Channel::create();
	let (storage_server, storage_client) = Channel::create();
	let (process_server, process_client) = Channel::create();

	let domain = sched::root_domain();
	loader::spawn_elf_process(domain.clone(), storage_elf, storage_boot_user, Rights::ALL).expect("spawn StorageService");
	loader::spawn_elf_process(domain, process_elf, process_boot_user, Rights::ALL).expect("spawn ProcessService");
	send_ramdisk(&storage_boot_kernel, volume).expect("storage ramdisk bootstrap");
	send_cap(&storage_boot_kernel, b"SERVE", storage_server, Rights::ALL).expect("storage serve bootstrap");
	send_package(&process_boot_kernel, init).expect("process package bootstrap");
	// The development registry channel. ProcessService receives it unconditionally, so it must be
	// sent even here where nothing will ever answer on it: an absent one blocks that service in
	// its bootstrap, and every launch after it waits on a reply that cannot come.
	let (registry_server, registry_client) = Channel::create();
	core::mem::drop(registry_server);
	send_cap(&process_boot_kernel, b"STORAGE", storage_client.clone(), Rights::ALL).expect("process storage bootstrap");
	send_cap(&process_boot_kernel, b"REGISTRY", registry_client, Rights::ALL).expect("process registry bootstrap");
	send_cap(&process_boot_kernel, b"SERVE", process_server, Rights::ALL).expect("process serve bootstrap");
	send_supervise_root(&process_boot_kernel).expect("process supervise bootstrap");
	(process_boot_kernel, storage_boot_kernel, process_client)
}

fn launch_dynamic_for_measurement(process_client: &alloc::sync::Arc<object::channel::Channel>, name: &[u8], correlation: u32) -> (alloc::sync::Arc<object::process::Process>, alloc::sync::Arc<object::channel::Channel>, u64) {
	use object::channel::Channel;
	use object::process::Process;
	use object::rights::Rights;

	let (bootstrap_kernel, bootstrap_user) = Channel::create();
	let mut request = alloc::vec::Vec::new();
	request.extend_from_slice(&3u16.to_le_bytes());
	request.extend_from_slice(&correlation.to_le_bytes());
	request.extend_from_slice(&(name.len() as u16).to_le_bytes());
	request.extend_from_slice(name);
	request.extend_from_slice(&0u32.to_le_bytes());
	let started = arch::tsc::now();
	send_cap(process_client, &request, bootstrap_user, Rights::ALL).expect("measured launch request");
	sched::run_until_idle();
	let reply = process_client.recv().expect("measured launch reply");
	assert_eq!(le_u32(&reply.bytes, 0), correlation);
	assert_eq!(reply.bytes[4], 1, "measured dynamic executable loaded");
	let process = reply.caps[0].object().into_any_arc().downcast::<Process>().expect("measured launch capability is a Process");
	let elapsed = arch::tsc::cycles_to_ns(arch::tsc::now().wrapping_sub(started));
	(process, bootstrap_kernel, elapsed)
}

// The footprint is asserted as a relation between two launches, never as an absolute page
// count. Counts are 4 kB quanta: adding a line of code grows a section by a few dozen bytes,
// which crosses a page boundary often enough that a pinned number fails on ordinary edits, and
// each target compiles to different instruction sizes so every number needs one value per
// architecture. Worse, an absolute count cannot tell a boundary landing one page over from a
// regression that stopped sharing altogether - it fails identically for both. What the numbers
// were there to protect is proven directly below and in
// `dynamic_process_service_loads_programs_from_system_bin`, by comparing the physical frame two
// concurrent processes map: if sharing breaks, that comparison fails and says so.
fn measure_dynamic_wave_launch(process_client: &alloc::sync::Arc<object::channel::Channel>, wave: u8, name: &[u8], correlation: u32) {
	let (first, first_bootstrap, first_ns) = launch_dynamic_for_measurement(process_client, name, correlation);
	let (second, second_bootstrap, warm_ns) = launch_dynamic_for_measurement(process_client, name, correlation + 1);
	let private_pages = first.private_image_pages();
	let shared_pages = first.shared_image_pages();
	assert!(first_ns != 0 && warm_ns != 0, "wave launch timings are nonzero");
	assert!(shared_pages != 0, "a dynamic launch maps immutable image pages to share");
	assert_eq!(second.private_image_pages(), private_pages, "repeated wave launch has the same private footprint");
	assert_eq!(second.shared_image_pages(), shared_pages, "repeated wave launch has the same shared footprint");
	drop(first_bootstrap);
	drop(second_bootstrap);
	sched::run_until_idle();
	assert!(first.is_terminated() && second.is_terminated(), "wave representatives exit after bootstrap closure");
	let first_provider_frame = first.address_space().unmap(0x2000_0000).expect("first wave representative lsrt text page");
	let second_provider_frame = second.address_space().unmap(0x2000_0000).expect("second wave representative lsrt text page");
	assert_eq!(first_provider_frame, second_provider_frame, "repeated wave launches share one physical lsrt text page");
	crate::serial_println!("dynamic-wave-perf: wave={} tool={} first={}ns warm={}ns private-pages={} shared-pages={}", wave, core::str::from_utf8(name).unwrap_or("invalid"), first_ns, warm_ns, private_pages, shared_pages);
}

fn assert_unrelated_dynamic_consumers_share(process_client: &alloc::sync::Arc<object::channel::Channel>, first_name: &[u8], second_name: &[u8], correlation: u32, provider_address: u64, provider: &str) {
	let (first, first_bootstrap, _) = launch_dynamic_for_measurement(process_client, first_name, correlation);
	let (second, second_bootstrap, _) = launch_dynamic_for_measurement(process_client, second_name, correlation + 1);
	drop(first_bootstrap);
	drop(second_bootstrap);
	sched::run_until_idle();
	assert!(first.is_terminated() && second.is_terminated(), "unrelated dynamic consumers exit after bootstrap closure");
	let first_frame = first.address_space().unmap(provider_address).expect("first unrelated consumer provider text page");
	let second_frame = second.address_space().unmap(provider_address).expect("second unrelated consumer provider text page");
	assert_eq!(first_frame, second_frame, "unrelated dynamic consumers share one physical {provider} text page");
}

fn replace_dynamic_needed(volume: &mut [u8], artifact: &[u8], expected: &str, replacement: &str) {
	assert_eq!(expected.len(), replacement.len(), "dynamic dependency replacement changes ELF string layout");
	let volume_base = volume.as_ptr() as usize;
	let offset = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let bytes = archive.lookup(artifact).expect("dynamic test executable is staged");
		let elf = bootproto::elf::Elf::parse(bytes).expect("dynamic test executable is ELF");
		let dynamic = elf.dynamic_info().expect("dynamic test executable metadata parses").expect("dynamic test executable has PT_DYNAMIC");
		let dependency = elf.needed_names(&dynamic).expect("dynamic test executable dependencies parse").find(|name| *name == expected).expect("dynamic test executable names expected provider");
		dependency.as_ptr() as usize - volume_base
	};
	volume[offset..offset + replacement.len()].copy_from_slice(replacement.as_bytes());
}

fn duplicate_dynamic_needed(volume: &mut [u8], artifact: &[u8]) {
	let volume_base = volume.as_ptr() as usize;
	let (offset, replacement) = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let bytes = archive.lookup(artifact).expect("duplicate edge test executable is staged");
		let elf = bootproto::elf::Elf::parse(bytes).expect("duplicate edge test executable is ELF");
		let segment = (0..elf.segment_count())
			.find_map(|index| {
				let segment = elf.segment(index)?;
				(segment.p_type == bootproto::elf::PT_DYNAMIC).then_some(segment)
			})
			.expect("duplicate edge test executable has PT_DYNAMIC");
		let needed: alloc::vec::Vec<(usize, u64)> = elf.dynamic_entries().expect("duplicate edge test dynamic entries parse").expect("duplicate edge test executable has one dynamic table").enumerate().filter_map(|(index, entry)| (entry.tag == bootproto::elf::DT_NEEDED).then_some((index, entry.value))).collect();
		assert!(needed.len() >= 2, "duplicate edge test executable has two providers");
		let (_, first_value) = needed[0];
		let (second_index, second_value) = needed[1];
		let entry_len = core::mem::size_of::<bootproto::elf::DynamicEntry>();
		let tag_len = core::mem::size_of::<i64>();
		let value_offset = usize::try_from(segment.p_offset).expect("duplicate edge dynamic offset fits") + second_index * entry_len + tag_len;
		assert_eq!(i64::from_le_bytes(bytes[value_offset - tag_len..value_offset].try_into().expect("duplicate edge tag bytes")), bootproto::elf::DT_NEEDED);
		assert_eq!(u64::from_le_bytes(bytes[value_offset..value_offset + core::mem::size_of::<u64>()].try_into().expect("duplicate edge value bytes")), second_value);
		(bytes.as_ptr() as usize - volume_base + value_offset, first_value)
	};
	volume[offset..offset + core::mem::size_of::<u64>()].copy_from_slice(&replacement.to_le_bytes());
}

fn swap_dynamic_needed_order(volume: &mut [u8], artifact: &[u8]) {
	let volume_base = volume.as_ptr() as usize;
	let (first_offset, first_value, second_offset, second_value) = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let bytes = archive.lookup(artifact).expect("dynamic order test executable is staged");
		let elf = bootproto::elf::Elf::parse(bytes).expect("dynamic order test executable is ELF");
		let needed: alloc::vec::Vec<(usize, u64)> = elf.dynamic_entries().expect("dynamic order test metadata parses").expect("dynamic order test executable has one dynamic table").enumerate().filter_map(|(index, entry)| (entry.tag == bootproto::elf::DT_NEEDED).then_some((index, entry.value))).collect();
		assert!(needed.len() >= 2, "dynamic order test executable has two providers");
		let (first_index, first_value) = needed[0];
		let (second_index, second_value) = needed[1];
		let value_offset = core::mem::size_of::<i64>();
		(bytes.as_ptr() as usize - volume_base + dynamic_entry_file_offset(&elf, first_index) + value_offset, first_value, bytes.as_ptr() as usize - volume_base + dynamic_entry_file_offset(&elf, second_index) + value_offset, second_value)
	};
	volume[first_offset..first_offset + core::mem::size_of::<u64>()].copy_from_slice(&second_value.to_le_bytes());
	volume[second_offset..second_offset + core::mem::size_of::<u64>()].copy_from_slice(&first_value.to_le_bytes());
}

fn program_header_file_offset(bytes: &[u8], index: usize) -> usize {
	let table_offset = usize::try_from(u64::from_le_bytes(bytes[32..40].try_into().expect("program-header table offset bytes"))).expect("program-header table offset fits");
	let entry_len = usize::from(u16::from_le_bytes(bytes[54..56].try_into().expect("program-header entry length bytes")));
	let count = usize::from(u16::from_le_bytes(bytes[56..58].try_into().expect("program-header count bytes")));
	assert!(index < count, "program-header index is in range");
	table_offset.checked_add(index.checked_mul(entry_len).expect("program-header entry offset fits")).expect("program-header file offset fits")
}

fn dynamic_segment_file_offset(elf: &bootproto::elf::Elf<'_>) -> (usize, bootproto::elf::ProgramHeader) {
	let (_, segment) = (0..elf.segment_count())
		.find_map(|index| {
			let segment = elf.segment(index)?;
			(segment.p_type == bootproto::elf::PT_DYNAMIC).then_some((index, segment))
		})
		.expect("dynamic metadata test executable has PT_DYNAMIC");
	(usize::try_from(segment.p_offset).expect("dynamic segment file offset fits"), segment)
}

fn dynamic_entry_file_offset(elf: &bootproto::elf::Elf<'_>, index: usize) -> usize {
	let (offset, segment) = dynamic_segment_file_offset(elf);
	let entry_len = core::mem::size_of::<bootproto::elf::DynamicEntry>();
	assert!(index.checked_add(1).and_then(|count| count.checked_mul(entry_len)).is_some_and(|bytes| bytes <= segment.p_filesz as usize), "dynamic entry index is in range");
	offset + index * entry_len
}

fn duplicate_dynamic_segment(volume: &mut [u8], artifact: &[u8]) {
	let volume_base = volume.as_ptr() as usize;
	let offset = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let bytes = archive.lookup(artifact).expect("duplicate segment test executable is staged");
		let elf = bootproto::elf::Elf::parse(bytes).expect("duplicate segment test executable is ELF");
		let index = (0..elf.segment_count()).find(|index| elf.segment(*index).is_some_and(|segment| segment.p_type != bootproto::elf::PT_DYNAMIC && segment.p_filesz != 0)).expect("duplicate segment test finds a nonempty non-dynamic segment");
		let header_offset = program_header_file_offset(bytes, index);
		assert_ne!(u32::from_le_bytes(bytes[header_offset..header_offset + core::mem::size_of::<u32>()].try_into().expect("duplicate segment type bytes")), bootproto::elf::PT_DYNAMIC);
		bytes.as_ptr() as usize - volume_base + header_offset
	};
	volume[offset..offset + core::mem::size_of::<u32>()].copy_from_slice(&bootproto::elf::PT_DYNAMIC.to_le_bytes());
}

fn remove_dynamic_terminator(volume: &mut [u8], artifact: &[u8]) {
	let volume_base = volume.as_ptr() as usize;
	let offsets = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let bytes = archive.lookup(artifact).expect("missing terminator test executable is staged");
		let elf = bootproto::elf::Elf::parse(bytes).expect("missing terminator test executable is ELF");
		elf.dynamic_entries().expect("missing terminator test dynamic entries parse").expect("missing terminator test executable has one dynamic table").enumerate().filter_map(|(index, entry)| (entry.tag == bootproto::elf::DT_NULL).then_some(bytes.as_ptr() as usize - volume_base + dynamic_entry_file_offset(&elf, index))).collect::<alloc::vec::Vec<usize>>()
	};
	assert!(!offsets.is_empty(), "missing terminator test finds a terminator");
	for offset in offsets {
		volume[offset..offset + core::mem::size_of::<i64>()].copy_from_slice(&0x6fff_ffffi64.to_le_bytes());
	}
}

fn duplicate_dynamic_singleton(volume: &mut [u8], artifact: &[u8]) {
	let volume_base = volume.as_ptr() as usize;
	let offset = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let bytes = archive.lookup(artifact).expect("duplicate singleton test executable is staged");
		let elf = bootproto::elf::Elf::parse(bytes).expect("duplicate singleton test executable is ELF");
		let entries: alloc::vec::Vec<(usize, bootproto::elf::DynamicEntry)> = elf.dynamic_entries().expect("duplicate singleton test dynamic entries parse").expect("duplicate singleton test executable has one dynamic table").enumerate().collect();
		assert!(entries.iter().any(|(_, entry)| entry.tag == bootproto::elf::DT_STRTAB), "duplicate singleton test has DT_STRTAB");
		let index = entries.iter().find_map(|(index, entry)| (entry.tag != bootproto::elf::DT_STRTAB && entry.tag != bootproto::elf::DT_NULL).then_some(*index)).expect("duplicate singleton test finds a non-singleton entry");
		bytes.as_ptr() as usize - volume_base + dynamic_entry_file_offset(&elf, index)
	};
	volume[offset..offset + core::mem::size_of::<i64>()].copy_from_slice(&bootproto::elf::DT_STRTAB.to_le_bytes());
}

fn replace_dynamic_value(volume: &mut [u8], artifact: &[u8], tag: i64, replacement: u64) {
	let volume_base = volume.as_ptr() as usize;
	let offset = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let bytes = archive.lookup(artifact).expect("dynamic metadata test executable is staged");
		let elf = bootproto::elf::Elf::parse(bytes).expect("dynamic metadata test executable is ELF");
		let index = elf.dynamic_entries().expect("dynamic metadata test entries parse").expect("dynamic metadata test executable has one dynamic table").enumerate().find_map(|(index, entry)| (entry.tag == tag).then_some(index)).expect("dynamic metadata test finds the requested tag");
		bytes.as_ptr() as usize - volume_base + dynamic_entry_file_offset(&elf, index) + core::mem::size_of::<i64>()
	};
	volume[offset..offset + core::mem::size_of::<u64>()].copy_from_slice(&replacement.to_le_bytes());
}

fn invalidate_dynamic_symbol_entry_size(volume: &mut [u8], artifact: &[u8]) {
	replace_dynamic_value(volume, artifact, bootproto::elf::DT_SYMENT, 23);
}

fn overflow_dynamic_symbol_count(volume: &mut [u8], artifact: &[u8]) {
	let volume_base = volume.as_ptr() as usize;
	let offset = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let bytes = archive.lookup(artifact).expect("dynamic symbol test executable is staged");
		let elf = bootproto::elf::Elf::parse(bytes).expect("dynamic symbol test executable is ELF");
		let dynamic = elf.dynamic_info().expect("dynamic symbol test metadata parses").expect("dynamic symbol test executable has PT_DYNAMIC");
		let hash = elf.virtual_data(dynamic.hash.expect("dynamic symbol test executable has DT_HASH"), 8).expect("dynamic symbol test hash header is file-backed");
		hash.as_ptr() as usize - volume_base + core::mem::size_of::<u32>()
	};
	volume[offset..offset + core::mem::size_of::<u32>()].copy_from_slice(&u32::MAX.to_le_bytes());
}

fn invalidate_plt_relocation_size(volume: &mut [u8], artifact: &[u8]) {
	replace_dynamic_value(volume, artifact, bootproto::elf::DT_PLTRELSZ, 47);
}

/// Rewrite the TYPE of the artifact's first relocation to `relocation`, leaving everything else.
///
/// WHY A TYPE AND NOT A WHOLE ENTRY. The relocation policy is an allowlist of FORMS, and what has to
/// be shown refused is a form - a thread-local access - rather than a malformed table. Changing only
/// the type field leaves a structurally perfect relocation whose only fault is being the one thing
/// the policy does not admit, which is exactly the artifact a compiler emitting TLS would produce.
fn replace_first_relocation_type(volume: &mut [u8], artifact: &[u8], relocation: u32) {
	let volume_base = volume.as_ptr() as usize;
	let (offset, info) = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let bytes = archive.lookup(artifact).expect("relocation test artifact is staged");
		let elf = bootproto::elf::Elf::parse(bytes).expect("relocation test artifact is ELF");
		let dynamic = elf.dynamic_info().expect("relocation test metadata parses").expect("relocation test artifact has PT_DYNAMIC");
		let entries = elf.rela_entries(&dynamic).expect("relocation test entries parse");
		let address = dynamic.rela.expect("relocation test artifact has DT_RELA");
		let first = {
			let mut entries = entries;
			entries.next().expect("relocation test artifact has at least one relocation")
		};
		let data = elf.virtual_data(address, core::mem::size_of::<bootproto::elf::Rela>() as u64).expect("relocation test table is file-backed");
		// The type is the low half of `info`; the symbol index is the high half and stays as it was.
		(data.as_ptr() as usize - volume_base + core::mem::size_of::<u64>(), (first.info & !0xffff_ffffu64) | u64::from(relocation))
	};
	volume[offset..offset + core::mem::size_of::<u64>()].copy_from_slice(&info.to_le_bytes());
}

fn replace_volume_entry(volume: &mut [u8], destination: &[u8], source: &[u8]) {
	let volume_base = volume.as_ptr() as usize;
	let (destination_offset, destination_len, source_bytes) = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let destination_bytes = archive.lookup(destination).expect("identity test destination is staged");
		let source_bytes = archive.lookup(source).expect("identity test source is staged");
		assert!(source_bytes.len() <= destination_bytes.len(), "identity test replacement does not fit its package entry");
		(destination_bytes.as_ptr() as usize - volume_base, destination_bytes.len(), source_bytes.to_vec())
	};
	volume[destination_offset..destination_offset + destination_len].fill(0);
	volume[destination_offset..destination_offset + source_bytes.len()].copy_from_slice(&source_bytes);
}

fn corrupt_identity_note(volume: &mut [u8], artifact: &[u8], field: &[u8]) {
	let volume_base = volume.as_ptr() as usize;
	let offset = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let bytes = archive.lookup(artifact).expect("identity test artifact is staged");
		let elf = bootproto::elf::Elf::parse(bytes).expect("identity test artifact is ELF");
		let record = elf.liber_identity_note().expect("identity test artifact carries a record");
		let field_offset = record.windows(field.len()).position(|window| window == field).expect("identity test field is present");
		record.as_ptr() as usize - volume_base + field_offset + field.len()
	};
	volume[offset] = if volume[offset] == b'0' { b'1' } else { b'0' };
}

fn loader_visible_dynamic_export(symbol: bootproto::elf::Symbol, name: &str) -> bool {
	symbol.is_defined() && matches!(symbol.binding(), 1 | 2) && matches!(symbol.symbol_type(), 0..=2) && matches!(symbol.visibility(), 0 | 3) && !name.is_empty()
}

fn replace_provider_export(volume: &mut [u8], provider_entry: &[u8], runtime_entry: &[u8]) {
	let volume_base = volume.as_ptr() as usize;
	let (offset, replacement) = {
		let archive = pkg::Package::parse(&*volume).expect("volume package parses");
		let provider_bytes = archive.lookup(provider_entry).expect("provider export test provider is staged");
		let provider = bootproto::elf::Elf::parse(provider_bytes).expect("provider export test provider is ELF");
		let provider_dynamic = provider.dynamic_info().expect("provider export test provider metadata parses").expect("provider export test provider has PT_DYNAMIC");
		let runtime_bytes = archive.lookup(runtime_entry).expect("provider export test runtime is staged");
		let runtime = bootproto::elf::Elf::parse(runtime_bytes).expect("provider export test runtime is ELF");
		let runtime_dynamic = runtime.dynamic_info().expect("provider export test runtime metadata parses").expect("provider export test runtime has PT_DYNAMIC");
		let runtime_exports: alloc::vec::Vec<&str> = runtime.symbols(&runtime_dynamic).expect("provider export test runtime symbols parse").filter_map(|(symbol, name)| loader_visible_dynamic_export(symbol, name).then_some(name)).collect();
		let (source, replacement) = provider
			.symbols(&provider_dynamic)
			.expect("provider export test provider symbols parse")
			.find_map(|(symbol, name)| {
				if !loader_visible_dynamic_export(symbol, name) {
					return None;
				}
				runtime_exports.iter().copied().find(|candidate| candidate.len() == name.len() && *candidate != name).map(|candidate| (name, candidate))
			})
			.expect("provider export test finds equal-length provider and runtime exports");
		assert_eq!(source.len(), replacement.len(), "provider export replacement preserves the ELF string layout");
		(source.as_ptr() as usize - volume_base, replacement.as_bytes().to_vec())
	};
	volume[offset..offset + replacement.len()].copy_from_slice(&replacement);
}

fn launch_from_volume(volume: &[u8], name: &[u8], correlation: u32) -> object::channel::Message {
	use object::channel::{Channel, Message};
	use object::rights::Rights;

	let (_, package) = scenario_packages().expect("scenario packages");
	let init = init_package_bytes().expect("init package module not found");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage_service.lsexe in the init package");
	let process_elf = package.lookup(b"process_service.lsexe").expect("process_service.lsexe in the init package");
	let (storage_boot_kernel, storage_boot_user) = Channel::create();
	let (process_boot_kernel, process_boot_user) = Channel::create();
	let (storage_server, storage_client) = Channel::create();
	let (process_server, process_client) = Channel::create();
	let (_, bootstrap) = Channel::create();
	let domain = sched::root_domain();
	loader::spawn_elf_process(domain.clone(), storage_elf, storage_boot_user, Rights::ALL).expect("spawn StorageService");
	loader::spawn_elf_process(domain, process_elf, process_boot_user, Rights::ALL).expect("spawn ProcessService");
	send_ramdisk(&storage_boot_kernel, volume).expect("test storage ramdisk bootstrap");
	send_cap(&storage_boot_kernel, b"SERVE", storage_server, Rights::ALL).expect("storage serve bootstrap");
	send_package(&process_boot_kernel, init).expect("process package bootstrap");
	// The development registry channel. ProcessService receives it unconditionally, so it must be
	// sent even here where nothing will ever answer on it: an absent one blocks that service in
	// its bootstrap, and every launch after it waits on a reply that cannot come.
	let (registry_server, registry_client) = Channel::create();
	core::mem::drop(registry_server);
	send_cap(&process_boot_kernel, b"STORAGE", storage_client, Rights::ALL).expect("process storage bootstrap");
	send_cap(&process_boot_kernel, b"REGISTRY", registry_client, Rights::ALL).expect("process registry bootstrap");
	send_cap(&process_boot_kernel, b"SERVE", process_server, Rights::ALL).expect("process serve bootstrap");
	send_supervise_root(&process_boot_kernel).expect("process supervise bootstrap");
	let mut launch = alloc::vec::Vec::new();
	launch.extend_from_slice(&3u16.to_le_bytes());
	launch.extend_from_slice(&correlation.to_le_bytes());
	launch.extend_from_slice(&(name.len() as u16).to_le_bytes());
	launch.extend_from_slice(name);
	launch.extend_from_slice(&0u32.to_le_bytes());
	send_cap(&process_client, &launch, bootstrap, Rights::ALL).expect("dynamic test launch request");
	sched::run_until_idle();
	assert_eq!(&process_boot_kernel.recv().expect("ProcessService online report").bytes, b"ProcessService: online");
	let reply = process_client.recv().expect("dynamic test launch reply");
	process_client.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("quit sentinel");
	sched::run_until_idle();
	reply
}

// The sector where StorageService lays the LiberFS volume when a disk carries no GPT partition
// for it - it must mirror the storage service's own FS_START_SECTOR
// (src/user/services/storage/src/service.rs).
//
// It was 65536 (32 MiB in), clearing a factory archive at LBA 0 that the service seeded a fresh
// volume from. The archive is retired: the volume is built as a filesystem, so there is
// nothing in front of it to skip and it starts at the beginning of its container.
const FALLBACK_START_SECTOR: u64 = 0;

// Lay a complete, correctly checksummed GPT - protective MBR, primary header, entry array,
// and the backup copy at the far end - into a sparse sector map, naming `entries` as
// (type GUID, first LBA, last LBA).
//
// Real checksums, because the probe checks them now. A test that hand-assembles a header
// without them is testing the refusal path whatever else it claims to be about, and the two
// GPT tests here did exactly that until the probe grew teeth.
fn lay_gpt(disk: &mut alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>>, capacity_sectors: u64, entries: &[([u8; 16], u64, u64)]) {
	const SECTOR: usize = 512;
	const NUM_ENTRIES: u64 = 128;
	const ENTRY_SIZE: usize = 128;
	let array_sectors: u64 = NUM_ENTRIES * ENTRY_SIZE as u64 / SECTOR as u64;
	let first_usable: u64 = 2 + array_sectors;
	let last_usable: u64 = capacity_sectors - array_sectors - 2;

	let mut mbr = alloc::vec![0u8; SECTOR];
	mbr[446 + 4] = 0xEE;
	// STARTING AT LBA 1, which this fixture left at zero. A protective MBR exists so MBR-only
	// software sees the whole disk as allocated, and `partition::probe` now requires that shape -
	// an entry that does not begin where the GPT begins protects nothing. Every real one has it.
	mbr[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
	mbr[446 + 12..446 + 16].copy_from_slice(&u32::MAX.to_le_bytes());
	mbr[510] = 0x55;
	mbr[511] = 0xAA;
	disk.insert(0, mbr);

	let mut array = alloc::vec![0u8; (NUM_ENTRIES * ENTRY_SIZE as u64) as usize];
	for (i, (guid, first, last)) in entries.iter().enumerate() {
		let off = i * ENTRY_SIZE;
		array[off..off + 16].copy_from_slice(guid);
		array[off + 16..off + 24].copy_from_slice(&(i as u64 + 1).to_le_bytes());
		array[off + 32..off + 40].copy_from_slice(&first.to_le_bytes());
		array[off + 40..off + 48].copy_from_slice(&last.to_le_bytes());
	}
	let array_crc = partition::crc32(&array);

	let mut header = |header_lba: u64, backup_lba: u64, entries_lba: u64| {
		for (i, chunk) in array.chunks(SECTOR).enumerate() {
			disk.insert(entries_lba + i as u64, chunk.to_vec());
		}
		let mut hdr = alloc::vec![0u8; SECTOR];
		hdr[0..8].copy_from_slice(b"EFI PART");
		hdr[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
		hdr[12..16].copy_from_slice(&92u32.to_le_bytes());
		hdr[24..32].copy_from_slice(&header_lba.to_le_bytes());
		hdr[32..40].copy_from_slice(&backup_lba.to_le_bytes());
		hdr[40..48].copy_from_slice(&first_usable.to_le_bytes());
		hdr[48..56].copy_from_slice(&last_usable.to_le_bytes());
		hdr[72..80].copy_from_slice(&entries_lba.to_le_bytes());
		hdr[80..84].copy_from_slice(&(NUM_ENTRIES as u32).to_le_bytes());
		hdr[84..88].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
		hdr[88..92].copy_from_slice(&array_crc.to_le_bytes());
		let crc = partition::crc32(&hdr[..92]);
		hdr[16..20].copy_from_slice(&crc.to_le_bytes());
		disk.insert(header_lba, hdr);
	};
	header(1, capacity_sectors - 1, 2);
	header(capacity_sectors - 1, 1, capacity_sectors - 1 - array_sectors);
}

// Serve pending raw-block-protocol requests (read/write/capacity/flush) over a sparse
// in-memory sector map: the stand-in block driver behind the StorageService layout
// tests.
fn pump_block_stand_in(blk_host: &object::channel::Channel, disk: &mut alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>>, capacity: u64) {
	use object::channel::Message;
	use object::memory_object::MemoryObject;
	use object::rights::Rights;
	const SECTOR: usize = 512;
	while let Ok(req) = blk_host.recv() {
		assert!(req.bytes.len() >= 16, "a block request is [op][lba][count]");
		let op = u32::from_le_bytes([req.bytes[0], req.bytes[1], req.bytes[2], req.bytes[3]]);
		let lba = u64::from_le_bytes(req.bytes[4..12].try_into().unwrap());
		let count = u32::from_le_bytes(req.bytes[12..16].try_into().unwrap()).max(1);
		match op {
			0 => {
				// read: hand back a fresh buffer of the requested sectors.
				let mut data = alloc::vec![0u8; count as usize * SECTOR];
				for s in 0..count as u64 {
					if let Some(sec) = disk.get(&(lba + s)) {
						data[s as usize * SECTOR..(s as usize + 1) * SECTOR].copy_from_slice(sec);
					}
				}
				let obj = MemoryObject::create(data.len()).expect("the sector buffer should allocate");
				copy_into_object(&obj, &data);
				send_cap(blk_host, &0u32.to_le_bytes(), obj, Rights::ALL).expect("the read reply should send");
			}
			1 => {
				// write: store the transferred sectors into the sparse disk.
				let cap = req.caps.first().expect("a write carries its buffer");
				let object = cap.object();
				let memory = object.as_any().downcast_ref::<MemoryObject>().expect("the buffer is a MemoryObject");
				let data = read_from_object(memory, count as usize * SECTOR);
				for s in 0..count as u64 {
					disk.insert(lba + s, data[s as usize * SECTOR..(s as usize + 1) * SECTOR].to_vec());
				}
				blk_host.send(Message::new(0u32.to_le_bytes().to_vec(), alloc::vec::Vec::new())).expect("the write reply should send");
			}
			2 => {
				// capacity: the sparse disk's size in bytes.
				let mut reply = alloc::vec::Vec::with_capacity(12);
				reply.extend_from_slice(&0u32.to_le_bytes());
				reply.extend_from_slice(&capacity.to_le_bytes());
				blk_host.send(Message::new(reply, alloc::vec::Vec::new())).expect("the capacity reply should send");
			}
			3 => {
				// flush: the in-memory disk is trivially durable; acknowledge the barrier.
				blk_host.send(Message::new(0u32.to_le_bytes().to_vec(), alloc::vec::Vec::new())).expect("the flush reply should send");
			}
			other => panic!("unexpected block op {}", other),
		}
	}
}

// What a harness was started over, so `restart` can start it the same way.
#[derive(Clone)]
enum Backing {
	// A block device the harness itself serves out of its sector map. `tag` is the bootstrap word
	// - BLOCK, FATBLOCK, ISOBLOCK, UDFBLOCK, USBBLOCK - because they are not interchangeable.
	Disk { tag: alloc::vec::Vec<u8> },
	// A volume that lives on the service's heap. There is no disk, which is the whole point.
	Memory { tag: alloc::vec::Vec<u8>, bytes: usize },
}

struct StorageHarness {
	boot: alloc::sync::Arc<object::channel::Channel>,
	block: alloc::sync::Arc<object::channel::Channel>,
	client: alloc::sync::Arc<object::channel::Channel>,
	admin: alloc::sync::Arc<object::channel::Channel>,
	disk: alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>>,
	capacity: u64,
	// How this harness was started, so `restart` can start it the same way.
	//
	// It could not, and restarted EVERYTHING as `BLOCK` over whatever was in `disk`. For a
	// disk-backed harness that is right. For a memory-backed one `disk` is empty, so the service
	// was handed a blank disk - and the only reason the test passed is that the service used to
	// FORMAT one, producing an empty volume, which is what a restarted memory volume looks like.
	// The assertion was true for a reason that had nothing to do with what it was testing, and the
	// moment the service stopped formatting disks it failed.
	backing: Backing,
	// The service's own process, so a test can read its handle table. Handle leaks are invisible
	// from the outside - the service keeps answering, one handle poorer each time - until the table
	// is full and every later request fails for a reason unrelated to what caused it.
	process: Option<alloc::sync::Arc<object::process::Process>>,
}

// The harness disk itself, as a block device, so a fixture volume can be formatted straight into
// the sector map the harness will serve.
//
// The first version built the whole image as one contiguous `Vec` and then chopped it into
// sectors. That is two copies of a multi-megabyte volume in the kernel heap, and the contiguous
// one is the expensive half: the kernel allocator grows in 2 MiB regions and first-fits within
// them, so a single 8 MiB request has to find eight coalesced regions. It held on x86_64 and did
// not on aarch64, whose binaries - and therefore whose volume - are close to twice the size.
// Writing sectors as they are produced removes the contiguous allocation entirely.
struct FixtureDisk {
	sectors: alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>>,
}

impl FixtureDisk {
	const SECTOR: usize = 512;
}

impl fscore::BlockDevice for FixtureDisk {
	fn read_block(&mut self, index: u64, buf: &mut [u8]) -> bool {
		// A BUFFER THAT IS NOT A WHOLE NUMBER OF SECTORS IS REFUSED, not silently left alone.
		//
		// `per` is `buf.len() / SECTOR`, so a buffer shorter than one sector made the loop below run
		// zero times - and this returned `true`. A caller then held a buffer it believed had been
		// filled from the medium and had in fact never been touched, with the device reporting
		// success: the "looks like it worked" failure this tree keeps finding, in the fixture that
		// stands in for a disk.
		//
		// No caller does this today, which is exactly why the harness should say so if one starts.
		if buf.is_empty() || buf.len() % Self::SECTOR != 0 {
			return false;
		}
		let per = buf.len() / Self::SECTOR;
		for s in 0..per {
			let lba = index * per as u64 + s as u64;
			let out = &mut buf[s * Self::SECTOR..(s + 1) * Self::SECTOR];
			match self.sectors.get(&lba) {
				Some(sector) => out.copy_from_slice(sector),
				// An unwritten sector reads as zeros, like a fresh disk.
				None => out.fill(0),
			}
		}
		true
	}

	fn write_block(&mut self, index: u64, buf: &[u8]) -> bool {
		// The same rule writing: a partial sector written as nothing and reported as written is how
		// a fixture comes to disagree with what the code under test believes it stored.
		if buf.is_empty() || buf.len() % Self::SECTOR != 0 {
			return false;
		}
		let per = buf.len() / Self::SECTOR;
		for s in 0..per {
			let lba = index * per as u64 + s as u64;
			let mut sector = alloc::vec![0u8; Self::SECTOR];
			sector.copy_from_slice(&buf[s * Self::SECTOR..(s + 1) * Self::SECTOR]);
			self.sectors.insert(lba, sector);
		}
		true
	}
}

// A LiberFS volume laid straight onto a whole device, as a sector map: the fixed whole-device
// layout, superblock at LBA 0, no partition table.
//
// This is what `mkpackages` produces and what gets written to a medium. Tests build it here rather
// than asking StorageService for one, because the service reads disks and does not make them - it
// used to format a blank disk at boot, and several tests got their volume that way without ever
// saying so.
fn whole_device_volume(bytes: usize) -> alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>> {
	prepared_volume(0, (bytes / liberfs::BLOCK_SIZE) as u64)
}

// The same, starting at `first_lba` - a volume inside a GPT partition rather than on the whole
// device. The sector map is shifted, which is what a partition IS to the block layer.
//
// FORMATTED ONCE PER SIZE and cloned, for the reason `start_system` gives about its own fixture:
// laying out a LiberFS volume is a B-tree walk and a transaction log, and under TCG that is minutes
// rather than seconds when several tests each pay it. Copying the finished sector map is a memcpy.
//
// The first version had no cache and three tests asked for the same 64 MB volume. It cost riscv64
// roughly half its throughput - 36 s per test against 22 - which is the exact trap the comment on
// `start_system` was written to warn about, walked into three functions further down the same file.
fn prepared_volume(first_lba: u64, blocks: u64) -> alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>> {
	static FORMATTED: crate::sync::SpinLock<Option<(u64, alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>>)>> = crate::sync::SpinLock::new(None);
	// Keyed by size alone: the shift is applied to the copy, so one cached map serves every offset.
	let cached = FORMATTED.lock().as_ref().and_then(|(size, sectors)| (*size == blocks).then(|| sectors.clone()));
	let sectors = match cached {
		Some(sectors) => sectors,
		None => {
			let opts = liberfs::FormatOpts { uuid: *b"libersystem-who\0", label: b"system".to_vec(), compress: false };
			let disk = FixtureDisk { sectors: alloc::collections::BTreeMap::new() };
			let fs = liberfs::LiberFs::format_opts(disk, blocks, opts).expect("format the volume fixture");
			let sectors = fs.into_device().sectors;
			*FORMATTED.lock() = Some((blocks, sectors.clone()));
			sectors
		}
	};
	if first_lba == 0 {
		return sectors;
	}
	sectors.into_iter().map(|(lba, sector)| (lba + first_lba, sector)).collect()
}

// Spawn the storage harness, and if the image will not load, SAY WHAT THE BYTES WERE.
//
// `BadImage` from this call means the ELF failed to PARSE, and for a slice into the boot package
// that means the bytes changed underneath it - but the panic alone says nothing about how. The
// header is the evidence: zeros are a frame handed to somebody else and cleared, a different magic
// is a second image written over this one, and an intact magic moves the fault out of memory and
// into the loader. It costs nothing on the path that works, which is every path but one.
fn spawn_harness(storage_elf: &[u8], boot_user: alloc::sync::Arc<dyn object::KernelObject>) -> alloc::sync::Arc<object::process::Process> {
	match loader::spawn_elf_process(sched::root_domain(), storage_elf, boot_user, object::rights::Rights::ALL) {
		Ok(process) => process,
		Err(error) => {
			let head = &storage_elf[..16.min(storage_elf.len())];
			crate::serial_println!("harness: StorageService image will not load ({error:?}) - {} bytes, header {head:02x?}", storage_elf.len());
			panic!("spawn StorageService harness");
		}
	}
}

// THE SERVICE GOES WITH ITS HARNESS, for the reason the service suites' rigs give: a test that leaves its
// StorageService running leaves the next one a process whose peers have all closed.
impl Drop for StorageHarness {
	fn drop(&mut self) {
		if let Some(process) = self.process.take() {
			process.terminate();
		}
	}
}

impl StorageHarness {
	// Start a StorageService over a disk carrying `image` verbatim: a FAT, ISO or UDF medium, or
	// any other fixture that is already a filesystem image.
	fn start(storage_elf: &[u8], tag: &[u8], image: &[u8], capacity: u64) -> Self {
		const SECTOR: usize = 512;
		let mut disk = alloc::collections::BTreeMap::new();
		for (lba, chunk) in image.chunks(SECTOR).enumerate() {
			let mut sector = alloc::vec![0u8; SECTOR];
			sector[..chunk.len()].copy_from_slice(chunk);
			disk.insert(lba as u64, sector);
		}
		Self::start_disk(storage_elf, tag, disk, capacity)
	}

	// Start a StorageService over a disk carrying a LiberFS SYSTEM VOLUME built from the scenario
	// archive.
	//
	// The archive used to be laid on the disk raw and the service formatted a volume and seeded
	// itself from it. That seeding is gone - the system volume is built as a filesystem
	// now - so the fixture has to be a filesystem too. Formatting it here with the same crate the
	// service mounts means the fixture cannot drift from the format under test.
	//
	// Separate from `start` because that one lays an image verbatim, and the media fixtures it
	// serves (FAT, ISO, UDF) are images already - reinterpreting them as archives to rebuild would
	// be nonsense, which is exactly what happened when the two shared one function.
	// A disk-backed harness over an empty volume of `bytes`, for the cases that need free space
	// rather than contents.
	fn start_empty(storage_elf: &[u8], bytes: usize) -> Self {
		Self::start_disk(storage_elf, b"BLOCK", Self::build_empty_fixture(bytes), bytes as u64)
	}

	fn start_system(storage_elf: &[u8], tag: &[u8], archive: &[u8], capacity: u64) -> Self {
		// Formatted ONCE and cloned per harness. Building it per test made the aarch64 suite
		// exceed its watchdog: laying out a LiberFS volume is a B-tree walk and a transaction log
		// per file, and under TCG that is minutes rather than seconds when a dozen storage tests
		// each pay it. Copying the finished sector map is a memcpy of the same bytes.
		static FIXTURE: crate::sync::SpinLock<Option<alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>>>> = crate::sync::SpinLock::new(None);
		if let Some(sectors) = FIXTURE.lock().as_ref() {
			return Self::start_disk(storage_elf, tag, sectors.clone(), capacity);
		}
		let sectors = Self::build_system_fixture(archive);
		*FIXTURE.lock() = Some(sectors.clone());
		Self::start_disk(storage_elf, tag, sectors, capacity)
	}

	// Format a LiberFS volume carrying the scenario archive's files, as a sector map.
	// An EMPTY volume of a given size, formatted once per size and cached.
	//
	// The note on `start_system` says formatting is expensive, and it is - but per FILE: a B-tree
	// walk and a transaction log each. An empty volume is a superblock and allocator metadata
	// whatever its size, which is what makes a large one affordable and lets a write bigger than
	// the old invented 16 MiB ceiling be tested at all.
	fn build_empty_fixture(bytes: usize) -> alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>> {
		const BLOCK: usize = liberfs::BLOCK_SIZE;
		static EMPTY: crate::sync::SpinLock<Option<(usize, alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>>)>> = crate::sync::SpinLock::new(None);
		if let Some((size, sectors)) = EMPTY.lock().as_ref() {
			if *size == bytes {
				return sectors.clone();
			}
		}
		let opts = liberfs::FormatOpts { uuid: *b"libersystem-emp\0", label: b"system".to_vec(), compress: false };
		let disk = FixtureDisk { sectors: alloc::collections::BTreeMap::new() };
		let fs = liberfs::LiberFs::format_opts(disk, (bytes / BLOCK) as u64, opts).expect("format the empty fixture");
		let sectors = fs.into_device().sectors;
		*EMPTY.lock() = Some((bytes, sectors.clone()));
		sectors
	}

	// A minimal LiberFS volume: two small files, formatted once and cached like the big one.
	fn build_tiny_fixture() -> alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>> {
		const BLOCK: usize = liberfs::BLOCK_SIZE;
		static TINY: crate::sync::SpinLock<Option<alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>>>> = crate::sync::SpinLock::new(None);
		if let Some(sectors) = TINY.lock().as_ref() {
			return sectors.clone();
		}
		let size = 512 * 1024;
		let opts = liberfs::FormatOpts { uuid: *b"libersystem-tin\0", label: b"system".to_vec(), compress: false };
		let disk = FixtureDisk { sectors: alloc::collections::BTreeMap::new() };
		let mut fs = liberfs::LiberFs::format_opts(disk, (size / BLOCK) as u64, opts).expect("format the tiny fixture");
		fs.write_file(b"hello.txt", b"hello").expect("write hello");
		fs.write_file(b"motd.txt", b"motd").expect("write motd");
		let sectors = fs.into_device().sectors;
		*TINY.lock() = Some(sectors.clone());
		sectors
	}

	fn build_system_fixture(archive: &[u8]) -> alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>> {
		const BLOCK: usize = liberfs::BLOCK_SIZE;
		let entries = pkg::Package::parse(archive).expect("scenario archive parses");
		let payload: usize = (0..entries.len()).filter_map(|i| entries.name(i).and_then(|n| entries.lookup(n)).map(|b| b.len())).sum();
		// Room for the files, their metadata, and what the scenarios write afterwards.
		let size = ((payload + payload / 4 + 1024 * 1024) + BLOCK - 1) / BLOCK * BLOCK;

		let opts = liberfs::FormatOpts { uuid: *b"libersystem-fix\0", label: b"system".to_vec(), compress: false };
		let disk = FixtureDisk { sectors: alloc::collections::BTreeMap::new() };
		let mut fs = liberfs::LiberFs::format_opts(disk, (size / BLOCK) as u64, opts).expect("format the fixture volume");
		let mut made: alloc::collections::BTreeSet<alloc::vec::Vec<u8>> = alloc::collections::BTreeSet::new();
		for index in 0..entries.len() {
			let Some(name) = entries.name(index) else { continue };
			let Some(bytes) = entries.lookup(name) else { continue };
			let mut prefix: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
			let segments: alloc::vec::Vec<&[u8]> = name.split(|&b| b == b'/').collect();
			for segment in &segments[..segments.len().saturating_sub(1)] {
				if !prefix.is_empty() {
					prefix.push(b'/');
				}
				prefix.extend_from_slice(segment);
				if made.insert(prefix.clone()) {
					fs.mkdir(&prefix).expect("fixture directory");
				}
			}
			fs.write_file(name, bytes).expect("fixture file");
		}

		// Prove the fixture mounts WRITABLE before handing it over.
		//
		// This asserted `mount(..).is_ok()`, and `is_ok()` is not the property the fixture needs:
		// `LiberFs::mount` answers `Ok` for a volume it has degraded to READ-ONLY because
		// `derive_free` found damage. So a format that produced damaged metadata handed back a
		// perfectly good-looking fixture, which is then CACHED in a static and cloned into every
		// later storage harness - one bad format poisoning every storage test in the suite.
		//
		// What that cost: on aarch64 the suite ran forty-eight tests past this point and then took
		// an unhandled data abort inside `imgconv`, reading an `&[u8; 8]` at address five. The
		// fault was four levels of consequence away from the cause, and the only clue was a line
		// StorageService printed about a read-only mount. A fixture that cannot be trusted has to
		// say so at the moment it is built, not leave the next forty tests to discover it.
		//
		// And it says WHICH KIND, because the categories drive completely different investigations:
		// a checksum failure is the medium, an I/O failure is the device, and a structural failure
		// is this code writing metadata that cannot be true - which is the only one of the three a
		// deterministic in-memory disk can produce.
		let mut disk = fs.into_device();
		let mut check = liberfs::LiberFs::mount(FixtureDisk { sectors: disk.sectors.clone() }).expect("the fixture volume does not mount");
		if check.is_read_only() {
			let report = check.fsck();
			match report {
				Ok(report) => {
					crate::serial_println!("fixture: LiberFS refuses to mount its own format writable - checksum {} io {} structural {} stream {}", report.checksum_failures, report.io_failures, report.structural_failures, report.stream_failures);
					for fault in report.faults.iter().take(8) {
						crate::serial_println!("fixture:   {}", core::str::from_utf8(fault).unwrap_or("<not utf-8>"));
					}
					for path in report.damaged.iter().take(8) {
						crate::serial_println!("fixture:   damaged: {}", core::str::from_utf8(path).unwrap_or("<not utf-8>"));
					}
				}
				Err(e) => crate::serial_println!("fixture: LiberFS refuses to mount its own format writable, and fsck could not run either: {e:?}"),
			}
			panic!("the fixture volume mounts READ-ONLY, so every storage test built on it is running against damaged metadata");
		}
		core::mem::take(&mut disk.sectors)
	}

	fn start_disk(storage_elf: &[u8], tag: &[u8], disk: alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>>, capacity: u64) -> Self {
		use object::channel::Channel;
		use object::rights::Rights;
		let (boot, boot_user) = Channel::create();
		let (block, block_child) = Channel::create();
		let (server, client) = Channel::create();
		let (admin, admin_child) = Channel::create();
		let process = spawn_harness(storage_elf, boot_user);
		send_cap(&boot, tag, block_child, Rights::ALL).expect("storage block bootstrap");
		send_cap(&boot, b"ADMIN", admin_child, Rights::ALL).expect("storage admin bootstrap");
		send_cap(&boot, b"SERVE", server, Rights::ALL).expect("storage serve bootstrap");
		// Only the instance on `BLOCK` mounts the system volume, and only that one reads it.
		if tag == b"BLOCK" {
			send_no_hibernation(&boot);
		}
		let mut harness = Self { boot, block, client, admin, disk, capacity, process: Some(process), backing: Backing::Disk { tag: tag.to_vec() } };
		for _ in 0..100_000 {
			harness.pump();
			if let Ok(report) = harness.boot.recv() {
				// The volume this instance came up on follows the line, and WHICH volume depends on
				// the tag the caller bootstrapped it with - so the shape is what is asserted here
				// and the exact name where a test knows it.
				assert!(report.bytes.starts_with(b"StorageService: online (vol://"), "unexpected report: {:?}", core::str::from_utf8(&report.bytes));
				return harness;
			}
		}
		panic!("StorageService harness did not report online");
	}

	// Start a StorageService over one of the memory volumes. No block device is created and
	// none is handed over: the filesystem holds its files on the heap, so the tag carries the
	// capacity in bytes instead of a handle. That absence is the point - every other harness
	// below builds a disk first.
	fn start_memory(storage_elf: &[u8], tag: &[u8], bytes: usize) -> Self {
		use object::channel::{Channel, Message};
		use object::rights::Rights;
		let (boot, boot_user) = Channel::create();
		let (block, _unused) = Channel::create();
		let (server, client) = Channel::create();
		let (admin, admin_child) = Channel::create();
		let process = spawn_harness(storage_elf, boot_user);
		let mut request: alloc::vec::Vec<u8> = tag.to_vec();
		request.extend_from_slice(alloc::format!("{bytes}").as_bytes());
		boot.send(Message::new(request, alloc::vec::Vec::new())).expect("memory volume bootstrap");
		send_cap(&boot, b"ADMIN", admin_child, Rights::ALL).expect("storage admin bootstrap");
		send_cap(&boot, b"SERVE", server, Rights::ALL).expect("storage serve bootstrap");
		let mut harness = Self { boot, block, client, admin, disk: alloc::collections::BTreeMap::new(), capacity: bytes as u64, process: Some(process), backing: Backing::Memory { tag: tag.to_vec(), bytes } };
		for _ in 0..100_000 {
			harness.pump();
			if let Ok(report) = harness.boot.recv() {
				assert!(report.bytes.starts_with(b"StorageService: online (vol://"), "unexpected report: {:?}", core::str::from_utf8(&report.bytes));
				return harness;
			}
		}
		panic!("memory StorageService harness did not report online");
	}

	// A READ-ONLY volume: the boot archive, handed over exactly as the kernel hands it to the
	// real service. There was no read-only volume in this harness at all, which is why "a stream
	// to a medium that cannot be written is refused before the first byte" had nothing to test
	// against.
	fn start_archive(storage_elf: &[u8]) -> Self {
		use object::channel::{Channel, Message};
		use object::memory_object::MemoryObject;
		use object::rights::Rights;
		let volume = volume_package_bytes().expect("volume package module not found");
		let (boot, boot_user) = Channel::create();
		let (block, _unused) = Channel::create();
		let (server, client) = Channel::create();
		let (admin, admin_child) = Channel::create();
		let process = spawn_harness(storage_elf, boot_user);
		let ramdisk = MemoryObject::create(volume.len()).expect("no memory for the archive");
		copy_into_object(&ramdisk, volume);
		let mut request = alloc::vec::Vec::with_capacity(7 + 8);
		request.extend_from_slice(b"RAMDISK");
		request.extend_from_slice(&(volume.len() as u64).to_le_bytes());
		let cap = object::handle::Capability::new(ramdisk as alloc::sync::Arc<dyn object::KernelObject>, Rights::READ | Rights::MAP);
		boot.send(Message::new(request, alloc::vec![cap])).expect("archive volume bootstrap");
		send_cap(&boot, b"ADMIN", admin_child, Rights::ALL).expect("storage admin bootstrap");
		send_cap(&boot, b"SERVE", server, Rights::ALL).expect("storage serve bootstrap");
		// Restarting this one is not expressible: the volume is a MemoryObject handed over at
		// bootstrap, not a backing this harness can rebuild. No test asks, and `restart` would need
		// the archive bytes to try.
		let mut harness = Self { boot, block, client, admin, disk: alloc::collections::BTreeMap::new(), capacity: volume.len() as u64, process: Some(process), backing: Backing::Memory { tag: alloc::vec::Vec::new(), bytes: 0 } };
		for _ in 0..100_000 {
			harness.pump();
			if let Ok(report) = harness.boot.recv() {
				// A RAMDISK archive IS the system volume, so this one knows its name.
				assert_eq!(&report.bytes[..], b"StorageService: online (vol://system)");
				return harness;
			}
		}
		panic!("archive StorageService harness did not report online");
	}

	// How many handles the service holds right now.
	fn handle_count(&self) -> u64 {
		self.process.as_ref().expect("this harness did not keep the service process").handle_count()
	}

	// END THE SERVICE AND WAIT UNTIL ITS END OF THE CHANNEL IS GONE, so a call made afterwards is
	// one whose peer does not exist. Asking it to shut down rather than killing the process: the
	// point is a client left holding an endpoint to a service that has ended, and how it ended is
	// not what the caller is being told about.
	fn kill_service(&mut self) {
		use object::channel::Message;
		self.client.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("storage shutdown request");
		for _ in 0..100_000 {
			self.pump();
			if self.client.is_peer_closed() {
				return;
			}
		}
		panic!("StorageService harness did not shut down");
	}

	// Whether this harness's end of the service channel has lost its peer - which is how a
	// supervisor learns a service ended without having to call it.
	fn client_peer_closed(&self) -> bool {
		self.client.is_peer_closed()
	}

	// Restart the service over the SAME backing, which is the only restart that means anything: a
	// disk-backed volume must read its files back, and a memory-backed one must not.
	fn restart(mut self, storage_elf: &[u8]) -> Self {
		use object::channel::Message;
		self.client.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("storage shutdown request");
		for _ in 0..100_000 {
			self.pump();
			if self.client.is_peer_closed() {
				let disk = core::mem::take(&mut self.disk);
				let capacity = self.capacity;
				let backing = self.backing.clone();
				drop(self);
				return match backing {
					Backing::Disk { tag } => Self::start_disk(storage_elf, &tag, disk, capacity),
					Backing::Memory { tag, bytes } => Self::start_memory(storage_elf, &tag, bytes),
				};
			}
		}
		panic!("StorageService harness did not shut down");
	}

	fn pump(&mut self) {
		sched::run_until_idle();
		pump_block_stand_in(&self.block, &mut self.disk, self.capacity);
	}

	fn connect(&mut self) -> alloc::sync::Arc<object::channel::Channel> {
		let client = self.client.clone();
		self.connect_from(&client)
	}

	fn connect_from(&mut self, client: &alloc::sync::Arc<object::channel::Channel>) -> alloc::sync::Arc<object::channel::Channel> {
		use object::channel::{Channel, Message};
		client.send(Message::new(abi::CONNECT_OP.to_le_bytes().to_vec(), alloc::vec::Vec::new())).expect("storage connect request");
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = client.recv() {
				let cap = reply.caps.first().expect("storage connection capability");
				return cap.object().into_any_arc().downcast::<Channel>().expect("storage connection is a channel");
			}
		}
		panic!("StorageService did not mint a connection");
	}

	fn open_directory(&mut self, path: &[u8]) -> alloc::sync::Arc<object::channel::Channel> {
		self.open_directory_scope(path, true)
	}

	// `writable` decides whether the minted client may CHANGE anything under the directory. A
	// read-only one admits four read operations by name and refuses everything else, which is the
	// shape the font catalogue's least-authority claim rests on - and the shape the obvious
	// alternative would not have given, because the file rule lets `mkdir` and `rmdir` through.
	fn open_directory_scope(&mut self, path: &[u8], writable: bool) -> alloc::sync::Arc<object::channel::Channel> {
		use object::channel::{Channel, Message};
		let corr: u32 = 0xd1ec_7000;
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&1u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.push(u8::from(writable));
		self.admin.send(Message::new(request, alloc::vec::Vec::new())).expect("storage directory request");
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = self.admin.recv() {
				assert_eq!(le_u32(&reply.bytes, 0), corr, "storage directory reply echoes the correlation id");
				assert_eq!(reply.bytes.get(4), Some(&1), "storage directory scope succeeds");
				let cap = reply.caps.first().expect("storage directory capability");
				return cap.object().into_any_arc().downcast::<Channel>().expect("storage directory scope is a channel");
			}
		}
		panic!("StorageService did not mint a directory scope");
	}

	// Mint a client scoped to EXACTLY ONE PATH - the selected-file grant, as `volume-admin.open-file`
	// answers it. `writable` decides whether it may open a transactional writer over that path.
	fn open_file(&mut self, path: &[u8], writable: bool) -> alloc::sync::Arc<object::channel::Channel> {
		use object::channel::{Channel, Message};
		let corr: u32 = 0xd1ec_8000;
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&2u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.push(u8::from(writable));
		self.admin.send(Message::new(request, alloc::vec::Vec::new())).expect("storage file request");
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = self.admin.recv() {
				assert_eq!(le_u32(&reply.bytes, 0), corr, "storage file reply echoes the correlation id");
				assert_eq!(reply.bytes.get(4), Some(&1), "storage file scope succeeds");
				let cap = reply.caps.first().expect("storage file capability");
				return cap.object().into_any_arc().downcast::<Channel>().expect("storage file scope is a channel");
			}
		}
		panic!("StorageService did not mint a file scope");
	}

	// Whether a client may open a transactional writer over `path`. The one op that separates a
	// read-only selected-file grant from a writable one.
	fn can_open_writer(&mut self, client: &alloc::sync::Arc<object::channel::Channel>, path: &[u8], corr: u32) -> bool {
		use object::channel::Message;
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&23u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.push(0);
		client.send(Message::new(request, alloc::vec::Vec::new())).expect("storage writer request");
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = client.recv() {
				assert_eq!(le_u32(&reply.bytes, 0), corr, "writer reply echoes the correlation id");
				return reply.bytes.get(4) == Some(&1);
			}
		}
		panic!("StorageService did not answer an open-writer request");
	}

	fn open(&mut self, path: &[u8], corr: u32) -> Option<alloc::vec::Vec<u8>> {
		let client = self.client.clone();
		self.open_from(&client, path, corr)
	}

	// Issue ONE opcode against a scoped client and answer whether the service accepted it.
	//
	// THE REQUEST IS THE SHORTEST ONE THAT CARRIES A PATH, which is all a scope check reads: the
	// opcode, the correlation, and the path. An operation refused by the scope never reaches its
	// own decoder, so a body it would have needed is a body that does not change the answer - and
	// one that IS accepted answers something, which is the case a least-authority claim has to fail
	// on rather than pass over.
	fn attempt_op(&mut self, client: &alloc::sync::Arc<object::channel::Channel>, op: u16, path: &[u8], corr: u32) -> bool {
		use object::channel::{Channel, Message};
		use object::handle::Capability;
		use object::rights::Rights;
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&op.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		// A WRITE STREAM CARRIES A CHANNEL, and one sent without it never reaches the scope check at
		// all: the service requires a readable, waitable channel before it looks at the path, so a
		// handle-less attempt tests the handle check rather than the scope. The stream end is
		// dropped immediately - what is being measured is whether the scope let the request start.
		let mut caps = alloc::vec::Vec::new();
		if op == 16 {
			// THE WHOLE REQUEST OR NONE OF IT. A write stream carries a byte count and a channel
			// after its path, and a request short of either fails to PARSE - which answers with a
			// correlation of zero and never reaches the scope check at all. That is what the first
			// version of this helper measured: not whether the scope refused the stream, but whether
			// the decoder liked the request.
			request.extend_from_slice(&0u32.to_le_bytes());
			let (ours, theirs) = Channel::create();
			core::mem::drop(ours);
			caps.push(Capability::new(theirs, Rights::ALL));
		}
		client.send(Message::new(request, caps)).expect("storage scoped request");
		// SILENCE IS AN ANSWER FOR ONE OPCODE AND ONLY ONE. A write stream that is ACCEPTED gets no
		// immediate reply - the service answers when the stream ends - so for that op "nothing came
		// back" means admitted, and a refusal is the case that DOES reply. Every other op answers
		// either way, so a silence there is a service that stopped rather than a decision.
		for _ in 0..20_000 {
			self.pump();
			if let Ok(reply) = client.recv() {
				if le_u32(&reply.bytes, 0) != corr {
					continue;
				}
				return reply.bytes.get(4) == Some(&1);
			}
		}
		if op == 16 {
			return true;
		}
		panic!("StorageService did not answer opcode {op}");
	}

	fn open_from(&mut self, client: &alloc::sync::Arc<object::channel::Channel>, path: &[u8], corr: u32) -> Option<alloc::vec::Vec<u8>> {
		use object::channel::Message;
		use object::memory_object::MemoryObject;
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&1u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.extend_from_slice(&[0, 0]);
		client.send(Message::new(request, alloc::vec::Vec::new())).expect("storage open request");
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = client.recv() {
				// A reply for ANOTHER correlation is not this call's answer. Skipping it matters
				// now that two operations can be outstanding at once: with a stream pending, its
				// reply may land here first, and treating that as this call's failure made the
				// concurrency test fail on the emulated architectures only - where the stream had
				// time to expire before the read was issued.
				if le_u32(&reply.bytes, 0) != corr {
					continue;
				}
				if reply.bytes.get(4) != Some(&1) {
					return None;
				}
				let size = le_u64(&reply.bytes, 9) as usize;
				let object = reply.caps.first()?.object().into_any_arc().downcast::<MemoryObject>().ok()?;
				return Some(read_from_object(&object, size));
			}
		}
		None
	}

	// Write through the STREAMING path: the service is handed a channel and reads chunks off it
	// until the sender closes.
	fn write_stream(&mut self, path: &[u8], chunks: &[&[u8]], corr: u32, oversized: Option<usize>) -> bool {
		use object::channel::{Channel, Message};
		use object::rights::Rights;
		let (service_side, our_side) = Channel::create();
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&16u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.extend_from_slice(&0u32.to_le_bytes());
		send_cap(&self.client, &request, service_side, Rights::ALL).expect("storage write-stream request");
		for _ in 0..64 {
			self.pump();
		}
		for chunk in chunks {
			let _ = our_side.send(Message::new(chunk.to_vec(), alloc::vec::Vec::new()));
			self.pump();
		}
		if let Some(len) = oversized {
			let _ = our_side.send(Message::new(alloc::vec![b'!'; len], alloc::vec::Vec::new()));
			self.pump();
		}
		drop(our_side);
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = self.client.recv() {
				return le_u32(&reply.bytes, 0) == corr && reply.bytes.get(4) == Some(&1);
			}
		}
		false
	}

	// Open a write stream and see whether the service refuses it WITHOUT being sent anything.
	//
	// The distinction this draws is the whole point of the write plan: a refusal that arrives on
	// the strength of the destination alone, before the sender has offered a byte. Checking with
	// an empty stream does not draw it - dropping the sender ends the stream cleanly and the
	// refusal then comes from the write at the end, which is what happened before the plan existed
	// and would let a weaker implementation pass.
	//
	// Returns true when a failure reply arrives while the sender is still holding its end open.
	fn stream_refused_before_sending(&mut self, path: &[u8], corr: u32) -> bool {
		use object::channel::Channel;
		use object::rights::Rights;
		let (service_side, _our_side) = Channel::create();
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&16u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.extend_from_slice(&0u32.to_le_bytes());
		send_cap(&self.client, &request, service_side, Rights::ALL).expect("storage write-stream request");
		// `_our_side` stays alive for the whole loop, so the stream is never closed and nothing is
		// ever sent: any reply here is a decision made about the destination.
		for _ in 0..20_000 {
			self.pump();
			if let Ok(reply) = self.client.recv() {
				return le_u32(&reply.bytes, 0) == corr && reply.bytes.get(4) == Some(&0);
			}
		}
		false
	}

	// A sender that never goes idle but never finishes: one byte, then pumping until the idle
	// window would have expired, over and over. Returns true if the service gave up on it.
	//
	// This is the case the idle deadline alone did NOT cover. That deadline is rebuilt after every
	// chunk, so a sender drip-feeding just under it renews its window forever while never being
	// idle - and the service, receiving synchronously, is unavailable to everyone else for as long
	// as the sender cares to continue.
	fn stream_slowloris(&mut self, path: &[u8], corr: u32, drips: usize, pumps_per_drip: usize) -> bool {
		use object::channel::{Channel, Message};
		use object::rights::Rights;
		let (service_side, our_side) = Channel::create();
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&16u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.extend_from_slice(&0u32.to_le_bytes());
		send_cap(&self.client, &request, service_side, Rights::ALL).expect("storage write-stream request");
		for _ in 0..drips {
			let _ = our_side.send(Message::new(alloc::vec![b'.'], alloc::vec::Vec::new()));
			for _ in 0..pumps_per_drip {
				self.pump();
				if let Ok(reply) = self.client.recv() {
					// The service ended it. A refusal is the pass: the sender is still holding the
					// channel open and still willing to send more.
					return le_u32(&reply.bytes, 0) == corr && reply.bytes.get(4) == Some(&0);
				}
			}
		}
		false
	}

	// Hand the service a TRUNCATED LiberFS image as a live volume.
	//
	// A live medium's system volume is copied into memory at boot, and a copy that fails half way
	// must be refused rather than served: a system missing executables that reports itself healthy
	// is worse than one that does not come up. The service exits on a failed import, so the test is
	// that it never reports itself online.
	//
	// Returns true if it came up anyway.
	fn live_volume_comes_up(storage_elf: &[u8], image: &[u8]) -> bool {
		Self::live_volume_with_probes(storage_elf, image, false)
	}

	fn live_volume_with_probes(storage_elf: &[u8], image: &[u8], probes: bool) -> bool {
		use object::channel::{Channel, Message};
		use object::memory_object::MemoryObject;
		use object::rights::Rights;
		let (boot, boot_user) = Channel::create();
		let (block, block_user) = Channel::create();
		let (server, client) = Channel::create();
		let (admin, admin_child) = Channel::create();
		let process = spawn_harness(storage_elf, boot_user);
		let buffer = MemoryObject::create(image.len().max(1)).expect("no memory for the live image");
		copy_into_object(&buffer, image);
		let mut request = alloc::vec::Vec::with_capacity(7 + 8);
		request.extend_from_slice(b"LIVEVOL");
		if probes {
			request.extend_from_slice(&1u32.to_le_bytes());
		} else {
			request.extend_from_slice(&(image.len() as u64).to_le_bytes());
		}
		let cap = object::handle::Capability::new(buffer as alloc::sync::Arc<dyn object::KernelObject>, Rights::READ | Rights::MAP);
		boot.send(Message::new(request, alloc::vec![cap])).expect("live volume bootstrap");
		if probes {
			send_cap(&boot, b"PROBE", block_user, Rights::ALL).expect("live volume probe");
		}
		send_cap(&boot, b"ADMIN", admin_child, Rights::ALL).expect("storage admin bootstrap");
		send_cap(&boot, b"SERVE", server, Rights::ALL).expect("storage serve bootstrap");
		// As above: the live image arrives as a MemoryObject, so there is no backing to restart from.
		let mut harness = Self { boot, block, client, admin, disk: if probes { Self::build_tiny_fixture() } else { alloc::collections::BTreeMap::new() }, capacity: 512 * 1024, process: Some(process), backing: Backing::Memory { tag: alloc::vec::Vec::new(), bytes: 0 } };
		for _ in 0..100_000 {
			harness.pump();
			if let Ok(report) = harness.boot.recv() {
				let expected: &[u8] = if probes { b"StorageService: online (vol://system)\0\x01" } else { b"StorageService: online (vol://system)" };
				return &report.bytes[..] == expected;
			}
		}
		false
	}

	// A LiberFS image as contiguous bytes, for the cases that need one in memory rather than as a
	// sector map: a live volume arrives as a buffer, not as a disk.
	fn fixture_image(archive: &[u8]) -> alloc::vec::Vec<u8> {
		let _ = archive;
		// A SMALL volume of its own rather than the scenario archive's.
		//
		// The scenario fixture is megabytes, and this is copied into a memory object and mounted
		// twice - whole and truncated. Under emulation that alone is minutes. Nothing here needs
		// the scenario's contents: the test is about an import that cannot be completed, and two
		// files prove it as well as two hundred.
		let sectors = Self::build_tiny_fixture();
		let mut bytes = alloc::vec::Vec::new();
		for (lba, sector) in &sectors {
			let offset = (*lba as usize) * 512;
			if bytes.len() < offset + sector.len() {
				bytes.resize(offset + sector.len(), 0);
			}
			bytes[offset..offset + sector.len()].copy_from_slice(sector);
		}
		bytes
	}

	// Ask for a listing on a channel and hang up before the reply can be delivered.
	//
	// The service mints the consumer, tries to hand it over, and finds nobody there. That send used
	// to be unchecked: the consumer leaked, and because it stayed open inside the service the
	// producer kept a live peer nobody would ever read - so the next send on it blocked forever.
	fn list_then_hang_up(&mut self, path: &[u8], corr: u32) {
		use object::channel::Message;
		let second = self.connect();
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&2u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		second.send(Message::new(request, alloc::vec::Vec::new())).expect("storage list request");
		// Gone before the service can answer.
		drop(second);
		for _ in 0..512 {
			self.pump();
		}
	}

	// Open a write stream with a handle the service cannot wait on.
	//
	// The interface says `handle<channel>` and no more, so a client may transfer a channel stripped
	// of WAIT - or something that is not a channel at all. Putting that into the shared wait set
	// makes every wait fail immediately, and a loop that retries on error then spins at full speed
	// serving nobody. Returns true if the service refused it.
	fn stream_with_rights(&mut self, path: &[u8], corr: u32, rights: object::rights::Rights) -> bool {
		use object::channel::Channel;
		let (service_side, _our_side) = Channel::create();
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&16u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.extend_from_slice(&0u32.to_le_bytes());
		send_cap(&self.client, &request, service_side, rights).expect("storage write-stream request");
		// This CANNOT tell a prompt refusal from a thirty-second spin, and the attempt is recorded
		// rather than hidden. A service spinning on a wait it cannot perform keeps the run queue
		// non-empty, so `run_until_idle` never settles and each of these pumps takes as long as the
		// spin does - two thousand of them span the deadline, and the reply arrives either way.
		// It is the same structural limit that stopped `yield` from bounding a stalled send.
		//
		// What it does assert: the service answers rather than dying or going silent.
		for _ in 0..2_000 {
			self.pump();
			if let Ok(reply) = self.client.recv() {
				return le_u32(&reply.bytes, 0) == corr && reply.bytes.get(4) == Some(&0);
			}
		}
		false
	}

	// Register a write stream and RETURN, keeping the sender.
	//
	// The stream stays pending: nothing is sent, nothing is closed, and the service has answered
	// nothing yet. What the caller does next is the point - anything the service still does is
	// something it could not have done while receiving a stream synchronously.
	fn stream_pending(&mut self, path: &[u8], corr: u32) -> alloc::sync::Arc<object::channel::Channel> {
		use object::channel::Channel;
		use object::rights::Rights;
		let (service_side, our_side) = Channel::create();
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&16u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.extend_from_slice(&0u32.to_le_bytes());
		send_cap(&self.client, &request, service_side, Rights::ALL).expect("storage write-stream request");
		// Enough for the service to take the request and register it, not enough for anything to
		// time out.
		for _ in 0..64 {
			self.pump();
		}
		our_side
	}

	// Send the chunks a pending stream is waiting for, then close it and collect the reply.
	fn stream_finish(&mut self, sender: alloc::sync::Arc<object::channel::Channel>, chunks: &[&[u8]], corr: u32) -> bool {
		use object::channel::Message;
		for chunk in chunks {
			let _ = sender.send(Message::new(chunk.to_vec(), alloc::vec::Vec::new()));
			self.pump();
		}
		drop(sender);
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = self.client.recv() {
				return le_u32(&reply.bytes, 0) == corr && reply.bytes.get(4) == Some(&1);
			}
		}
		false
	}

	// Open a write stream, send NOTHING, and move the clock past the service's idle bound.
	//
	// The bound is a deadline, so without a way to move time this could only be waited out - about
	// a million scheduler passes. Returns true if the service gave the stream up.
	// Open a write stream from a SUBCLIENT, send one chunk, then drop that client entirely -
	// request channel and all - while the stream is still pending.
	//
	// Returns whether the service went on serving. What is being asked is not only that it
	// survives: the pending write held the one pending slot and the volume's memory, and its reply
	// was addressed to a handle that no longer named anything.
	fn stream_orphaned_by_client(&mut self, path: &[u8], corr: u32) -> bool {
		use object::channel::{Channel, Message};
		use object::rights::Rights;
		let sub = self.connect();
		let (service_side, our_side) = Channel::create();
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&16u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.extend_from_slice(&0u32.to_le_bytes());
		send_cap(&sub, &request, service_side, Rights::ALL).expect("orphan write-stream request");
		for _ in 0..64 {
			self.pump();
		}
		let _ = our_side.send(Message::new(b"half a file".to_vec(), alloc::vec::Vec::new()));
		self.pump();
		// ONLY the request channel goes. The stream stays open on purpose: closing it too would
		// end the stream cleanly, the file would be committed for good reason, and the test would
		// be measuring an ordinary completion instead of an orphan.
		drop(sub);
		for _ in 0..128 {
			self.pump();
		}
		drop(our_side);
		for _ in 0..32 {
			self.pump();
		}
		// Two separate facts, reported separately so a failure says which one broke: the service
		// still answers at all, and the pending SLOT is free for the next stream - which it would
		// not be if the orphan were still holding it.
		if !self.write(b"vol://tmp/after-orphan", b"x", corr.wrapping_add(1)) {
			return false;
		}
		let sender = self.stream_pending(b"vol://tmp/next", corr.wrapping_add(2));
		self.stream_finish(sender, &[b"kept"], corr.wrapping_add(2))
	}

	// Flood a SUBCLIENT's reply queue with heartbeats it never reads, then ask the service for
	// something on the root client.
	//
	// The heartbeat answered through an unbounded send. A client that asks and never listens fills
	// its reply queue, and the next `PONG` then held the whole service - every other client, every
	// volume, the admin endpoint - with no deadline to end it. The typed dispatch had been given a
	// bound and called the last such place, which was not true of the heartbeat, either `CONNECT`
	// form, or the two refusals.
	//
	// Returns whether the service is still serving. The clock is moved past the reply deadline so
	// the stalled subclient is given up on rather than waited out.
	fn heartbeat_flood_from_silent_client(&mut self, corr: u32, skip: u64) -> bool {
		use object::channel::Message;
		let sub = self.connect();
		// Send and let the service answer, over and over, WITHOUT ever reading a reply.
		//
		// Sending a burst first does not work and looked like it did: the request queue fills at the
		// same depth as the reply queue, so the extra sends are dropped and the service answers
		// exactly as many as the reply queue can hold - never one more, which is the one that
		// blocks. Interleaving keeps the requests flowing so the replies pile up past the depth.
		// Eighty, not two hundred: the reply queue is 64 deep, so the queue is full and the next
		// answer is blocking well before this ends. Every iteration is a full scheduler pass, which
		// under emulation is the most expensive thing this test does.
		for _ in 0..80 {
			let _ = sub.send(Message::new(abi::HEARTBEAT_OP.to_le_bytes().to_vec(), alloc::vec::Vec::new()));
			self.pump();
		}
		advance_clock(skip);
		for _ in 0..128 {
			self.pump();
		}
		// The stalled client stays ALIVE across the probe. Dropping it first closes its end, which
		// releases a blocked send all by itself - so the service recovered for a reason that had
		// nothing to do with the deadline, and the test passed with the bound removed.
		let served = self.write(b"vol://tmp/after-flood", b"x", corr);
		drop(sub);
		served
	}

	// Fill the ROOT client's reply queue, let a reply time out, and then have the root ask for a
	// LISTING. Returns whether a client that connected beforehand is still served.
	//
	// The root, deliberately, because it is the one client the service never drops - closing it
	// would end the service. So a stalled root stays in the table with its queue full, and its next
	// request is exactly the case the bound has to cover.
	//
	// An earlier version flooded a SUBCLIENT and was green with the bound reverted: the service
	// drops a subclient on its first stalled reply, so the listing went to a channel that was
	// already closed and never reached the code under test. Only the revert showed it.
	fn root_lists_after_filling_its_reply_queue(&mut self, corr: u32, skip: u64) -> bool {
		use object::channel::Message;
		// Minted BEFORE the flood: the prober is a request/reply on the root, and once the root's
		// queue is full there is no way to ask for one.
		let prober = self.connect();
		for _ in 0..80 {
			let _ = self.client.send(Message::new(abi::HEARTBEAT_OP.to_le_bytes().to_vec(), alloc::vec::Vec::new()));
			self.pump();
		}
		advance_clock(skip);
		for _ in 0..128 {
			self.pump();
		}
		// The listing, on a root whose queue is full and which has already stalled once.
		let path: &[u8] = b"vol://tmp";
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&2u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		let _ = self.client.send(Message::new(request, alloc::vec::Vec::new()));
		for _ in 0..64 {
			self.pump();
		}
		// Past the listing's own deadline as well: a listing whose consumer nobody reads POLLS every
		// tick, so leaving one alive means `run_until_idle` never idles and the harness never gets
		// its turn back.
		advance_clock(skip);
		for _ in 0..128 {
			self.pump();
		}
		// Is anybody else still being served? Asked on the prober, because the root is the client
		// that stopped reading.
		let mut heartbeat = alloc::vec::Vec::new();
		heartbeat.extend_from_slice(&abi::HEARTBEAT_OP.to_le_bytes());
		if prober.send(Message::new(heartbeat, alloc::vec::Vec::new())).is_err() {
			return false;
		}
		for _ in 0..4_000 {
			self.pump();
			if let Ok(reply) = prober.recv() {
				return reply.bytes == b"PONG";
			}
		}
		false
	}

	// Time `rounds` heartbeat round-trips on one client, with `crowd` other clients connected and
	// silent. Returns the nanoseconds per round trip.
	//
	// The measurement this exists for. What is being fixed is a SLOPE - the cost of a pass
	// against the number of clients the service listens to - and there was no harness that reported
	// it, so "it got faster" was a feeling and "it hung" was the whole signal a failure gave. Three
	// numbers at three crowd sizes say in one run what a night of bisecting does not.
	fn round_trip_ns_with_crowd(&mut self, crowd: usize, rounds: usize) -> u64 {
		use object::channel::{Channel, Message};
		let mut held: Vec<alloc::sync::Arc<Channel>> = alloc::vec::Vec::new();
		// Connected in batches: a round trip per connection would cost more than the measurement.
		const BATCH: usize = 16;
		let mut asked = 0usize;
		while asked < crowd {
			let batch = BATCH.min(crowd - asked);
			for _ in 0..batch {
				self.client.send(Message::new(abi::CONNECT_OP.to_le_bytes().to_vec(), alloc::vec::Vec::new())).expect("connect");
			}
			asked += batch;
			let mut answered = 0usize;
			for _ in 0..2_000 {
				self.pump();
				while let Ok(reply) = self.client.recv() {
					answered += 1;
					if let Some(cap) = reply.caps.first() {
						held.push(cap.object().into_any_arc().downcast::<Channel>().expect("a connection is a channel"));
					}
				}
				if answered == batch {
					break;
				}
			}
			assert_eq!(answered, batch, "the service answered every connect while building a crowd of {crowd}");
		}
		// The prober is one of the crowd, so what is timed is a client like any other.
		let prober = held.last().cloned().unwrap_or_else(|| self.client.clone());
		let started = arch::tsc::now();
		for _ in 0..rounds {
			prober.send(Message::new(abi::HEARTBEAT_OP.to_le_bytes().to_vec(), alloc::vec::Vec::new())).expect("heartbeat");
			let mut answered = false;
			for _ in 0..10_000 {
				self.pump();
				if prober.recv().is_ok() {
					answered = true;
					break;
				}
			}
			assert!(answered, "the service answered every heartbeat with a crowd of {crowd}");
		}
		let elapsed = arch::tsc::cycles_to_ns(arch::tsc::now().wrapping_sub(started));
		elapsed / rounds as u64
	}

	// Connect over and over until the service refuses, and report how many it granted.
	//
	// A refusal is an empty reply carrying no capability, which is what this call answers with when
	// the table is full or a channel cannot be minted. `None` means it never refused.
	fn connect_until_refused(&mut self, limit: usize) -> Option<usize> {
		use object::channel::{Channel, Message};
		let mut granted: Vec<alloc::sync::Arc<Channel>> = alloc::vec::Vec::new();
		for _ in 0..limit {
			self.client.send(Message::new(abi::CONNECT_OP.to_le_bytes().to_vec(), alloc::vec::Vec::new())).expect("storage connect request");
			let mut answered = false;
			for _ in 0..2_000 {
				self.pump();
				if let Ok(reply) = self.client.recv() {
					match reply.caps.first() {
						Some(cap) => granted.push(cap.object().into_any_arc().downcast::<Channel>().expect("a connection is a channel")),
						// the refusal form: an empty reply with nothing in it.
						None => return Some(granted.len()),
					}
					answered = true;
					break;
				}
			}
			assert!(answered, "the service answered every connect it was given");
		}
		None
	}

	fn stream_idle_until_deadline(&mut self, path: &[u8], corr: u32, skip: u64) -> bool {
		use object::channel::Channel;
		use object::rights::Rights;
		let (service_side, _our_side) = Channel::create();
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&16u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.extend_from_slice(&0u32.to_le_bytes());
		send_cap(&self.client, &request, service_side, Rights::ALL).expect("storage write-stream request");
		// Let the service reach its receive before time moves, so the deadline it computes is the
		// one being tested rather than one already in the past.
		for _ in 0..256 {
			self.pump();
		}
		advance_clock(skip);
		// `_our_side` is held for the whole loop: the sender is present and silent, which is the
		// case the bound exists for. Dropping it would end the stream cleanly and prove nothing.
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = self.client.recv() {
				return le_u32(&reply.bytes, 0) == corr && reply.bytes.get(4) == Some(&0);
			}
		}
		false
	}

	// Ask for a listing, take the consumer, and never read from it.
	//
	// The service produces entries into a channel nobody drains; past the channel's queue depth the
	// send blocks, and an unbounded one held the whole service there. Returns the consumer so the
	// caller can keep it open - dropping it would let the send fail for a different reason.
	fn list_without_reading(&mut self, path: &[u8], corr: u32) -> Option<alloc::sync::Arc<object::channel::Channel>> {
		use object::channel::{Channel, Message};
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&2u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		self.client.send(Message::new(request, alloc::vec::Vec::new())).expect("storage list request");
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = self.client.recv() {
				if le_u32(&reply.bytes, 0) != corr {
					continue;
				}
				return reply.caps.first().and_then(|cap| cap.object().into_any_arc().downcast::<Channel>().ok());
			}
		}
		None
	}

	// The four path verbs, hand-encoded like every other request in this harness: an op, a
	// correlation id, a length-prefixed path and whatever the op adds after it. Each returns
	// whether the service answered `ok`, which is the whole of what these calls promise.
	fn stat(&mut self, path: &[u8], corr: u32) -> Option<(u64, bool)> {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&17u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		let reply = self.request(request, corr)?;
		if reply.bytes.get(4) != Some(&1) {
			return None;
		}
		// [corr 4][ok 1][name lp][size u64][type u8]...
		let name_len = le_u16(&reply.bytes, 5) as usize;
		let at = 7 + name_len;
		Some((le_u64(&reply.bytes, at), reply.bytes.get(at + 8) == Some(&1)))
	}

	fn rename(&mut self, from: &[u8], to: &[u8], corr: u32) -> bool {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&18u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(from.len() as u16).to_le_bytes());
		request.extend_from_slice(from);
		request.extend_from_slice(&(to.len() as u16).to_le_bytes());
		request.extend_from_slice(to);
		self.request(request, corr).is_some_and(|reply| reply.bytes.get(4) == Some(&1))
	}

	fn truncate(&mut self, path: &[u8], length: u64, corr: u32) -> bool {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&19u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.extend_from_slice(&length.to_le_bytes());
		self.request(request, corr).is_some_and(|reply| reply.bytes.get(4) == Some(&1))
	}

	fn touch(&mut self, path: &[u8], create: bool, corr: u32) -> bool {
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&20u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.push(u8::from(create));
		// Zero: this harness has no wall clock to offer, so the service stamps its own.
		request.extend_from_slice(&0u64.to_le_bytes());
		self.request(request, corr).is_some_and(|reply| reply.bytes.get(4) == Some(&1))
	}

	// One window of a file. `None` is a refusal; an empty vector is the end of the file, and the
	// difference between the two is the point of the call.
	fn read_window(&mut self, path: &[u8], offset: u64, length: u32, corr: u32) -> Option<alloc::vec::Vec<u8>> {
		use object::memory_object::MemoryObject;
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&21u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.extend_from_slice(&offset.to_le_bytes());
		request.extend_from_slice(&length.to_le_bytes());
		let reply = self.request(request, corr)?;
		if reply.bytes.get(4) != Some(&1) {
			return None;
		}
		// A `buffer` is a handle and a length; unlike `handle<T>` in a record it writes no
		// placeholder, so the length starts right after the tag.
		let len = le_u64(&reply.bytes, 5) as usize;
		let object = reply.caps.first()?.object().into_any_arc().downcast::<MemoryObject>().ok()?;
		Some(read_from_object(&object, len))
	}

	// Subscribe to a path's changes; the channel is the consumer end of the event stream.
	fn watch(&mut self, path: &[u8], corr: u32) -> Option<alloc::sync::Arc<object::channel::Channel>> {
		use object::channel::Channel;
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&22u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		let reply = self.request(request, corr)?;
		if reply.bytes.get(4) != Some(&1) {
			return None;
		}
		reply.caps.first().and_then(|cap| cap.object().into_any_arc().downcast::<Channel>().ok())
	}

	// Open a transactional writer; the channel speaks the `writer` interface.
	fn open_writer(&mut self, path: &[u8], append: bool, corr: u32) -> Option<alloc::sync::Arc<object::channel::Channel>> {
		use object::channel::Channel;
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&23u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.push(u8::from(append));
		let reply = self.request(request, corr)?;
		if reply.bytes.get(4) != Some(&1) {
			return None;
		}
		reply.caps.first().and_then(|cap| cap.object().into_any_arc().downcast::<Channel>().ok())
	}

	// Drive one op on an open writer session and report whether it succeeded.
	fn writer_op(&mut self, session: &alloc::sync::Arc<object::channel::Channel>, request: alloc::vec::Vec<u8>, corr: u32) -> Option<alloc::vec::Vec<u8>> {
		use object::channel::Message;
		session.send(Message::new(request, alloc::vec::Vec::new())).expect("writer request");
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = session.recv() {
				if le_u32(&reply.bytes, 0) != corr {
					continue;
				}
				return if reply.bytes.get(4) == Some(&1) { Some(reply.bytes) } else { None };
			}
		}
		None
	}

	// Send a request on the root client and collect the reply that carries `corr`.
	//
	// Replies for OTHER correlations are skipped rather than treated as this call's answer: more
	// than one operation can be outstanding at a time, and a watcher's event or a stream's reply
	// landing first is not this call's failure.
	fn request(&mut self, request: alloc::vec::Vec<u8>, corr: u32) -> Option<object::channel::Message> {
		use object::channel::Message;
		self.client.send(Message::new(request, alloc::vec::Vec::new())).expect("storage request");
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = self.client.recv() {
				if le_u32(&reply.bytes, 0) != corr {
					continue;
				}
				return Some(reply);
			}
		}
		None
	}

	fn write(&mut self, path: &[u8], data: &[u8], corr: u32) -> bool {
		matches!(self.write_result(path, data, corr), Some(Ok(())))
	}

	// The same write, KEEPING THE ANSWER instead of flattening it to yes-or-no. `Ok` is the
	// service's success flag and `Err` is the `base.error` byte it refused with, which is the whole
	// point of a case that asks WHY a write failed: through `write` above, a full volume, a
	// read-only one and a bad name are the same `false`. `None` is no reply at all.
	fn write_result(&mut self, path: &[u8], data: &[u8], corr: u32) -> Option<Result<(), u8>> {
		use object::memory_object::MemoryObject;
		use object::rights::Rights;
		let buffer = MemoryObject::create(data.len().max(1)).expect("storage write buffer");
		copy_into_object(&buffer, data);
		let mut request = alloc::vec::Vec::new();
		request.extend_from_slice(&3u16.to_le_bytes());
		request.extend_from_slice(&corr.to_le_bytes());
		request.extend_from_slice(&(path.len() as u16).to_le_bytes());
		request.extend_from_slice(path);
		request.extend_from_slice(&(data.len() as u64).to_le_bytes());
		send_cap(&self.client, &request, buffer, Rights::READ | Rights::MAP | Rights::TRANSFER).expect("storage write request");
		for _ in 0..100_000 {
			self.pump();
			if let Ok(reply) = self.client.recv() {
				if le_u32(&reply.bytes, 0) != corr {
					continue;
				}
				return match reply.bytes.get(4) {
					Some(1) => Some(Ok(())),
					// The reply is `[corr][ok][error]`, so the refusal's code is the byte after the
					// flag - and a reply that stops before it is a malformed one rather than a
					// refusal with a reason, which `None` says and a defaulted zero would not.
					Some(0) => reply.bytes.get(5).map(|code| Err(*code)),
					_ => None,
				};
			}
		}
		None
	}
}

fn fat16_image(files: &[([u8; 11], &[u8])], fill_free: bool) -> alloc::vec::Vec<u8> {
	fat16_image_with_clusters(files, fill_free, 5_000)
}

// The same image with a chosen data capacity. The default 5,000 sectors is 2.5 MB, which is
// ample for the small fixtures every other case writes and far too small for a 4K PNG: a
// conversion that runs to completion and then cannot store its result reports `cannot write
// output`, which reads exactly like a memory failure while being a property of the test's
// media instead. Sizing the medium is part of measuring the conversion.
fn fat16_image_with_clusters(files: &[([u8; 11], &[u8])], fill_free: bool, clusters: usize) -> alloc::vec::Vec<u8> {
	const SECTOR: usize = 512;
	let cluster_count: usize = clusters;
	const RESERVED: usize = 1;
	const ROOT_ENTRIES: usize = 512;
	let fat_sectors = ((cluster_count + 2) * 2).div_ceil(SECTOR);
	let root_sectors = (ROOT_ENTRIES * 32).div_ceil(SECTOR);
	let first_data = RESERVED + fat_sectors + root_sectors;
	let total = first_data + cluster_count;
	let mut image = alloc::vec![0u8; total * SECTOR];
	let fat_offset = RESERVED * SECTOR;
	image[fat_offset..fat_offset + 2].copy_from_slice(&0xfff8u16.to_le_bytes());
	image[fat_offset + 2..fat_offset + 4].copy_from_slice(&0xffffu16.to_le_bytes());
	let root_offset = (RESERVED + fat_sectors) * SECTOR;
	// Files span as many clusters as they need, chained through the FAT. This used to be one cluster
	// per file with an assertion that nothing exceeded 512 bytes, which was true of every image
	// fixture and false of the first audio one: a quarter of a second of mono is eight clusters.
	let mut next_free = 2usize;
	for (index, (name, data)) in files.iter().enumerate() {
		assert!(index < ROOT_ENTRIES, "the fixture has more files than the root directory holds");
		let needed = data.len().div_ceil(SECTOR).max(1);
		assert!(next_free - 2 + needed <= cluster_count, "the fixture image is too small for its files");
		let first = next_free;
		for step in 0..needed {
			let cluster = first + step;
			let fat = fat_offset + cluster * 2;
			let link = if step + 1 == needed { 0xffffu16 } else { (cluster + 1) as u16 };
			image[fat..fat + 2].copy_from_slice(&link.to_le_bytes());
			let start = step * SECTOR;
			let end = (start + SECTOR).min(data.len());
			if start < end {
				let data_offset = (first_data + cluster - 2) * SECTOR;
				image[data_offset..data_offset + (end - start)].copy_from_slice(&data[start..end]);
			}
		}
		next_free = first + needed;
		let entry = root_offset + index * 32;
		image[entry..entry + 11].copy_from_slice(name);
		image[entry + 11] = 0x20;
		image[entry + 26..entry + 28].copy_from_slice(&(first as u16).to_le_bytes());
		image[entry + 28..entry + 32].copy_from_slice(&(data.len() as u32).to_le_bytes());
	}
	if fill_free {
		for cluster in next_free..cluster_count + 2 {
			let fat = fat_offset + cluster * 2;
			image[fat..fat + 2].copy_from_slice(&0xffffu16.to_le_bytes());
		}
	}
	image[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
	image[13] = 1;
	image[14..16].copy_from_slice(&(RESERVED as u16).to_le_bytes());
	image[16] = 1;
	image[17..19].copy_from_slice(&(ROOT_ENTRIES as u16).to_le_bytes());
	image[19..21].copy_from_slice(&(total as u16).to_le_bytes());
	image[22..24].copy_from_slice(&(fat_sectors as u16).to_le_bytes());
	image[510] = 0x55;
	image[511] = 0xaa;
	image
}

fn spawn_dynamic_test_process(domain: alloc::sync::Arc<object::domain::Domain>, main: &[u8], bootstrap: alloc::sync::Arc<object::channel::Channel>) -> alloc::sync::Arc<object::process::Process> {
	fn load(package: &pkg::Package<'_>, process: &object::process::Process, name: &str, loaded: &mut alloc::vec::Vec<alloc::string::String>, visiting: &mut alloc::vec::Vec<alloc::string::String>) {
		if loaded.iter().any(|item| item == name) {
			return;
		}
		assert!(!visiting.iter().any(|item| item == name), "dynamic test provider cycle");
		visiting.push(alloc::string::String::from(name));
		let path = test_library_path(name).expect("dynamic test provider has a manifest destination");
		let bytes = package.lookup(path.as_bytes()).expect("dynamic test provider is staged");
		let elf = bootproto::elf::Elf::parse(bytes).expect("dynamic test provider is ELF");
		let dynamic = elf.dynamic_info().expect("provider dynamic metadata parses").expect("provider has PT_DYNAMIC");
		for dependency in elf.needed_names(&dynamic).expect("provider dependencies parse") {
			load(package, process, dependency, loaded, visiting);
		}
		let bias = 0x2000_0000 + loaded.len() as u64 * 0x0100_0000;
		loader::load_module_into(process, bytes, bias).expect("load dynamic test provider");
		visiting.pop();
		loaded.push(alloc::string::String::from(name));
	}

	let volume = volume_package_bytes().expect("volume package present");
	let package = pkg::Package::parse(volume).expect("volume package parses");
	let process = object::process::Process::new(object::address_space::AddressSpace::create().expect("dynamic test address space"), domain).expect("dynamic test process");
	let elf = bootproto::elf::Elf::parse(main).expect("dynamic test main is ELF");
	let mut loaded = alloc::vec::Vec::new();
	let mut visiting = alloc::vec::Vec::new();
	// A STATIC SERVICE has no providers to load: the same spawn serves it, so a service that changes its linkage is not
	// a change to every test that starts it.
	if let Some(dynamic) = elf.dynamic_info().expect("main dynamic metadata parses") {
		for dependency in elf.needed_names(&dynamic).expect("main dependencies parse") {
			load(&package, &process, dependency, &mut loaded, &mut visiting);
		}
	}
	let entry = loader::load_image_into(&process, main).expect("load dynamic test main");
	let bootstrap = process.install(bootstrap, object::rights::Rights::ALL).expect("a bootstrap handle");
	let thread = loader::create_user_thread(&process, entry, memlayout::USER_STACK_TOP, bootstrap).expect("create dynamic test thread");
	assert!(sched::thread_start(thread), "start dynamic test thread");
	process
}

// Run a tool that holds volumes and nothing else, and capture the one line it prints.
//
// Named for what it does rather than for its first caller: `imgconv` and `audioconv` are the same
// shape of program - a bundle of volume capabilities, an argument string, a line of output, an exit
// - and the harness was already generic when it was called `run_imgconv_harness`.
fn run_volume_tool_result(domain: alloc::sync::Arc<object::domain::Domain>, tool_elf: &[u8], args: &[u8], system: &mut StorageHarness, media: &mut StorageHarness) -> (Option<alloc::vec::Vec<u8>>, u64) {
	use object::channel::{Channel, Message};
	use object::rights::Rights;
	let (bootstrap, child) = Channel::create();
	let (stdout, child_stdout) = Channel::create();
	let process = spawn_dynamic_test_process(domain.clone(), tool_elf, child);
	send_cap(&bootstrap, b"STDOUT", child_stdout, Rights::ALL).expect("the tool's stdout");
	bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
	bootstrap.send(Message::new(launch_context(args, b"vol://system"), alloc::vec::Vec::new())).expect("the tool's arguments");
	send_cap(&bootstrap, b"SYSTEM", system.client.clone(), Rights::ALL).expect("the tool's system volume");
	send_cap(&bootstrap, b"MEDIA", media.client.clone(), Rights::ALL).expect("the tool's media volume");
	for tag in [b"ISO".as_slice(), b"UDF".as_slice(), b"USB".as_slice(), b"RAM".as_slice(), b"TMP".as_slice()] {
		bootstrap.send(Message::new(tag.to_vec(), alloc::vec::Vec::new())).expect("an absent volume");
	}
	bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("volume bundle terminator");
	let mut line = None;
	for _ in 0..100_000 {
		system.pump();
		media.pump();
		if line.is_none()
			&& let Ok(message) = stdout.recv()
		{
			line = Some(message.bytes);
		}
		if line.is_some() && process.is_terminated() {
			break;
		}
	}
	assert!(process.is_terminated(), "the tool exits");
	(line, domain.account().memory().peak())
}

fn run_volume_tool_in(domain: alloc::sync::Arc<object::domain::Domain>, tool_elf: &[u8], args: &[u8], system: &mut StorageHarness, media: &mut StorageHarness) -> (alloc::vec::Vec<u8>, u64) {
	let (line, peak) = run_volume_tool_result(domain, tool_elf, args, system, media);
	(line.expect("the tool prints a result"), peak)
}

fn run_volume_tool(tool_elf: &[u8], args: &[u8], system: &mut StorageHarness, media: &mut StorageHarness) -> alloc::vec::Vec<u8> {
	run_volume_tool_in(sched::root_domain(), tool_elf, args, system, media).0
}

// The reply a display DEVICE gives to `scanout`, ENCODED BY THE GENERATED WRITER.
//
// The record carries a capability, so the bytes and the handle are two halves of one message: the
// writer records the capability and the caller sends the handle beside the bytes, which is what
// `send_cap` does. Generation one, because a harness that hands over one backing and never replaces
// it has exactly one generation - and naming it is what lets the service's presents be accepted.
pub(crate) fn scanout_reply(corr: u32, width: u32, height: u32, len: u64) -> alloc::vec::Vec<u8> {
	use display_device_proto::generated::liber::display_device::v1::Scanout;
	use display_device_proto::generated::liber::graphics::v1::{AlphaMode, ColorSpace, Extent2d, ImageLayout, PixelFormat, RowOrigin};
	let described = Scanout { backing: display_device_proto::codec::Buffer { handle: 0, len }, layout: ImageLayout { size: Extent2d { width, height }, pitch: width * 4, format: PixelFormat::B8g8r8x8Unorm, alpha: AlphaMode::Opaque, color_space: ColorSpace::Srgb, origin: RowOrigin::TopLeft }, visible: Extent2d { width, height }, generation: 1 };
	let (body, _handles) = described.encode_message().expect("a scanout encodes");
	let mut reply = corr.to_le_bytes().to_vec();
	reply.push(1);
	reply.extend_from_slice(&body);
	reply
}

// Answer the service's `events` call on a display device: a channel pair, the consumer end to the
// service, the producer kept for the harness to push events down.
//
// `None` WHEN THE SERVICE DID NOT ASK, which is a real answer rather than a failure: a harness that
// panicked here would be asserting the order of two calls the interface does not order.
pub(crate) fn answer_device_events(gpu: &object::channel::Channel) -> Option<alloc::sync::Arc<object::channel::Channel>> {
	use display_device_proto::codec::Sink;
	use object::channel::Channel;
	use object::rights::Rights;
	let mut request = gpu.recv().ok()?;
	// Generic framebuffer stand-ins have no monitor transport. Answer the typed refusal before
	// the event subscription; real-device gates separately exercise the EDID-capable provider.
	if le_u16(&request.bytes, 0) == display_device_proto::generated::liber::display_device::v1::display_device::OP_MONITOR {
		let mut writer = display_device_proto::codec::VecWriter::new();
		writer.u32(le_u32(&request.bytes, 2))?;
		writer.u8(0)?;
		display_device_proto::generated::liber::display_device::v1::Error::Unsupported.write(&mut writer)?;
		gpu.send(object::channel::Message::new(writer.into_inner()?, alloc::vec::Vec::new())).ok()?;
		sched::run_until_idle();
		request = gpu.recv().ok()?;
	}
	if le_u16(&request.bytes, 0) != 3 {
		return None;
	}
	let (producer, consumer) = Channel::create();
	send_cap(gpu, &le_u32(&request.bytes, 2).to_le_bytes(), consumer, Rights::ALL).ok()?;
	Some(producer)
}

fn viewer_surface(image: &pix::RgbaImage) -> alloc::vec::Vec<u8> {
	let source = image.to_bgrx().expect("viewer source converts to BGRX");
	let mut output = alloc::vec![0u8; 16];
	// THE DESCRIPTORS ARE CHECKED WHERE THEY ARE BUILT, which is what the struct literals could not
	// do: a buffer too small for the geometry it claims, and channel masks that overlap, are both
	// refused here rather than trusted by the blitter.
	let source_image = pix::Image::rgba(&source, image.width, image.height, image.pitch).expect("a decoded image describes itself");
	let destination = pix::Target::packed(&mut output, 2, 2, 8, 4, (16, 8), (8, 8), (0, 8)).expect("a target this test sized itself");
	let result = pix::blit(source_image, destination, pix::Rect { x: 0, y: 0, width: image.width, height: image.height }, true);
	assert!(result.is_some(), "expected viewer pixels render");
	output
}

fn run_imgview_help_harness(imgview_elf: &[u8], system: &mut StorageHarness, media: &mut StorageHarness) {
	use object::channel::{Channel, Message};
	use object::rights::Rights;
	let (bootstrap, child) = Channel::create();
	let (stdout, child_stdout) = Channel::create();
	let process = spawn_dynamic_test_process(sched::root_domain(), imgview_elf, child);
	send_cap(&bootstrap, b"STDOUT", child_stdout, Rights::ALL).expect("imgview help stdout");
	bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
	bootstrap.send(Message::new(crate::tests::launch_context(b"--help", b"vol://system"), alloc::vec::Vec::new())).expect("imgview help args");
	send_cap(&bootstrap, b"SYSTEM", system.client.clone(), Rights::ALL).expect("imgview help system volume");
	send_cap(&bootstrap, b"MEDIA", media.client.clone(), Rights::ALL).expect("imgview help media volume");
	for tag in [b"ISO".as_slice(), b"UDF".as_slice(), b"USB".as_slice(), b"RAM".as_slice(), b"TMP".as_slice()] {
		bootstrap.send(Message::new(tag.to_vec(), alloc::vec::Vec::new())).expect("imgview help absent capability");
	}
	// The bundle ends here; DISPLAY and INPUT_KEYS are separate grants that follow it.
	bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("volume bundle terminator");
	for tag in [b"DISPLAY".as_slice(), b"INPUT_KEYS".as_slice()] {
		bootstrap.send(Message::new(tag.to_vec(), alloc::vec::Vec::new())).expect("imgview help absent capability");
	}
	let output = loop {
		system.pump();
		media.pump();
		if let Ok(message) = stdout.recv() {
			break message.bytes;
		}
	};
	assert_eq!(output, b"Usage: imgview <image>\nDisplays a still image or composited animation frame 0; animation playback is not supported.\nControls: +/= zoom in, - zoom out, hold arrows to pan, Esc/q quit.\n");
	for _ in 0..100_000 {
		system.pump();
		media.pump();
		if process.is_terminated() {
			return;
		}
	}
	panic!("imgview help harness did not exit");
}

#[derive(Clone, Copy)]
enum ImgviewExit {
	KeyQ,
	KeyEscape,
	RawEscape,
	// Ctrl+C as a BYTE on the tty, which is what arrives when the terminal is not holding the
	// viewer as a foreground job - a pty, or a job the tty never took.
	RawInterrupt,
	// Ctrl+C as a SIGNAL, which is what a terminal that IS holding it sends.
	CaughtInterrupt,
	ZoomAndHold,
}

fn run_imgview_harness(imgview_elf: &[u8], path: &[u8], expected: &[u8], system: &mut StorageHarness, media: &mut StorageHarness) {
	run_imgview_harness_with_exit(imgview_elf, path, expected, system, media, ImgviewExit::KeyQ);
}

// A STAND-IN DISPLAY SERVICE FOR ONE SURFACE, speaking the present-queue contract.
//
// The viewer harnesses are about the VIEWER - what it draws and when it redraws - so the service
// half here is the smallest one that is still CORRECT rather than a second DisplayService: one
// surface, one generation, a negotiated queue, and a present that completes the moment it is
// accepted. EVERY FRAME IS DECODED BY THE GENERATED READER AND ANSWERED BY THE GENERATED WRITER,
// which is what stops a harness from becoming a private second copy of a wire format - and what
// makes a wire change break it at the decode instead of silently at a byte offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostCall {
	Presented,
	Focus,
	Closed,
}

struct SurfaceHost {
	display: alloc::sync::Arc<object::channel::Channel>,
	surface: Option<alloc::sync::Arc<object::channel::Channel>>,
	/// The queue's slots. A slot exists from `create-surface` and its pixels arrive later, because
	/// the images are the CLIENT's: it creates them and provides them one at a time.
	images: alloc::vec::Vec<Option<alloc::sync::Arc<object::memory_object::MemoryObject>>>,
	/// The image the client owns, which is the one a present may consume.
	acquired: Option<u32>,
	width: u32,
	height: u32,
	serial: u64,
	generation: u64,
	next_present: u64,
	presents: usize,
	/// Whether the last present named the WHOLE surface rather than a rectangle list. The first
	/// present of a generation must be this one, and a rectangle covering the extent is not it.
	last_whole: bool,
	/// The client's end of the focus proof, kept so a caller can prove the proof a client
	/// transferred onward is the one this surface minted rather than one it invented.
	focus_proof: Option<alloc::sync::Arc<object::channel::Channel>>,
	/// The service ends of everything minted for the client, held open for as long as it holds its
	/// half: a peer that goes away turns the client's endpoint into a closed channel.
	kept: alloc::vec::Vec<alloc::sync::Arc<object::channel::Channel>>,
	/// The service end of the surface's event stream, or `None` while the client has not asked for
	/// one. A CONFIGURATION CHANGE IS AN EVENT AND NOT A REPLY: a client learns that its surface
	/// moved by being told, which is what makes a resize something this harness can DO rather than
	/// something it can only answer questions about.
	events: Option<alloc::sync::Arc<object::channel::Channel>>,
	/// The service end of PRESENT_DONE, on which a present's RELEASE is sent.
	///
	/// A PACED CLIENT STOPS WITHOUT THIS. A frame loop may keep as many presents in flight as it has
	/// images and no more, and what takes one out of flight is the release; a harness that accepted
	/// presents and never released them let a client draw exactly as many frames as it had images and
	/// then wait forever for a completion nobody was going to send.
	done: Option<alloc::sync::Arc<object::channel::Channel>>,
	/// How many events have been sent, which is the sequence number each frame carries.
	event_seq: u32,
	/// How many presents were refused for a configuration that had moved after their image was acquired.
	refused: usize,
}

impl SurfaceHost {
	fn new(display: alloc::sync::Arc<object::channel::Channel>, width: u32, height: u32) -> SurfaceHost {
		SurfaceHost { display, surface: None, images: alloc::vec::Vec::new(), acquired: None, width, height, serial: 1, generation: 1, next_present: 1, presents: 0, last_whole: false, focus_proof: None, kept: alloc::vec::Vec::new(), events: None, done: None, event_seq: 0, refused: 0 }
	}

	fn pitch(&self) -> u32 {
		self.width * 4
	}

	fn image_len(&self) -> u64 {
		u64::from(self.pitch()) * u64::from(self.height)
	}

	fn image(&self, index: usize) -> alloc::sync::Arc<object::memory_object::MemoryObject> {
		self.images[index].clone().expect("the viewer supplied this image")
	}

	fn complete(&self) -> bool {
		!self.images.is_empty() && self.images.iter().all(Option::is_some)
	}

	fn configuration(&self) -> display_proto::generated::liber::display::v1::SurfaceConfiguration {
		use display_proto::generated::liber::display::v1 as display_v1;
		use graphics_proto::generated::liber::graphics::v1::{ColorSpace, Extent2d, PixelFormat};
		display_v1::SurfaceConfiguration { serial: self.serial, generation: self.generation, logical_extent: Extent2d { width: self.width, height: self.height }, physical_extent: Extent2d { width: self.width, height: self.height }, scale: display_v1::ScaleRatio { numerator: 1, denominator: 1 }, transform: display_v1::OutputTransform::Normal, output: 0, format: PixelFormat::B8g8r8x8Unorm, colour: display_v1::OutputColour { space: ColorSpace::Srgb, sdr_white_nits: None, min_nits: None, max_nits: None, max_frame_average_nits: None }, subpixel: display_v1::SubpixelLayout::Unknown, visible: true, focused: true }
	}

	// The correlation, the success tag, then whatever the schema names.
	fn ok_reply(corr: u32, body: &[u8]) -> alloc::vec::Vec<u8> {
		let mut reply = corr.to_le_bytes().to_vec();
		reply.push(1);
		reply.extend_from_slice(body);
		reply
	}

	// Answer at most one pending request, and report the ones a harness waits on.
	fn poll(&mut self) -> Option<HostCall> {
		if let Ok(request) = self.display.recv() {
			return self.connection_call(&request);
		}
		let surface = self.surface.clone()?;
		let request = surface.recv().ok()?;
		self.surface_call(&surface, &request)
	}

	// Run the scheduler and answer until the wanted call arrives. For the scenarios driven by
	// `run_until_idle` rather than by a storage harness's pump.
	fn settle(&mut self, wanted: HostCall, what: &'static str) -> Result<(), &'static str> {
		for _ in 0..4_000 {
			sched::run_until_idle();
			if self.poll() == Some(wanted) {
				return Ok(());
			}
		}
		Err(what)
	}

	/// MOVE THE SURFACE UNDER THE CLIENT, which is what a resize is from the client's side.
	///
	/// A NEW EXTENT IS A NEW GENERATION and every image of the old one is stale, so the slots are
	/// emptied here: what the client must do is re-read the configuration, acknowledge it, ask for
	/// the queue again and supply a new set of images. A harness that changed the extent and kept the
	/// images would be testing a resize that no service performs.
	fn reconfigure(&mut self, width: u32, height: u32) {
		use display_proto::generated::liber::display::v1 as display_v1;
		use display_v1::surface as surface_wire;
		use object::channel::Message;
		self.width = width;
		self.height = height;
		self.serial += 1;
		self.generation += 1;
		self.acquired = None;
		for slot in &mut self.images {
			*slot = None;
		}
		let Some(events) = self.events.clone() else { return };
		let mut frame = [0u8; 256];
		let mut handles = display_proto::codec::Handles::new();
		let event = display_v1::SurfaceEvent::Configure(self.configuration());
		let len = surface_wire::events_frame(self.event_seq, &event, &mut frame, &mut handles).expect("a configure event encodes");
		self.event_seq += 1;
		// A CLIENT THAT HAS ALREADY GONE IS NOT A HARNESS FAULT. The caller drives this from a loop
		// that also watches the process, and the two can cross: the test's own assertions say whether
		// leaving early was right, and a panic here would report the crossing instead of the reason.
		let _ = events.send(Message::new(frame[..len].to_vec(), alloc::vec::Vec::new()));
	}

	fn connection_call(&mut self, request: &object::channel::Message) -> Option<HostCall> {
		use display_proto::codec::Reader;
		use display_proto::generated::liber::display::v1 as display_v1;
		use object::channel::{Channel, Message};
		use object::handle::Capability;
		use object::rights::Rights;

		let mut reader = Reader::new(&request.bytes);
		let op: u16 = reader.u16().expect("a display request names its op");
		let corr: u32 = reader.u32().expect("a display request carries a correlation id");
		match op {
			display_v1::display::OP_CREATE_SURFACE => {
				let wanted = display_v1::SurfaceRequest::read(&mut reader).expect("a surface request decodes");
				reader.finish().expect("and the request is the whole message");
				// `(0, 0)` ASKS FOR THE SERVER'S PREFERRED SIZE, which here is the harness's grid; any
				// other extent is a client that wants a size of its own, and this stands in for a
				// service that gives it one. BOTH ARE REAL CLIENTS: a viewer sizes itself to what it
				// is showing, and a demo is told what window to open.
				if wanted.logical_extent.width != 0 && wanted.logical_extent.height != 0 {
					self.width = wanted.logical_extent.width;
					self.height = wanted.logical_extent.height;
				}
				// THE COUNT IS NEGOTIATED AND CLAMPED RATHER THAN REFUSED, and the answer says what
				// was given - which is why `queue` reports it rather than the interface declaring it.
				let images: u32 = wanted.images.clamp(2, 3);
				let (service_end, client_end) = Channel::create();
				// SLOTS, AND NOT IMAGES. The pixels are the client's to create and to pay for, so
				// what a surface starts with is the count it negotiated and nothing behind it.
				self.images.clear();
				for _ in 0..images {
					self.images.push(None);
				}
				self.surface = Some(service_end);
				self.display.send(Message::new(Self::ok_reply(corr, &0u32.to_le_bytes()), alloc::vec![Capability::new(client_end, Rights::ALL)])).expect("a create-surface reply");
				None
			}
			display_v1::display::OP_IMAGE_LIMITS => {
				let body = display_v1::ImageLimits { minimum: 2, maximum: 3 }.encode_vec().expect("the negotiable range encodes");
				self.display.send(Message::new(Self::ok_reply(corr, &body), alloc::vec::Vec::new())).expect("an image-limits reply");
				None
			}
			other => panic!("the viewer made an unexpected display call {other}"),
		}
	}

	fn surface_call(&mut self, surface: &object::channel::Channel, request: &object::channel::Message) -> Option<HostCall> {
		use display_proto::codec::{Reader, VecWriter};
		use display_proto::generated::liber::display::v1 as display_v1;
		use display_v1::surface as surface_wire;
		use object::channel::{Channel, Message};
		use object::handle::Capability;
		use object::rights::Rights;

		let mut reader = Reader::new(&request.bytes);
		let op: u16 = reader.u16().expect("a surface request names its op");
		let corr: u32 = reader.u32().expect("a surface request carries a correlation id");
		match op {
			surface_wire::OP_CONFIGURATION => {
				reader.finish().expect("a configuration takes no argument");
				let body = self.configuration().encode_vec().expect("a configuration snapshot encodes");
				surface.send(Message::new(Self::ok_reply(corr, &body), alloc::vec::Vec::new())).expect("a configuration reply");
				None
			}
			surface_wire::OP_ACK_CONFIGURE => {
				let serial: u64 = reader.u64().expect("an acknowledgement names a serial");
				reader.finish().expect("and nothing else");
				assert_eq!(serial, self.serial, "an acknowledgement names the current configuration");
				surface.send(Message::new(Self::ok_reply(corr, &[]), alloc::vec::Vec::new())).expect("an acknowledgement reply");
				None
			}
			surface_wire::OP_QUEUE => {
				reader.finish().expect("a queue takes no argument");
				let (producer_service, producer_client) = Channel::create();
				let (done_service, done_client) = Channel::create();
				// THE RECORD'S OWN WRITER RECORDS THE TWO CAPABILITIES: the bytes and the handles
				// are two halves of one message, which is why the capabilities travel beside them.
				let mut writer = VecWriter::new();
				display_v1::PresentQueue { images: self.images.len() as u32, pitch: self.pitch(), generation: self.generation, producer: 0, done: 0 }.write(&mut writer).expect("a present queue encodes");
				let (body, _handles) = writer.into_message();
				self.kept.push(producer_service);
				self.done = Some(done_service);
				surface.send(Message::new(Self::ok_reply(corr, &body), alloc::vec![Capability::new(producer_client, Rights::ALL), Capability::new(done_client, Rights::ALL)])).expect("a queue reply");
				None
			}
			surface_wire::OP_PROVIDE_IMAGE => {
				let index: u32 = reader.u32().expect("a supplied image is named by index");
				let _ = reader.u32().expect("the handle's inline placeholder");
				reader.finish().expect("and nothing else");
				// THE CLIENT CREATED IT AND THE CLIENT PAYS FOR IT, and what arrives is a capability
				// rather than a request for one. The rights are checked because the schema declares
				// them: a service composes FROM these pixels, so `read` and `map` are what it needs
				// and `write` is what it must not be handed.
				let capability = request.caps.first().expect("a supplied image carries its memory object");
				let rights = capability.rights();
				assert!(rights.contains(object::rights::Rights::READ | object::rights::Rights::MAP), "a supplied image carries read and map");
				assert!(!rights.contains(object::rights::Rights::WRITE), "and never write: the service composes from these pixels and not into them");
				let object = capability.object().into_any_arc().downcast::<object::memory_object::MemoryObject>().expect("a presentable image is a MemoryObject");
				// THE OBJECT'S OWN SIZE AND NOT A LENGTH THE CLIENT DECLARED: a supplier that said
				// one number and handed over something smaller would be describing a buffer the
				// service then reads past.
				assert!(object.size() as u64 >= self.image_len(), "a supplied image holds at least pitch by height");
				let slot = self.images.get_mut(index as usize).expect("an index inside the negotiated count");
				assert!(slot.is_none(), "a slot already filled is not refilled within a generation");
				*slot = Some(object);
				surface.send(Message::new(Self::ok_reply(corr, &[]), alloc::vec::Vec::new())).expect("a provide-image reply");
				None
			}
			surface_wire::OP_ACQUIRE_NEXT => {
				reader.finish().expect("an acquire takes no argument");
				// A PRESENT COMPLETES AS SOON AS IT IS ACCEPTED HERE, so the first image is always
				// the one available - and a second acquire while one is out answers `again` rather
				// than blocking, which is the property the whole non-blocking rule exists for.
				let answer = match self.acquired {
					// A PARTIALLY SUPPLIED QUEUE IS A QUEUE THAT CANNOT BE PRESENTED FROM, and a
					// second acquire while one image is out answers `again` rather than blocking -
					// which is the property the whole non-blocking rule exists for.
					_ if !self.complete() => display_v1::AcquiredImage::Again,
					Some(_) => display_v1::AcquiredImage::Again,
					None => {
						self.acquired = Some(0);
						display_v1::AcquiredImage::Image(0)
					}
				};
				let body = answer.encode_vec().expect("an acquire answer encodes");
				surface.send(Message::new(Self::ok_reply(corr, &body), alloc::vec::Vec::new())).expect("an acquire reply");
				None
			}
			surface_wire::OP_ABANDON => {
				let image: u32 = reader.u32().expect("an abandon names an image");
				reader.finish().expect("and nothing else");
				assert_eq!(self.acquired, Some(image), "only an acquired image can be given back");
				self.acquired = None;
				surface.send(Message::new(Self::ok_reply(corr, &[]), alloc::vec::Vec::new())).expect("an abandon reply");
				None
			}
			surface_wire::OP_PRESENT => {
				let image: u32 = reader.u32().expect("a present names its image");
				let serial: u64 = reader.u64().expect("a present names its configuration serial");
				let generation: u64 = reader.u64().expect("a present names its image generation");
				let damage = display_v1::DamageRegion::read(&mut reader).expect("a present carries a damage region");
				reader.finish().expect("and the damage is the whole request");
				self.last_whole = damage.whole;
				// BOTH MUST MATCH THE ACKNOWLEDGED CONFIGURATION AT ACCEPTANCE, which is what stops
				// a frame drawn for one size from ever being shown at another. One that does not is
				// REFUSED as DisplayService refuses it - `invalid`, nothing consumed - because it is
				// no client fault: a frame drawn while the configuration moved under it presents the
				// generation it was drawn for, and the client has to go on from the refusal.
				if serial != self.serial || generation != self.generation {
					self.refused += 1;
					let mut reply = corr.to_le_bytes().to_vec();
					reply.push(0);
					reply.extend_from_slice(&display_v1::Error::Invalid.encode_vec().expect("an error encodes"));
					surface.send(Message::new(reply, alloc::vec::Vec::new())).expect("a present refusal");
					return None;
				}
				assert_eq!(self.acquired, Some(image), "a present CONSUMES an acquired image");
				self.acquired = None;
				let accepted: u64 = self.next_present;
				self.next_present = accepted + 1;
				self.presents += 1;
				surface.send(Message::new(Self::ok_reply(corr, &accepted.to_le_bytes()), alloc::vec::Vec::new())).expect("a present reply");
				// AND THE IMAGE COMES BACK IMMEDIATELY, because this harness scans out nothing: the
				// present is complete the moment it is accepted, and the release is what lets a paced
				// client draw its next frame. The serial is the one just answered and the image is
				// the one it consumed, which is what a client settles by.
				if let Some(done) = self.done.clone() {
					let mut release = accepted.to_le_bytes().to_vec();
					release.extend_from_slice(&image.to_le_bytes());
					done.send(Message::new(release, alloc::vec::Vec::new())).expect("a present release");
				}
				Some(HostCall::Presented)
			}
			surface_wire::OP_EVENTS => {
				reader.finish().expect("an event subscription takes no argument");
				let (kept, client) = Channel::create();
				self.events = Some(kept);
				// A STREAM IS NOT A `result<T, error>`, so its reply carries NO success tag: the
				// correlation and then the stream's capability, and nothing else. A reply with the
				// tag on it fails the client's `finish`, and what the generated client does then is
				// DISCARD the handle and answer `None` - which is a subscription that looks like it
				// worked and a client that never hears another word.
				surface.send(Message::new(corr.to_le_bytes().to_vec(), alloc::vec![Capability::new(client, Rights::ALL)])).expect("an events reply");
				None
			}
			surface_wire::OP_INPUT_FOCUS => {
				reader.finish().expect("a focus proof takes no argument");
				let (kept, client) = Channel::create();
				self.kept.push(kept);
				self.focus_proof = Some(client.clone());
				surface.send(Message::new(Self::ok_reply(corr, &0u32.to_le_bytes()), alloc::vec![Capability::new(client, Rights::ALL)])).expect("a focus proof reply");
				Some(HostCall::Focus)
			}
			surface_wire::OP_CLOSE => {
				reader.finish().expect("a close takes no argument");
				surface.send(Message::new(Self::ok_reply(corr, &[]), alloc::vec::Vec::new())).expect("a close reply");
				Some(HostCall::Closed)
			}
			other => panic!("the viewer made an unexpected surface call {other}"),
		}
	}
}

// Pump the storage harnesses and the stand-in display until it reports the call being waited on.
fn await_host(host: &mut SurfaceHost, system: &mut StorageHarness, media: &mut StorageHarness, wanted: HostCall, what: &str) {
	for _ in 0..200_000 {
		system.pump();
		media.pump();
		if host.poll() == Some(wanted) {
			return;
		}
	}
	panic!("{what}");
}

// NOTHING MAY REDRAW: pump and watch the present counter stand still. A key that produced a frame
// here would be a viewer redrawing for input that changed nothing.
fn assert_no_redraw(host: &mut SurfaceHost, system: &mut StorageHarness, media: &mut StorageHarness, rounds: usize, what: &str) {
	let before = host.presents;
	for _ in 0..rounds {
		system.pump();
		media.pump();
		host.poll();
	}
	assert_eq!(host.presents, before, "{what}");
}

fn run_imgview_harness_with_exit(imgview_elf: &[u8], path: &[u8], expected: &[u8], system: &mut StorageHarness, media: &mut StorageHarness, exit: ImgviewExit) {
	use object::channel::{Channel, Message};
	use object::rights::Rights;
	let (bootstrap, child) = Channel::create();
	let (stdout, child_stdout) = Channel::create();
	let (display, display_client) = Channel::create();
	let (input, input_client) = Channel::create();
	let process = spawn_dynamic_test_process(sched::root_domain(), imgview_elf, child);
	send_cap(&bootstrap, b"STDOUT", child_stdout, Rights::ALL).expect("imgview stdout");
	bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
	bootstrap.send(Message::new(launch_context(path, b"vol://system"), alloc::vec::Vec::new())).expect("imgview args");
	send_cap(&bootstrap, b"SYSTEM", system.client.clone(), Rights::ALL).expect("imgview system volume");
	send_cap(&bootstrap, b"MEDIA", media.client.clone(), Rights::ALL).expect("imgview media volume");
	for tag in [b"ISO".as_slice(), b"UDF".as_slice(), b"USB".as_slice(), b"RAM".as_slice(), b"TMP".as_slice()] {
		bootstrap.send(Message::new(tag.to_vec(), alloc::vec::Vec::new())).expect("imgview absent volume");
	}
	bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("volume bundle terminator");
	send_cap(&bootstrap, b"DISPLAY", display_client, Rights::ALL).expect("imgview display");
	send_cap(&bootstrap, b"INPUT_KEYS", input_client, Rights::ALL).expect("imgview input");

	// THE DISPLAY HALF IS A PRESENT QUEUE NOW, so the harness is one: a surface of its own, a
	// negotiated image count, and a present that names the serial and the generation it was drawn
	// for. The viewer asks for the native size, which is this 2x2 grid.
	let mut host = SurfaceHost::new(display, 2, 2);
	await_host(&mut host, system, media, HostCall::Presented, "imgview presents its first frame");
	assert_eq!(read_from_object(&host.image(0), 16), expected, "imgview presents the expected alpha-converted composited frame");
	await_host(&mut host, system, media, HostCall::Focus, "imgview asks for its surface's input focus");

	let subscribe = loop {
		system.pump();
		media.pump();
		host.poll();
		if let Ok(request) = input.recv() {
			break request;
		}
	};
	assert_eq!(le_u16(&subscribe.bytes, 0), 2, "imgview subscribes to keys");
	let (keys, key_consumer) = Channel::create();
	send_cap(&input, &le_u32(&subscribe.bytes, 2).to_le_bytes(), key_consumer, Rights::ALL).expect("imgview key stream");
	match exit {
		ImgviewExit::KeyQ => {
			keys.send(Message::new(alloc::vec![0, 0, 0, 0, 0x14, 0, 1], alloc::vec::Vec::new())).expect("imgview q key");
		}
		ImgviewExit::KeyEscape => {
			keys.send(Message::new(alloc::vec![0, 0, 0, 0, 0x29, 0, 1], alloc::vec::Vec::new())).expect("imgview escape key");
		}
		ImgviewExit::RawEscape => {
			stdout.send(Message::new(alloc::vec![0x1b], alloc::vec::Vec::new())).expect("imgview raw escape");
		}
		ImgviewExit::RawInterrupt => {
			stdout.send(Message::new(alloc::vec![0x03], alloc::vec::Vec::new())).expect("imgview raw interrupt");
		}
		ImgviewExit::CaughtInterrupt => {
			// AN INTERRUPT IS AN EXIT TOO, AND IT HAS TO GO THROUGH THE TEARDOWN.
			//
			// Unarmed, SIG_INT terminates the process where it stands: the surface is never closed,
			// the raw mode the viewer asked its terminal for is never given back, and the shell that
			// comes back to that terminal reads every keystroke as its own command line. Armed, the
			// same interrupt is a flag the viewer polls - and the close below, which every other
			// exit in this harness also has to reach, is what says it left the way it leaves on `q`.
			//
			// The disposition is driven exactly as the kernel drives a tty's Ctrl+C: the pending
			// flag plus a wake, because the viewer is asleep in `wait_any` and a flag nobody wakes
			// it to read is not a signal.
			assert!(process.is_int_caught(), "imgview arms itself to catch the interrupt rather than be killed by it");
			process.set_int_pending();
			for thread in process.live_threads() {
				sched::wake_thread(&thread);
			}
		}
		ImgviewExit::ZoomAndHold => {
			let send_key = |code: u16, pressed: bool| {
				keys.send(Message::new(alloc::vec![0, 0, 0, 0, code as u8, (code >> 8) as u8, pressed as u8], alloc::vec::Vec::new())).expect("imgview interaction key");
			};
			send_key(0x4f, true);
			assert_no_redraw(&mut host, system, media, 32, "fit-to-screen arrow must not redraw or auto-zoom");
			send_key(0x4f, false);
			for iteration in 0..8 {
				let zoom_in_code = if iteration % 2 == 0 { 0x2e } else { 0x57 };
				send_key(zoom_in_code, true);
				await_host(&mut host, system, media, HostCall::Presented, "imgview interaction redraws with a present");
				send_key(zoom_in_code, false);
			}
			for zoom_out_code in [0x56, 0x2d] {
				send_key(zoom_out_code, true);
				await_host(&mut host, system, media, HostCall::Presented, "imgview interaction zooms out with a present");
				send_key(zoom_out_code, false);
			}
			for _ in 0..20 {
				send_key(0x57, true);
				await_host(&mut host, system, media, HostCall::Presented, "imgview interaction zooms with keypad plus");
				send_key(0x57, false);
			}
			stdout.send(Message::new(alloc::vec![0x1b, b'[', b'C'], alloc::vec::Vec::new())).expect("imgview serial right arrow");
			await_host(&mut host, system, media, HostCall::Presented, "imgview serial arrow redraws with a present");
			send_key(0x4f, true);
			let before_repeat = host.presents;
			for _ in 0..1_000 {
				system.pump();
				media.pump();
				host.poll();
				if host.presents >= before_repeat + 2 {
					break;
				}
				// A loop by count: one tick each pass.
				crate::idle::halt(Some(arch::apic::ticks().saturating_add(1)), sched::runnable);
			}
			assert!(host.presents >= before_repeat + 2, "held arrow must produce repeated pan redraws");
			send_key(0x4f, false);
			assert_no_redraw(&mut host, system, media, 32, "released arrow must stop repeated pan redraws");
			stdout.send(Message::new(alloc::vec![0x1b], alloc::vec::Vec::new())).expect("imgview serial escape");
		}
	}

	// THE SURFACE IS CLOSED BEFORE THE PROGRAM GOES, and the close is ANSWERED: the reply travels on
	// the surface's own channel, so a client that never received one would wait inside its own
	// destructor rather than exiting.
	await_host(&mut host, system, media, HostCall::Closed, "imgview closes its surface");
	for _ in 0..100_000 {
		system.pump();
		media.pump();
		host.poll();
		if process.is_terminated() {
			return;
		}
	}
	panic!("imgview harness did not exit");
}

// Start `lico` on a channel standing in for its terminal, with the grants PermissionManager would
// send, and pump until it has drawn its first frame. Hands back the process, that channel and
// everything written so far, so one caller can assert on the startup sequence and drive the
// program while another takes it straight to an exit it has to survive.
fn start_lico(lico_elf: &[u8], system: &mut StorageHarness) -> (alloc::sync::Arc<object::process::Process>, alloc::sync::Arc<object::channel::Channel>, alloc::vec::Vec<alloc::vec::Vec<u8>>) {
	start_lico_with(lico_elf, system, b"vol://system", &mut [])
}

// The same start, with a working directory of the caller's choosing and REAL clients for volumes
// the plain form grants as bare tags.
//
// A SECOND WRITABLE VOLUME is the only way to reach a whole class of behaviour, because everything
// inside one volume shares its space and therefore its answer: a copy that has to CROSS a boundary,
// a destination that runs out of room while the source has plenty, and the reporting that tells
// those apart. `start_lico` grants exactly one, so none of it was reachable.
fn start_lico_with(lico_elf: &[u8], system: &mut StorageHarness, working: &[u8], extra: &mut [(&[u8], &mut StorageHarness)]) -> (alloc::sync::Arc<object::process::Process>, alloc::sync::Arc<object::channel::Channel>, alloc::vec::Vec<alloc::vec::Vec<u8>>) {
	use object::channel::Channel;

	let (terminal, terminal_child) = Channel::create();
	let process = spawn_lico_on(lico_elf, terminal_child, system, working, extra);
	let mut output = alloc::vec::Vec::new();
	let mut rendered = false;
	for _ in 0..100_000 {
		system.pump();
		for (_, volume) in extra.iter_mut() {
			volume.pump();
		}
		while let Ok(message) = terminal.recv() {
			rendered |= message.bytes.starts_with(b"\x1b[H\x1b[2J\x1b[1mlico\x1b[0m");
			output.push(message.bytes);
		}
		if rendered {
			break;
		}
	}
	assert!(rendered, "lico renders both panels before waiting for input");
	(process, terminal, output)
}

// A REAL TERMINAL, not a channel standing in for one.
//
// Every terminal test in this file hands the program a plain channel and writes escape sequences
// into it by hand. That proves the program's DECODER and nothing about the encoder on the other
// side - and a pointer report is generated by ConsoleService, from a raw device event, through the
// grid geometry and the mouse modes the program itself asked for. If the two disagree the feature
// is broken in front of a person while both halves pass their own tests.
//
// This is the other end: DisplayService over a stand-in scanout so VT 1 has a grid at all, a live
// ConsoleService over it, and the pointer channel InputService would feed. The test plays the
// pointer driver; everything between the device event and the program's input is the real thing.
struct ConsoleHarness {
	gpu: alloc::sync::Arc<object::channel::Channel>,
	focus: alloc::sync::Arc<object::channel::Channel>,
	pointer: alloc::sync::Arc<object::channel::Channel>,
	// VT 1's PROGRAM end: what a program writes its output to and reads its input from.
	program: alloc::sync::Arc<object::channel::Channel>,
	cols: usize,
	rows: usize,
	// The ends that must stay open for the services to keep running, held rather than used.
	_open: alloc::vec::Vec<alloc::sync::Arc<object::channel::Channel>>,
}

impl ConsoleHarness {
	// `cols` by `rows` text cells, at the 8x16 font the console renders with.
	fn start(display_elf: &[u8], console_elf: &[u8], cols: usize, rows: usize) -> ConsoleHarness {
		use object::channel::{Channel, Message};
		use object::dma_buffer::DmaBuffer;
		use object::rights::Rights;

		let (display_boot, display_boot_user) = Channel::create();
		let (display_server, display_client) = Channel::create();
		let (gpu, gpu_user) = Channel::create();
		let (focus, focus_display) = Channel::create();
		let (kill_keep, kill_display) = Channel::create();
		spawn_dynamic_test_process(sched::root_domain(), display_elf, display_boot_user);
		send_cap(&display_boot, b"FOCUS", focus_display, Rights::ALL).expect("focus bootstrap");
		send_cap(&display_boot, b"KILL", kill_display, Rights::ALL).expect("kill bootstrap");
		let (display_admin_keep, display_admin) = Channel::create();
		send_cap(&display_boot, b"ADMIN", display_admin, Rights::ALL).expect("display admin bootstrap");
		send_cap(&display_boot, b"SERVE", display_server, Rights::ALL).expect("serve bootstrap");
		display_boot.send(Message::new(b"DISPLAYCTL".to_vec(), alloc::vec::Vec::new())).expect("display capability bootstrap");
		// THE PROVIDER CATALOGUE, LAST, AND IT IS HOW THIS SERVICE FINDS ITS SCANOUT. DisplayService
		// is not handed a `GPU` channel any more - it subscribes to the display kind and opens a
		// connection to what it finds - so this harness answers that conversation before the
		// framebuffer handshake below, which is the order the service performs them in.
		let (catalogue_server, catalogue_client) = Channel::create();
		send_cap(&display_boot, b"CATALOGUE", catalogue_client, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("the catalogue channel");
		// AN OPTIONAL ROLE'S TAG STILL TRAVELS, carrying nothing: the bootstrap is read POSITIONALLY,
		// so a missing message shifts every read after it.
		display_boot.send(Message::new(b"STATS".to_vec(), alloc::vec::Vec::new())).expect("display stats bootstrap");
		// And the protected-session root, which only AdminService is ever handed: none here.
		display_boot.send(Message::new(b"TRUSTED".to_vec(), alloc::vec::Vec::new())).expect("display trusted bootstrap");
		// And the outputs root, which only the power policy is handed: none here.
		display_boot.send(Message::new(b"OUTPUTS".to_vec(), alloc::vec::Vec::new())).expect("display outputs bootstrap");
		// And the brightness's two roots and the system-key stream, which the deployed system hands it: none here.
		for tag in [&b"BRIGHTNESS"[..], &b"BRIGHTNESSCTL"[..], &b"SYSKEYS"[..], &b"BRIGHTCAT"[..]] {
			display_boot.send(Message::new(tag.to_vec(), alloc::vec::Vec::new())).expect("display brightness bootstrap");
		}

		let width: u32 = (cols * 8) as u32;
		let height: u32 = (rows * 16) as u32;
		sched::run_until_idle();
		serve_provider_catalogue(&catalogue_server, device_proto::generated::liber::device::v1::ProviderKind::Display, gpu_user).expect("the catalogue answered the subscription and the connection");
		sched::run_until_idle();
		let fb_request = gpu.recv().expect("framebuffer request");
		assert_eq!(le_u16(&fb_request.bytes, 0), 1, "DisplayService asks the device for its scanout");
		let Ok(scanout) = DmaBuffer::create_in(&sched::root_domain(), (width * height * 4) as usize) else { panic!("stand-in scanout") };
		let fb_reply = scanout_reply(le_u32(&fb_request.bytes, 2), width, height, (width * height * 4) as u64);
		send_cap(&gpu, &fb_reply, scanout, Rights::READ | Rights::WRITE | Rights::MAP | Rights::TRANSFER).expect("framebuffer response");
		sched::run_until_idle();
		// AND THE EVENT STREAM THE SERVICE OPENS NEXT. A harness that answered the scanout and not
		// this one leaves the service waiting for a reply that never comes, which is exactly what it
		// looks like: a display that never reports online.
		let device_events = answer_device_events(&gpu);
		sched::run_until_idle();
		let online = display_boot.recv().expect("DisplayService online report");
		assert_eq!(&online.bytes[..], b"DisplayService: online", "DisplayService reports in");

		let (console_boot, console_boot_user) = Channel::create();
		let (vt1_console, vt1_program) = Channel::create();
		let (ctl_console, ctl_keep) = Channel::create();
		let (dummy, dummy_keep) = Channel::create();
		let (pointer_console, pointer) = Channel::create();
		spawn_dynamic_test_process(sched::root_domain(), console_elf, console_boot_user);
		send_cap(&console_boot, b"CLIENT", vt1_console, Rights::ALL).expect("CLIENT bootstrap");
		send_cap(&console_boot, b"CONTROL", ctl_console, Rights::ALL).expect("CONTROL bootstrap");
		for tag in [&b"FSTORAGE"[..], &b"FLOG"[..], &b"FDEVICE"[..], &b"FPROCESS"[..], &b"FCONFIG"[..], &b"FTIME"[..], &b"FAUDIO"[..], &b"FSESSION"[..], &b"FPERM"[..], &b"FNET"[..]] {
			send_cap(&console_boot, tag, dummy.clone(), Rights::ALL).expect("factory bootstrap");
		}
		send_cap(&console_boot, b"DISPLAY", display_client, Rights::ALL).expect("DISPLAY bootstrap");
		// THE CAPABILITY THIS HARNESS EXISTS FOR. Every other console test sends this tag as a bare
		// message, so there is no pointer device and `handle_pointer` is never reached.
		send_cap(&console_boot, b"POINTER", pointer_console, Rights::ALL).expect("POINTER bootstrap");
		console_boot.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("READY bootstrap");

		let mut open: alloc::vec::Vec<alloc::sync::Arc<object::channel::Channel>> = alloc::vec![kill_keep, display_admin_keep, ctl_keep, dummy_keep];
		// THE DEVICE'S EVENT PRODUCER IS HELD BY THE HARNESS, because dropping it closes the stream
		// the service is waiting on - and a service whose device stream ends releases it and looks,
		// to anything watching, like a driver that went away.
		if let Some(events) = device_events {
			open.push(events);
		}
		let mut harness = ConsoleHarness { gpu, focus, pointer, program: vt1_program, cols, rows, _open: open };
		// SEVERAL SETTLES, not one: bring-up crosses timed waits (the bounded wait for a
		// ConfigService that is not there, and the display round trips), and `run_until_idle`
		// returns while a thread is parked on a deadline.
		// PUMP UNTIL IT REPORTS, BOUNDED - not a fixed count. Bring-up crosses timed waits and a
		// round trip through this harness for every focus command, and the number of those is a
		// property of the display contract rather than a constant a test should encode: the present
		// queue made it several calls where it was one, and a fixed eight silently became too few.
		let mut reported = None;
		for _ in 0..400 {
			harness.pump();
			if let Ok(message) = console_boot.recv() {
				reported = Some(message);
				break;
			}
		}
		let online = reported.expect("ConsoleService online report");
		assert_eq!(&online.bytes[..], b"ConsoleService: online", "ConsoleService reports in");
		harness
	}

	// One pass of the whole system, answering what the services block on. Returns how many frames
	// were presented, which is the only outside sign that the program on VT 1 drew anything: its
	// output goes to the console, not to this test.
	fn pump(&mut self) -> usize {
		let mut presented = 0;
		sched::run_until_idle();
		while let Ok(command) = self.focus.recv() {
			let _ = command;
			self.focus.send(object::channel::Message::new(b"OK".to_vec(), alloc::vec::Vec::new())).expect("focus acknowledgement");
			sched::run_until_idle();
		}
		while let Ok(message) = self.gpu.recv() {
			// THE TYPED PRESENT, ANSWERED THE WAY A DRIVER ANSWERS IT: the correlation echoed and the
			// acknowledgement that the device took the transfer. Anything else on this channel is a
			// call this stand-in does not implement, and leaving it unanswered is what a device that
			// does not implement it looks like.
			if le_u16(&message.bytes, 0) == 2 {
				presented += 1;
				let mut reply = le_u32(&message.bytes, 2).to_le_bytes().to_vec();
				reply.push(1);
				self.gpu.send(object::channel::Message::new(reply, alloc::vec::Vec::new())).expect("present acknowledgement");
			}
			sched::run_until_idle();
		}
		presented
	}

	// Pump until a frame has been presented and the next pass presents nothing, so the program has
	// drawn AND settled. A fixed number of passes would race the program's first frame.
	fn settle(&mut self, storage: &mut StorageHarness) -> bool {
		let mut drew = false;
		for _ in 0..2_000 {
			storage.pump();
			let presented = self.pump();
			if presented > 0 {
				drew = true;
			} else if drew {
				return true;
			}
		}
		false
	}

	// Press and release the left button over one text cell, as the pointer driver reports it:
	// `[x u16][y u16][buttons u8][wheel i8]` over the normalized 0..0x10000 span. The cell is
	// 1-BASED, the way a mouse report names it, so a test can use the coordinates it asserts on.
	fn click(&mut self, storage: &mut StorageHarness, column: usize, row: usize) {
		let x = ((column.saturating_sub(1) * 0x1_0000 + 0x8000) / self.cols) as u16;
		let y = ((row.saturating_sub(1) * 0x1_0000 + 0x8000) / self.rows) as u16;
		for buttons in [1u8, 0u8] {
			let mut bytes = alloc::vec::Vec::new();
			bytes.extend_from_slice(&x.to_le_bytes());
			bytes.extend_from_slice(&y.to_le_bytes());
			bytes.push(buttons);
			bytes.push(0);
			self.pointer.send(object::channel::Message::new(bytes, alloc::vec::Vec::new())).expect("pointer event");
			for _ in 0..64 {
				storage.pump();
				self.pump();
			}
		}
	}
}

// The grants PermissionManager would send, onto a terminal the caller chose. Split out so `lico`
// can be started on a REAL one - a VT belonging to a live ConsoleService - as easily as on a plain
// channel: everything about the bootstrap is the same, and the terminal is the whole difference.
fn spawn_lico_on(lico_elf: &[u8], terminal_child: alloc::sync::Arc<object::channel::Channel>, system: &mut StorageHarness, working: &[u8], extra: &mut [(&[u8], &mut StorageHarness)]) -> alloc::sync::Arc<object::process::Process> {
	// `lico` reads its launch broker where the other two read their selected file: one tag, in the
	// same position, before the volume bundle.
	spawn_terminal_app_on(lico_elf, terminal_child, b"PERMISSION", b"", system, working, extra)
}

// The governed launch bundle for a terminal application, onto a terminal the caller chose.
//
// `first` is the one tag that differs between the three: `lico` takes a launch broker there and the
// viewer and the editor take a selected file. Everything after it is the vocabulary, IN ITS ORDER -
// `recv_tagged` blocks, so a tag read out of turn consumes the message that was actually next, and
// this staging is hand-written, which is exactly where that goes unnoticed.
fn spawn_terminal_app_on(elf: &[u8], terminal_child: alloc::sync::Arc<object::channel::Channel>, first: &[u8], arguments: &[u8], system: &mut StorageHarness, working: &[u8], extra: &mut [(&[u8], &mut StorageHarness)]) -> alloc::sync::Arc<object::process::Process> {
	use object::channel::{Channel, Message};
	use object::rights::Rights;

	let (bootstrap, child) = Channel::create();
	let process = spawn_dynamic_test_process(sched::root_domain(), elf, child);
	send_cap(&bootstrap, b"STDOUT", terminal_child, Rights::ALL).expect("terminal bootstrap");
	bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
	bootstrap.send(Message::new(launch_context(arguments, working), alloc::vec::Vec::new())).expect("launch arguments");
	bootstrap.send(Message::new(first.to_vec(), alloc::vec::Vec::new())).expect("absent first grant");
	send_cap(&bootstrap, b"SYSTEM", system.client.clone(), Rights::ALL).expect("system volume");
	for tag in [b"MEDIA".as_slice(), b"ISO".as_slice(), b"UDF".as_slice(), b"USB".as_slice(), b"RAM".as_slice(), b"TMP".as_slice()] {
		match extra.iter_mut().find(|(name, _)| *name == tag) {
			Some((_, volume)) => send_cap(&bootstrap, tag, volume.client.clone(), Rights::ALL).expect("extra volume"),
			None => bootstrap.send(Message::new(tag.to_vec(), alloc::vec::Vec::new())).expect("absent volume"),
		}
	}
	bootstrap.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("volume bundle terminator");
	// THE TWO GRANTS THIS HARNESS WITHHOLDS, sent as bare messages so the tag arrives and the
	// capability does not. These programs take a launch broker or a selected file and their own
	// asset directory from PermissionManager; here they get neither, which is a state they have to
	// run in - a program that blocked forever waiting for a grant nobody sent would be one that
	// could not start on a boot that granted less than the full set.
	bootstrap.send(Message::new(b"APP_ASSETS".to_vec(), alloc::vec::Vec::new())).expect("absent asset directory");
	process
}

// Type at `lico`'s terminal, one message per call.
//
// A RUN OF BYTES RATHER THAN ONE PER BYTE, which is both what a terminal delivers and what the
// channel can hold: the decoder is a byte-stream state machine, so the framing is not its business,
// and a test that erases a pre-filled prompt sends forty backspaces before the program is given a
// turn to read any of them. One message each filled the queue and the send was refused.
fn lico_type(terminal: &alloc::sync::Arc<object::channel::Channel>, keys: &[u8]) {
	use object::channel::Message;
	terminal.send(Message::new(keys.to_vec(), alloc::vec::Vec::new())).expect("lico typed input");
}

// Pump every service `lico` was granted until a frame contains `needle`, and hand that frame back.
// The frame rather than a flag: a status line is worth asserting on twice, once for the counts and
// once for the reason, and a caller that got only `true` would have to drive the loop again.
fn lico_await(terminal: &alloc::sync::Arc<object::channel::Channel>, needle: &[u8], volumes: &mut [&mut StorageHarness]) -> Option<alloc::vec::Vec<u8>> {
	for _ in 0..400_000 {
		for volume in volumes.iter_mut() {
			volume.pump();
		}
		while let Ok(message) = terminal.recv() {
			if message.bytes.windows(needle.len()).any(|window| window == needle) {
				return Some(message.bytes);
			}
		}
	}
	None
}

fn run_lico_harness(lico_elf: &[u8], system: &mut StorageHarness) {
	use object::channel::Message;

	let (process, terminal, mut output) = start_lico(lico_elf, system);
	assert_eq!(output.get(0).map(Vec::as_slice), Some(b"\x1b[?1049h".as_slice()), "lico enters the alternate screen first");
	// By CONTENT, not by position. This read message four, which was the mouse request only while
	// two tty-mode escapes sat in front of it - and those are gone: raw and echo are a request on
	// the terminal's control channel now, not bytes a file could also contain. A positional
	// assertion on a byte stream breaks whenever the stream is one message shorter, which says
	// nothing about what the program asked for.
	assert!(output.iter().any(|line| line.as_slice() == b"\x1b[?1000h"), "lico requests pointer press reports");
	// AND THE MODE ESCAPES ARE NOT THERE AT ALL. This is the property the change bought: no output
	// a program can produce - and therefore no file it can print - sets the tty's modes.
	assert!(!output.iter().any(|line| line.windows(4).any(|w| w == b"9001" || w == b"9002")), "the tty's modes are not settable from the output stream");
	let initial: alloc::vec::Vec<u8> = output.iter().flat_map(|line| line.iter().copied()).collect();
	assert!(initial.windows(b">vol://system".len()).any(|window| window == b">vol://system"), "left panel begins active");

	terminal.send(Message::new(b"\t".to_vec(), alloc::vec::Vec::new())).expect("lico tab focus input");
	let mut switched = false;
	for _ in 0..100_000 {
		system.pump();
		while let Ok(message) = terminal.recv() {
			switched |= message.bytes.windows(b" | >vol://system".len()).any(|window| window == b" | >vol://system");
			output.push(message.bytes);
		}
		if switched {
			break;
		}
	}
	assert!(switched, "Tab moves the active panel to the right side");

	// F7 MAKES A DIRECTORY, and this is the first thing in this test that changes the volume rather
	// than the screen. It is worth having at exactly this layer: the mkdir path runs through the
	// prompt mode, the volume client the panel's own URI names, and the refresh afterwards - and a
	// manager that drew a directory it had not created, or created one and did not show it, would
	// look identical from any one of those three alone.
	terminal.send(Message::new(b"\x1b[18~".to_vec(), alloc::vec::Vec::new())).expect("lico F7 input");
	for byte in b"licodir" {
		terminal.send(Message::new(alloc::vec![*byte], alloc::vec::Vec::new())).expect("lico directory name");
	}
	terminal.send(Message::new(b"\r".to_vec(), alloc::vec::Vec::new())).expect("lico confirms the name");
	let mut created = false;
	for _ in 0..200_000 {
		system.pump();
		while let Ok(message) = terminal.recv() {
			created |= message.bytes.windows(b"licodir/".len()).any(|window| window == b"licodir/");
			output.push(message.bytes);
		}
		if created {
			break;
		}
	}
	assert!(created, "F7 creates the directory and the panel shows it, with the trailing separator that marks one");

	// F8 DELETES IT AGAIN, AND THIS IS THE ASSERTION THAT FOUND THE JOB LOOP'S HANG. A delete is not
	// a call the manager makes and waits on: it is planned, then advanced a few steps per turn of
	// the input loop, so this drives the ONE path in the suite where the manager has work of its own
	// to do between keystrokes. Nothing else here would notice a job that never gets a turn.
	//
	// The entry is named rather than pointed at - `+` tags by pattern, so the test does not depend
	// on where the cursor landed or on how the panel happens to be sorted. Then the typed
	// confirmation, which the delete requires and a keystroke cannot give.
	terminal.send(Message::new(b"+".to_vec(), alloc::vec::Vec::new())).expect("lico tag-by-pattern input");
	for byte in b"licodir" {
		terminal.send(Message::new(alloc::vec![*byte], alloc::vec::Vec::new())).expect("lico tag pattern");
	}
	terminal.send(Message::new(b"\r".to_vec(), alloc::vec::Vec::new())).expect("lico confirms the pattern");
	terminal.send(Message::new(b"\x1b[19~".to_vec(), alloc::vec::Vec::new())).expect("lico F8 input");
	for byte in b"yes" {
		terminal.send(Message::new(alloc::vec![*byte], alloc::vec::Vec::new())).expect("lico delete confirmation");
	}
	terminal.send(Message::new(b"\r".to_vec(), alloc::vec::Vec::new())).expect("lico confirms the delete");
	// The completed frame is the one to read, and it carries BOTH halves of the claim: the job ran
	// to its end, and the refreshed panel no longer lists what it removed. A count alone would pass
	// for an operation that reported success and deleted nothing.
	let mut settled: Option<alloc::vec::Vec<u8>> = None;
	for _ in 0..200_000 {
		system.pump();
		while let Ok(message) = terminal.recv() {
			if settled.is_none() && message.bytes.windows(b"1 done, 0 refused".len()).any(|window| window == b"1 done, 0 refused") {
				settled = Some(message.bytes.clone());
			}
			output.push(message.bytes);
		}
		if settled.is_some() {
			break;
		}
	}
	let settled = settled.expect("F8 advances the delete job to completion and reports one entry done");
	assert!(!settled.windows(b"licodir/".len()).any(|window| window == b"licodir/"), "the panel refreshed after the delete no longer lists the directory it removed");

	terminal.send(Message::new(b"\x1b[21~".to_vec(), alloc::vec::Vec::new())).expect("lico F10 input");
	for _ in 0..100_000 {
		system.pump();
		while let Ok(message) = terminal.recv() {
			output.push(message.bytes);
		}
		if process.is_terminated() {
			break;
		}
	}
	assert!(process.is_terminated(), "lico exits after F10");
	assert_restored_in_order(&output);
}

// THE RESTORE SEQUENCE, READ THE SAME WAY WHATEVER ENDED THE PROGRAM. Which is the point of having
// it as a function: the claim is that EVERY exit restores the terminal, and a claim about every
// exit that is only ever checked against one of them is a claim about that one.
//
// The tty's raw and echo modes are not in this list: they are requests on the terminal's control
// channel, not escapes in the output stream. What is left is the terminal's own state - mouse
// reporting, the cursor, the alternate screen - which a program may set for its own screen and
// which no file's contents can misuse.
fn assert_restored_in_order(output: &[alloc::vec::Vec<u8>]) {
	let restore = [b"\x1b[?1006l".as_slice(), b"\x1b[?1000l".as_slice(), b"\x1b[?25h".as_slice(), b"\x1b[?1049l".as_slice()];
	let mut cursor = 0;
	for expected in restore {
		let position = output[cursor..].iter().position(|line| line == expected).expect("lico restores every terminal mode in order");
		cursor += position + 1;
	}
}

// AN INTERRUPT IS AN EXIT TOO, and it is the one a person actually reaches for. `lico` arms itself
// to CATCH Ctrl+C rather than be killed by it, which is the only reason its terminal can be put
// back at all - an uncaught SIG_INT terminates the process where it stands, and a program that
// died inside the alternate screen with the cursor hidden leaves the shell it returns to unusable.
//
// So this drives the caught disposition exactly as the kernel does for a tty's Ctrl+C - the pending
// flag plus a wake, because the manager is asleep in `wait_any` and a flag nobody wakes it to read
// is not a signal - and then asks for the same restore sequence the F10 exit produces.
fn run_lico_interrupt_harness(lico_elf: &[u8], system: &mut StorageHarness) {
	let (process, terminal, mut output) = start_lico(lico_elf, system);
	assert!(process.is_int_caught(), "lico arms itself to catch the interrupt rather than be killed by it");

	process.set_int_pending();
	for thread in process.live_threads() {
		sched::wake_thread(&thread);
	}
	for _ in 0..100_000 {
		system.pump();
		while let Ok(message) = terminal.recv() {
			output.push(message.bytes);
		}
		if process.is_terminated() {
			break;
		}
	}
	assert!(process.is_terminated(), "lico exits on an interrupt instead of ignoring it");
	assert_restored_in_order(&output);
}

// Kernel-thread body that drops to ring 3 running the embedded cooperative-yield
// program. Each instance takes a distinct slot so two can be alive on the same
// core at once (their user pages share the kernel address space at non-overlapping
// virtual addresses). The program yields several times before reporting in, so two
// instances interleave through the scheduler.
extern "C" fn user_yield_thread_body(handle: u64) {
	use core::sync::atomic::{AtomicU64, Ordering};
	use mem::frame::{self, PAGE_SIZE};
	static SLOT: AtomicU64 = AtomicU64::new(0);
	let slot = SLOT.fetch_add(1, Ordering::Relaxed);
	let code_va = 0x0000_0000_5000_0000 + slot * 0x0010_0000;
	let stack_va = code_va + 0x0001_0000;
	let code = frame::allocate().expect("user code frame");
	let stack = frame::allocate().expect("user stack frame");
	let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
	arch::paging::map_page(code_va, code, flags);
	arch::paging::map_page(stack_va, stack, flags | arch::paging::NO_EXECUTE);
	let program = arch::usermode::program_yield_bytes();
	unsafe {
		arch::paging::copy_to_user_page(code_va, program);
		arch::usermode::enter(code_va, stack_va + PAGE_SIZE, handle);
	}
	arch::paging::unmap_page(code_va);
	arch::paging::unmap_page(stack_va);
	unsafe { frame::deallocate(code) };
	unsafe { frame::deallocate(stack) };
}
