use super::*;

fn wait_message(storage: &mut StorageHarness, channel: &object::channel::Channel, description: &str) -> object::channel::Message {
	for _ in 0..100_000 {
		storage.pump();
		if let Ok(message) = channel.recv() {
			return message;
		}
	}
	panic!("{description}");
}

fn wait_terminated(storage: &mut StorageHarness, process: &object::process::Process, description: &str) {
	for _ in 0..100_000 {
		storage.pump();
		if process.is_terminated() {
			return;
		}
	}
	panic!("{description}");
}

fn start_process_service(storage: &mut StorageHarness, package: &pkg::Package<'static>) -> alloc::sync::Arc<object::channel::Channel> {
	use object::channel::Channel;
	use object::rights::Rights;

	let init = init_package_bytes().expect("init package");
	let process_elf = package.lookup(b"process_service.lsexe").expect("ProcessService image");
	let (boot, boot_user) = Channel::create();
	let (server, client) = Channel::create();
	loader::spawn_elf_process(sched::root_domain(), process_elf, boot_user, Rights::ALL).expect("spawn ProcessService");
	send_package(&boot, init).expect("ProcessService package bootstrap");
	send_cap(&boot, b"STORAGE", storage.connect(), Rights::ALL).expect("ProcessService storage bootstrap");
	// The development registry, with its far end dropped: nothing answers, so every
	// launch reads the volume. The handoff itself cannot be skipped - the bootstrap
	// consumes one message per handoff in order, so a missing one swallows the SERVE
	// channel and the service then blocks for a message that already came and went.
	let (registry_server, registry_client) = Channel::create();
	core::mem::drop(registry_server);
	send_cap(&boot, b"REGISTRY", registry_client, Rights::ALL).expect("ProcessService registry bootstrap");
	send_cap(&boot, b"SERVE", server, Rights::ALL).expect("ProcessService serve bootstrap");
	send_supervise_root(&boot).expect("ProcessService supervise bootstrap");
	let online = wait_message(storage, &boot, "ProcessService did not report online");
	assert_eq!(&online.bytes[..], b"ProcessService: online", "ProcessService serves the fresh system volume");
	client
}

fn launch_volume_program(storage: &mut StorageHarness, process_client: &alloc::sync::Arc<object::channel::Channel>, name: &str, correlation: u32) -> (alloc::sync::Arc<object::channel::Channel>, alloc::sync::Arc<object::process::Process>) {
	use object::channel::Channel;
	use object::process::Process;
	use object::rights::Rights;

	let (bootstrap, child) = Channel::create();
	let mut request = alloc::vec::Vec::new();
	request.extend_from_slice(&3u16.to_le_bytes());
	request.extend_from_slice(&correlation.to_le_bytes());
	request.extend_from_slice(&(name.len() as u16).to_le_bytes());
	request.extend_from_slice(name.as_bytes());
	request.extend_from_slice(&0u32.to_le_bytes());
	send_cap(process_client, &request, child, Rights::ALL).expect("volume program launch request");
	let reply = wait_message(storage, process_client, "ProcessService did not answer the volume launch");
	assert_eq!(le_u32(&reply.bytes, 0), correlation, "volume launch echoes its correlation id");
	assert_eq!(reply.bytes.get(4), Some(&1), "the program loads from its manifest path on the fresh volume");
	let process = reply.caps.first().expect("volume launch returns a Process").object().into_any_arc().downcast::<Process>().expect("volume launch capability is a Process");
	(bootstrap, process)
}

fn start_config_service(storage: &mut StorageHarness, process_client: &alloc::sync::Arc<object::channel::Channel>, correlation: u32) -> (alloc::sync::Arc<object::channel::Channel>, alloc::sync::Arc<object::process::Process>) {
	let (client, _owners, process) = start_config_service_with_owners(storage, process_client, correlation);
	(client, process)
}

// THE SAME, AND THE OWNERS' CONNECTIONS WITH IT: the device policies' and then the restart policies'.
//
// Authority over a reserved namespace - `device.policy.` and `service.restart.` - comes from WHICH
// CONNECTION a request arrives on: the supervisor mints a serve root for each, hands the client end
// of the first to DeviceManager and keeps the second's for itself, and `POLICYOWNER` and
// `RESTARTOWNER` are how the server learns which channels those are. A harness that only ever holds
// an ordinary connection cannot ask the question a namespace exists to answer - whether an ordinary
// `CAP_CONFIG` holder can write a device's stored policy - so this one holds every end of the
// distinction.
fn start_config_service_with_owners(storage: &mut StorageHarness, process_client: &alloc::sync::Arc<object::channel::Channel>, correlation: u32) -> (alloc::sync::Arc<object::channel::Channel>, [alloc::sync::Arc<object::channel::Channel>; 2], alloc::sync::Arc<object::process::Process>) {
	use object::channel::Channel;
	use object::rights::Rights;

	let (boot, process) = launch_volume_program(storage, process_client, "config_service", correlation);
	let (server, client) = Channel::create();
	let (policy_server, policy_client) = Channel::create();
	let (restart_server, restart_client) = Channel::create();
	let scope = storage.open_directory(b"vol://system/libexec/config_service");
	send_cap(&boot, b"STORAGE", scope, Rights::ALL).expect("ConfigService directory scope bootstrap");
	// BEFORE `SERVE`, because the service's bootstrap loop ends on `SERVE`.
	send_cap(&boot, b"POLICYOWNER", policy_server, Rights::ALL).expect("ConfigService policy-owner bootstrap");
	send_cap(&boot, b"RESTARTOWNER", restart_server, Rights::ALL).expect("ConfigService restart-owner bootstrap");
	send_cap(&boot, b"SERVE", server, Rights::ALL).expect("ConfigService serve bootstrap");
	let online = wait_message(storage, &boot, "ConfigService did not report online");
	assert_eq!(&online.bytes[..], b"ConfigService: online", "ConfigService starts from libexec on the fresh volume");
	(client, [policy_client, restart_client], process)
}

// A `config` request on the wire, built the way the service's generated dispatch reads it: opcode,
// correlation, then the fields. Used by the reserved-namespace assertions below.
fn config_set(correlation: u32, key: &[u8], value: &[u8]) -> alloc::vec::Vec<u8> {
	let mut request = alloc::vec::Vec::new();
	request.extend_from_slice(&3u16.to_le_bytes());
	request.extend_from_slice(&correlation.to_le_bytes());
	request.extend_from_slice(&(key.len() as u16).to_le_bytes());
	request.extend_from_slice(key);
	request.extend_from_slice(&(value.len() as u16).to_le_bytes());
	request.extend_from_slice(value);
	request
}

fn config_get(correlation: u32, key: &[u8]) -> alloc::vec::Vec<u8> {
	let mut request = alloc::vec::Vec::new();
	request.extend_from_slice(&1u16.to_le_bytes());
	request.extend_from_slice(&correlation.to_le_bytes());
	request.extend_from_slice(&(key.len() as u16).to_le_bytes());
	request.extend_from_slice(key);
	request
}

fn config_remove(correlation: u32, key: &[u8]) -> alloc::vec::Vec<u8> {
	let mut request = alloc::vec::Vec::new();
	request.extend_from_slice(&4u16.to_le_bytes());
	request.extend_from_slice(&correlation.to_le_bytes());
	request.extend_from_slice(&(key.len() as u16).to_le_bytes());
	request.extend_from_slice(key);
	request
}

fn start_log_service(storage: &mut StorageHarness, package: &pkg::Package<'static>) -> (alloc::sync::Arc<object::channel::Channel>, alloc::sync::Arc<object::channel::Channel>) {
	use object::channel::Channel;
	use object::rights::Rights;

	let log_elf = package.lookup(b"log_service.lsexe").expect("LogService image");
	let (boot, boot_user) = Channel::create();
	let (server, client) = Channel::create();
	loader::spawn_elf_process(sched::root_domain(), log_elf, boot_user, Rights::ALL).expect("spawn LogService");
	// Narrowed as the supervisor narrows it: LogService checks its serve root against the generated
	// plan, and a role carrying more than the plan allows is refused rather than quietly accepted.
	send_cap(&boot, b"SERVE", server, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("LogService serve bootstrap");
	let online = wait_message(storage, &boot, "LogService did not report online");
	assert_eq!(&online.bytes[..], b"LogService: online", "LogService reports in");
	send_cap(&boot, b"STORAGE", storage.open_directory(b"vol://system/log"), Rights::ALL).expect("LogService journal scope bootstrap");
	for _ in 0..16 {
		storage.pump();
	}
	(boot, client)
}

fn emit_persistent_log_entry(storage: &mut StorageHarness, log_client: &object::channel::Channel, correlation: u32) {
	use abi::log::{self, Severity};
	use object::channel::Message;

	let mut entry = [0u8; 256];
	let len = log::encode(1, Severity::Error, b"volume-layout", &[(b"event" as &[u8], b"persisted" as &[u8])], &mut entry).expect("encode journal entry");
	let mut request = alloc::vec::Vec::new();
	request.extend_from_slice(&1u16.to_le_bytes());
	request.extend_from_slice(&correlation.to_le_bytes());
	request.extend_from_slice(&entry[..len]);
	log_client.send(Message::new(request, alloc::vec::Vec::new())).expect("LogService emit request");
	let reply = wait_message(storage, log_client, "LogService did not acknowledge the persistent entry");
	assert_eq!(le_u32(&reply.bytes, 0), correlation, "LogService emit echoes its correlation id");
	assert_eq!(reply.bytes.get(4), Some(&1), "an error entry flushes to the system journal");
}

fn query_previous_log_boot(storage: &mut StorageHarness, log_client: &object::channel::Channel, correlation: u32, boot: u32) -> object::channel::Message {
	use object::channel::Message;

	let mut request = alloc::vec::Vec::new();
	request.extend_from_slice(&2u16.to_le_bytes());
	request.extend_from_slice(&correlation.to_le_bytes());
	request.extend_from_slice(&[0, 0, 0, 1]);
	request.extend_from_slice(&boot.to_le_bytes());
	request.extend_from_slice(&0u32.to_le_bytes());
	log_client.send(Message::new(request, alloc::vec::Vec::new())).expect("LogService boot query request");
	wait_message(storage, log_client, "LogService did not answer the previous-boot query")
}

tagged_test!(directory_scoped_storage_clients_cannot_escape_their_grant, [Filesystem, Storage, VolumeLayout, VolumeScope], id = "kernel.volume_layout.directory_scoped_storage_clients_cannot_escape_their_grant", covers = ["liberfs", "storage"]);
fn directory_scoped_storage_clients_cannot_escape_their_grant() {
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let component = test_factory_path("liber-component").expect("component factory path");
	let component_directory = component.rsplit_once('/').expect("component path has an owner directory").0;
	let component_uri = alloc::format!("vol://system/{component}");
	let hello = test_factory_path("hello").expect("hello factory path");
	let hello_uri = alloc::format!("vol://system/{hello}");
	let config = test_runtime_path("config-tree").expect("config runtime path");
	let config_uri = alloc::format!("vol://system/{config}");
	let mut storage = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);

	let full = storage.connect();
	let expected = volume_file(volume, component.as_bytes()).expect("component payload in the archive");
	assert_eq!(storage.open_from(&full, component_uri.as_bytes(), 0xd100), Some(expected), "a full client reaches the seeded component payload");

	let scope_uri = alloc::format!("vol://system/{component_directory}");
	let scope = storage.open_directory(scope_uri.as_bytes());
	assert!(storage.open_from(&scope, component_uri.as_bytes(), 0xd101).is_some(), "the directory scope reads its own component payload");
	assert!(storage.open_from(&scope, hello_uri.as_bytes(), 0xd102).is_none(), "the directory scope cannot read a factory file outside its grant");
	assert!(storage.open_from(&scope, config_uri.as_bytes(), 0xd103).is_none(), "the directory scope cannot read ConfigService state outside its grant");

	let child = storage.connect_from(&scope);
	assert!(storage.open_from(&child, hello_uri.as_bytes(), 0xd104).is_none(), "a child minted by a directory scope cannot widen to the volume root");

	// THE SELECTED-FILE GRANT IS NARROWER STILL, and this is what it buys over a directory scope:
	// a program handed one file to open cannot reopen the file BESIDE it. A directory scope can -
	// that is what a directory is - so a viewer opened on one file through a directory grant would
	// hold every file in that directory in order to show one of them.
	let file = storage.open_file(component_uri.as_bytes(), false);
	assert!(storage.open_from(&file, component_uri.as_bytes(), 0xd110).is_some(), "the file scope reads the one file it was granted");
	assert!(storage.open_from(&file, hello_uri.as_bytes(), 0xd111).is_none(), "and cannot read a file outside it");
	// EQUALITY AND NOT A PREFIX, measured with a pair that EXISTS: a grant over the DIRECTORY's own
	// path must not reach the file inside it. A prefix test would admit that file - and would admit
	// `notes.txt.bak` for a grant over `notes.txt` - so the assertion needs a real file whose path
	// begins with the granted one, rather than an absent sibling that reads as denied either way.
	let by_prefix = storage.open_file(scope_uri.as_bytes(), false);
	assert!(storage.open_from(&by_prefix, component_uri.as_bytes(), 0xd112).is_none(), "a file grant over a directory's path does not reach the file inside it");

	// A CHILD OF A FILE SCOPE IS A FILE SCOPE. `connect` carries the caller's scope, so a grant
	// cannot mint itself a broader one.
	let narrowed = storage.connect_from(&file);
	assert!(storage.open_from(&narrowed, hello_uri.as_bytes(), 0xd114).is_none(), "a child minted by a file scope cannot widen either");
	assert!(storage.open_from(&narrowed, component_uri.as_bytes(), 0xd115).is_some(), "and still reaches the file it was minted from");

	// READ-ONLY MEANS THERE IS NOTHING TO PUBLISH THROUGH, and it is StorageService that says so
	// rather than the program's own good behaviour: a viewer handed a read-only grant is refused a
	// transactional writer over the very file it is showing.
	assert!(!storage.can_open_writer(&file, component_uri.as_bytes(), 0xd116), "a read-only file grant is refused a writer over its own file");
	let writable = storage.open_file(config_uri.as_bytes(), true);
	assert!(storage.can_open_writer(&writable, config_uri.as_bytes(), 0xd117), "a writable file grant may publish through");
	assert!(!storage.can_open_writer(&writable, hello_uri.as_bytes(), 0xd118), "and still only over the file it names");
}

tagged_test!(a_read_only_directory_scope_refuses_every_opcode_that_can_change_the_volume, [Filesystem, Storage, VolumeLayout, VolumeScope], id = "kernel.volume_layout.a_read_only_directory_scope_refuses_every_opcode_that_can_change_the_volume", covers = ["liberfs", "storage"]);
// A READ-ONLY DIRECTORY CLIENT, AND THE COMPLETE SET IT REFUSES.
//
// WHY THIS EXISTS AND WHY IT IS NOT "THE SAME FILTER". The obvious way to build a read-only
// directory is to reuse the read-only FILE rule, and it does not work: that rule consults `writable`
// for file scopes only, and its denial list omits `mkdir` and `rmdir` - which the op table then
// admits for any path inside the scope. A "read-only" client built that way could create and remove
// directories under its grant. So the directory rule is an ALLOWLIST of four read operations, and
// this test is what says so: every opcode that can change the volume is attempted individually, and
// `mkdir` and `rmdir` are named because they are the two the other rule lets through - a test that
// tried "a write, a create and a delete" and stopped there would have passed over the actual hole.
//
// AND IT IS WATCHED TO FAIL: the same client minted `writable: true` accepts what the read-only one
// refuses, so the assertions below are measuring the flag rather than an operation nothing supports.
fn a_read_only_directory_scope_refuses_every_opcode_that_can_change_the_volume() {
	// The opcode numbers, from the same place the service reads them: one table, so a renumbering
	// moves both sides together.
	use storage_proto::generated::liber::storage::v1::volume;
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume_bytes, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let hello = test_factory_path("hello").expect("hello factory path");
	let directory = alloc::format!("vol://system/{}", hello.rsplit_once('/').map_or("", |(parent, _)| parent));
	let directory = if directory.ends_with("system/") { alloc::string::String::from("vol://system/wallpapers") } else { directory };
	let mut storage = StorageHarness::start_system(storage_elf, b"BLOCK", volume_bytes, SYSTEM_CAPACITY);

	// THE COMPLETE DENIAL SET, named rather than inherited: every opcode that can change the volume.
	let mutating: &[(u16, &str)] = &[
		(volume::OP_WRITE, "write"),
		(volume::OP_REMOVE, "remove"),
		(volume::OP_TRUNCATE, "truncate"),
		(volume::OP_TOUCH, "touch"),
		(volume::OP_WRITE_STREAM, "write-stream"),
		(volume::OP_OPEN_WRITER, "open-writer"),
		(volume::OP_MKDIR, "mkdir"),
		(volume::OP_RMDIR, "rmdir"),
		(volume::OP_RENAME, "rename"),
	];
	let target = alloc::format!("{directory}/liber-read-only-probe");
	let read_only = storage.open_directory_scope(directory.as_bytes(), false);
	for (index, (op, name)) in mutating.iter().enumerate() {
		assert!(!storage.attempt_op(&read_only, *op, target.as_bytes(), 0xd200 + index as u32), "a read-only directory scope must refuse {name}");
	}
	// AND AN OPCODE NOBODY HAS CLASSIFIED IS REFUSED TOO, which is the direction a default must fail
	// in: the rule admits four operations by name, so one added to `volume` later is refused until
	// somebody decides it is a read.
	assert!(!storage.attempt_op(&read_only, volume::OP_STAT, target.as_bytes(), 0xd220), "a read-only directory scope refuses what it has not admitted by name");
	// WHAT IT DOES ADMIT. A scope that refused everything would pass every assertion above and be
	// useless, which is the failure this line exists to catch.
	assert!(storage.attempt_op(&read_only, volume::OP_LIST, directory.as_bytes(), 0xd221), "a read-only directory scope lists its own directory");

	// WATCHED TO FAIL. The same grant, writable, accepts what the read-only one refused - so the
	// refusals above are the flag's doing and not an operation the service does not support.
	let writable = storage.open_directory_scope(directory.as_bytes(), true);
	assert!(storage.attempt_op(&writable, volume::OP_MKDIR, target.as_bytes(), 0xd230), "a writable directory scope creates a directory under its grant");
	assert!(storage.attempt_op(&writable, volume::OP_RMDIR, target.as_bytes(), 0xd231), "and removes it again");
}

tagged_test!(existing_system_volume_preserves_owned_state_across_a_restart, [Filesystem, Storage, VolumeLayout, VolumeScope], id = "kernel.volume_layout.existing_system_volume_preserves_owned_state_across_a_restart", covers = ["liberfs", "storage"]);
// This used to corrupt the factory archive between the two runs and assert that an existing
// volume mounted as-is rather than being reformatted from the changed seed. There is no seed any
// more - and the bytes it used to corrupt are the superblock now - so what remains
// testable, and still worth testing, is that an existing volume survives a restart with its
// owner state intact.
fn existing_system_volume_preserves_owned_state_across_a_restart() {
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let config_tree = test_runtime_path("config-tree").expect("config runtime path");
	let config_uri = alloc::format!("vol://system/{config_tree}");
	let hello = test_factory_path("hello").expect("hello factory path");
	let hello_uri = alloc::format!("vol://system/{hello}");
	let marker = b"preserved existing system volume state";
	let expected_hello = volume_file(volume, hello.as_bytes()).expect("hello in factory archive");
	let mut storage = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);

	assert!(storage.write(config_uri.as_bytes(), marker, 0xd200), "the fresh writable volume records owner state");
	assert_eq!(storage.open(config_uri.as_bytes(), 0xd201), Some(marker.to_vec()), "the owner state reads before restart");
	let mut storage = storage.restart(storage_elf);
	assert_eq!(storage.open(config_uri.as_bytes(), 0xd202), Some(marker.to_vec()), "an existing LiberFS mounts as-is rather than being reformatted");
	assert_eq!(storage.open(hello_uri.as_bytes(), 0xd203), Some(expected_hello), "the volume's own files remain available after the restart");
}

tagged_test!(the_reserved_device_policy_namespace_answers_only_its_owner, [Config, Process, ProcessService, Service, Storage, VolumeLayout], id = "kernel.volume_layout.the_reserved_device_policy_namespace_answers_only_its_owner", covers = ["services", "storage", "bin.config_service"]);
// AN ORDINARY `CAP_CONFIG` HOLDER CANNOT WRITE A DEVICE'S STORED POLICY OR A RESTART POLICY, ASKED OF THE LIVE SERVICE.
//
// The operator's `disable`, `enable` and `select` are stored in `device.policy.<bdf>`, and the
// supervisor grants `CAP_CONFIG` to several components - so the whole of that policy's integrity is
// one check inside ConfigService: authority over the reserved prefix comes from WHICH CONNECTION the
// request arrived on, and only the seeded `POLICYOWNER` pair carries it. `service.restart.` is a second
// such prefix with a pair of its own, `RESTARTOWNER`. Nothing exercised the first. The
// prefix rule was written twice in this file's history and was WRONG both times - `set` checked
// nothing at all while `remove` checked only the prefix and not the caller - and each was found by
// reading rather than by a failing test.
//
// So this asks the running service, over its own wire, on both connections: the same well-formed
// write, refused on one and accepted on the other, with the stored record read back to say which
// answer was the true one.
fn the_reserved_device_policy_namespace_answers_only_its_owner() {
	use object::channel::Message;
	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let mut storage = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);
	let process_client = start_process_service(&mut storage, &package);
	let (ordinary, owners, config_process) = start_config_service_with_owners(&mut storage, &process_client, 0xd350);

	// TWO WELL-FORMED RECORDS, in the shapes their owners actually store: `disabled` under a device's
	// bus address, and one parameter of the services' restart policy. Nothing about either is
	// malformed - the refusal has to come from the connection it arrives on, not from the request.
	for (at, key, value) in [(0, &b"device.policy.0000:00:04.0"[..], &b"disabled"[..]), (1, &b"service.restart.services"[..], &b"attempts=3"[..])] {
		let (owner, other) = (&owners[at], &owners[1 - at]);
		ordinary.send(Message::new(config_set(1, key, value), alloc::vec::Vec::new())).expect("ordinary set request");
		let denied = wait_message(&mut storage, &ordinary, "ConfigService did not answer the ordinary set");
		assert_eq!(le_u32(&denied.bytes, 0), 1);
		assert_eq!(denied.bytes.get(4), Some(&0), "an ordinary CAP_CONFIG connection may not write the reserved device-policy namespace");
		assert_eq!(denied.bytes.get(5), Some(&0), "and the refusal is Denied - a caller that cannot tell it from NotFound cannot report it");

		// AND NOTHING WAS WRITTEN. A refusal that reported `Denied` and stored the record anyway would
		// pass every assertion above.
		ordinary.send(Message::new(config_get(2, key), alloc::vec::Vec::new())).expect("read-back request");
		let absent = wait_message(&mut storage, &ordinary, "ConfigService did not answer the read-back");
		assert_eq!(le_u32(&absent.bytes, 0), 2);
		assert_eq!(absent.bytes.get(4), Some(&0), "the refused write left no record behind");

		// NOR DOES THE OTHER NAMESPACE'S OWNER write it: each is authority over its own prefix.
		other.send(Message::new(config_set(9, key, value), alloc::vec::Vec::new())).expect("other owner's set request");
		let foreign = wait_message(&mut storage, other, "ConfigService did not answer the other owner's set");
		assert_eq!((le_u32(&foreign.bytes, 0), foreign.bytes.get(4), foreign.bytes.get(5)), (9, Some(&0), Some(&0)), "one namespace's owner has no authority over the other");

		// THE OWNER'S CONNECTION WRITES THE SAME KEY. Same bytes, different channel, opposite answer -
		// which is what makes the refusal above a statement about authority rather than about the key.
		owner.send(Message::new(config_set(3, key, value), alloc::vec::Vec::new())).expect("owner set request");
		let stored = wait_message(&mut storage, owner, "ConfigService did not answer the owner set");
		assert_eq!(le_u32(&stored.bytes, 0), 3);
		assert_eq!(stored.bytes.get(4), Some(&1), "the policy owner's connection writes the reserved namespace");

		// AND AN ORDINARY READER MAY STILL READ IT. The namespace is reserved for WRITING: a component
		// that can see a device is disabled is not a component that can disable one.
		ordinary.send(Message::new(config_get(4, key), alloc::vec::Vec::new())).expect("ordinary read of a stored policy");
		let readable = wait_message(&mut storage, &ordinary, "ConfigService did not answer the ordinary read");
		assert_eq!(le_u32(&readable.bytes, 0), 4);
		assert_eq!(readable.bytes.get(4), Some(&1), "the reserved namespace is readable by an ordinary connection");
		let value_len = le_u16(&readable.bytes, 5) as usize;
		assert_eq!(&readable.bytes[7..7 + value_len], value, "and it holds exactly what the owner stored");

		// AN ORDINARY `enable` - which is a REMOVAL - IS REFUSED TOO, and the record survives it. This is
		// the half that was written first and checked only the prefix: any `CAP_CONFIG` holder could
		// erase a disable DeviceManager had stored, which is the same authority as setting one.
		ordinary.send(Message::new(config_remove(5, key), alloc::vec::Vec::new())).expect("ordinary remove request");
		let refused = wait_message(&mut storage, &ordinary, "ConfigService did not answer the ordinary remove");
		assert_eq!(le_u32(&refused.bytes, 0), 5);
		assert_eq!(refused.bytes.get(4), Some(&0), "an ordinary connection may not erase a stored device policy");
		ordinary.send(Message::new(config_get(6, key), alloc::vec::Vec::new())).expect("post-remove read-back");
		let survived = wait_message(&mut storage, &ordinary, "ConfigService did not answer the post-remove read");
		assert_eq!(survived.bytes.get(4), Some(&1), "the refused removal left the stored policy in place");

		// AND THE OWNER'S REMOVAL IS WHAT AN `enable` ACTUALLY IS: the record goes, so a device that was
		// never disabled and one that was enabled again are the same device.
		owner.send(Message::new(config_remove(7, key), alloc::vec::Vec::new())).expect("owner remove request");
		let removed = wait_message(&mut storage, owner, "ConfigService did not answer the owner remove");
		assert_eq!(removed.bytes.get(4), Some(&1), "the policy owner's connection removes the record");
		ordinary.send(Message::new(config_get(8, key), alloc::vec::Vec::new())).expect("final read-back");
		let gone = wait_message(&mut storage, &ordinary, "ConfigService did not answer the final read");
		assert_eq!(gone.bytes.get(4), Some(&0), "and the device is back to having no stored policy at all");
	}

	ordinary.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("ConfigService quit sentinel");
	wait_terminated(&mut storage, &config_process, "ConfigService did not exit");
}

tagged_test!(fresh_seeded_system_volume_runs_each_layout_class_and_reopens_owned_state, [Component, Config, Drivers, Filesystem, Process, ProcessService, Service, Storage, VolumeLayout, VolumeScope], id = "kernel.volume_layout.fresh_seeded_system_volume_runs_each_layout_class_and_reopens_owned_state", covers = ["liberfs", "services", "storage"]);
fn fresh_seeded_system_volume_runs_each_layout_class_and_reopens_owned_state() {
	use object::channel::{Channel, Message};
	use object::rights::Rights;

	const SYSTEM_CAPACITY: u64 = 64 * 1024 * 1024;
	let (volume, package) = scenario_packages().expect("scenario packages");
	let storage_elf = package.lookup(b"storage_service.lsexe").expect("storage service");
	let hello = test_factory_path("hello").expect("hello factory path");
	let motd = test_factory_path("motd").expect("motd factory path");
	let audio = test_factory_path("audio-demo").expect("audio factory path");
	let wallpaper = test_factory_path("wallpaper-logo").expect("wallpaper factory path");
	let component = test_factory_path("liber-component").expect("component factory path");
	let component_output = test_runtime_path("liber-component-output").expect("component output path");
	let config_tree = test_runtime_path("config-tree").expect("config runtime path");
	let journal_root = test_runtime_path("system-journal").expect("journal runtime path");
	let mut storage = StorageHarness::start_system(storage_elf, b"BLOCK", volume, SYSTEM_CAPACITY);

	for (name, path) in [("hello", hello), ("motd", motd), ("audio", audio), ("wallpaper", wallpaper)] {
		let uri = alloc::format!("vol://system/{path}");
		let expected = volume_file(volume, path.as_bytes()).expect("declared factory file in the archive");
		assert_eq!(storage.open(uri.as_bytes(), 0xd300 + name.len() as u32), Some(expected), "the fresh writable volume preserves the declared {name} factory file");
	}

	let driver = test_program_path("xhci").expect("xhci driver path");
	let driver_uri = alloc::format!("vol://system/{driver}");
	let driver_bytes = storage.open(driver_uri.as_bytes(), 0xd310).expect("the fresh volume stages xhci in drivers");
	assert!(bootproto::elf::Elf::parse(&driver_bytes).is_some(), "the staged driver remains a valid ELF; the paired boot-chain contract launches it on QEMU hardware");

	let process_client = start_process_service(&mut storage, &package);
	let (echo_boot, echo_process) = launch_volume_program(&mut storage, &process_client, "echo", 0xd320);
	let (echo_stdout, echo_stdout_child) = Channel::create();
	send_cap(&echo_boot, b"STDOUT", echo_stdout_child, Rights::ALL).expect("echo stdout bootstrap");
	echo_boot.send(Message::new(b"READY".to_vec(), alloc::vec::Vec::new())).expect("endpoint run terminator");
	echo_boot.send(Message::new(crate::tests::launch_context(b"fresh volume command", b""), alloc::vec::Vec::new())).expect("echo argument bootstrap");
	assert_eq!(&wait_message(&mut storage, &echo_stdout, "echo did not print its command result").bytes[..], b"fresh volume command", "a tool launches from bin through ProcessService");
	assert_eq!(&wait_message(&mut storage, &echo_stdout, "echo did not print its newline").bytes[..], b"\n");
	wait_terminated(&mut storage, &echo_process, "echo did not exit");

	let (config_client, config_process) = start_config_service(&mut storage, &process_client, 0xd330);
	let key = b"volume.layout.persist";
	let value = b"survives";
	let mut set = alloc::vec::Vec::new();
	set.extend_from_slice(&3u16.to_le_bytes());
	set.extend_from_slice(&1u32.to_le_bytes());
	set.extend_from_slice(&(key.len() as u16).to_le_bytes());
	set.extend_from_slice(key);
	set.extend_from_slice(&(value.len() as u16).to_le_bytes());
	set.extend_from_slice(value);
	config_client.send(Message::new(set, alloc::vec::Vec::new())).expect("ConfigService set request");
	let set_reply = wait_message(&mut storage, &config_client, "ConfigService did not acknowledge the set");
	assert_eq!(le_u32(&set_reply.bytes, 0), 1);
	assert_eq!(set_reply.bytes.get(4), Some(&1), "ConfigService persists through its directory scope");
	let config_uri = alloc::format!("vol://system/{config_tree}");
	assert!(storage.open(config_uri.as_bytes(), 0xd331).is_some(), "ConfigService writes its tree beside its libexec artifact");
	config_client.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("ConfigService quit sentinel");
	wait_terminated(&mut storage, &config_process, "the first ConfigService did not exit");

	let (config_client, config_process) = start_config_service(&mut storage, &process_client, 0xd332);
	let mut get = alloc::vec::Vec::new();
	get.extend_from_slice(&1u16.to_le_bytes());
	get.extend_from_slice(&2u32.to_le_bytes());
	get.extend_from_slice(&(key.len() as u16).to_le_bytes());
	get.extend_from_slice(key);
	config_client.send(Message::new(get, alloc::vec::Vec::new())).expect("ConfigService persisted get request");
	let get_reply = wait_message(&mut storage, &config_client, "the replacement ConfigService did not answer");
	assert_eq!(le_u32(&get_reply.bytes, 0), 2);
	assert_eq!(get_reply.bytes.get(4), Some(&1), "the replacement ConfigService found the persisted key");
	let value_len = le_u16(&get_reply.bytes, 5) as usize;
	assert_eq!(&get_reply.bytes[7..7 + value_len], value, "ConfigService reloads the exact persisted value");
	config_client.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("replacement ConfigService quit sentinel");
	wait_terminated(&mut storage, &config_process, "the replacement ConfigService did not exit");

	let (log_boot, log_client) = start_log_service(&mut storage, &package);
	let (component_boot, component_process) = launch_volume_program(&mut storage, &process_client, "component_host", 0xd340);
	send_cap(&component_boot, b"STORAGE", storage.connect(), Rights::ALL).expect("ComponentHost storage bootstrap");
	send_cap(&component_boot, b"LOG", log_client.clone(), Rights::ALL).expect("ComponentHost log bootstrap");
	let report = wait_message(&mut storage, &component_boot, "ComponentHost did not report its component result");
	// Through the SHARED parser. This read the report at fixed offsets and was left behind twice as
	// the report grew, most recently comparing four bytes of score against the file's contents.
	let report = crate::tests::parse_component_report(&report.bytes).expect("ComponentHost result is a well-formed report");
	assert!(report.logged, "the component reaches its LogService grant");
	assert_eq!(report.score, 17, "the staged component runs through ComponentHost");
	let expected_component_output: alloc::vec::Vec<u8> = volume_file(volume, hello.as_bytes()).expect("hello factory file").iter().map(|byte| byte.to_ascii_uppercase()).collect();
	assert_eq!(report.output, expected_component_output, "the component transforms its granted factory input");
	assert_eq!(report.readback, expected_component_output, "and the file on the volume holds what it wrote");
	wait_terminated(&mut storage, &component_process, "ComponentHost did not exit");
	let component_output_uri = alloc::format!("vol://system/{component_output}");
	assert_eq!(storage.open(component_output_uri.as_bytes(), 0xd341), Some(expected_component_output.clone()), "ComponentHost writes its runtime output beside the component payload");

	emit_persistent_log_entry(&mut storage, &log_client, 0xd350);
	let journal_uri = alloc::format!("vol://system/{journal_root}/boot-1");
	assert!(storage.open(journal_uri.as_bytes(), 0xd351).is_some(), "LogService writes the system journal below log");
	let component_directory = component.rsplit_once('/').expect("component path has an owner directory").0;
	let component_scope = storage.open_directory(alloc::format!("vol://system/{component_directory}").as_bytes());
	assert_eq!(storage.open_from(&component_scope, component_output_uri.as_bytes(), 0xd352), Some(expected_component_output), "a component-owned scope opens its own runtime output");
	assert!(storage.open_from(&component_scope, config_uri.as_bytes(), 0xd353).is_none(), "a component-owned scope cannot open ConfigService state");
	assert!(storage.open_from(&component_scope, journal_uri.as_bytes(), 0xd354).is_none(), "a component-owned scope cannot open the system journal");

	log_client.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("first LogService quit sentinel");
	for _ in 0..100_000 {
		storage.pump();
		if log_client.is_peer_closed() {
			break;
		}
	}
	assert!(log_client.is_peer_closed(), "the first LogService exits before its replacement starts");
	let (_log_boot, replacement_log_client) = start_log_service(&mut storage, &package);
	let reply = query_previous_log_boot(&mut storage, &replacement_log_client, 0xd355, 1);
	assert_eq!(le_u32(&reply.bytes, 0), 0xd355, "previous-boot journal query echoes its correlation id");
	assert_eq!(reply.bytes.get(4), Some(&1), "the replacement LogService reopens boot 1");
	assert!(le_u16(&reply.bytes, 5) >= 1, "the reopened journal has at least the flushed error entry");
	assert!(reply.bytes.windows(b"volume-layout".len()).any(|window| window == b"volume-layout"), "the reopened journal preserves the structured error entry");

	replacement_log_client.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("replacement LogService quit sentinel");
	process_client.send(Message::new(alloc::vec::Vec::new(), alloc::vec::Vec::new())).expect("ProcessService quit sentinel");
	let _ = log_boot;
}
