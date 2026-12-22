// WHAT EACH ROLE OF A SERVICE'S PLAN CARRIES, for every service and every start of it.
//
// ONE FUNCTION FOR THE FIRST START, A RETRY AND A REPLACEMENT, so an instance is handed the same things whichever it is.
// There were four hand-written bootstraps once, and each replacement left out something its first start was given:
// ConfigService's owner connection, the graph's display counters.
//
// Most of it the manifest says: a serve root is a fresh pair whose near end is kept, a `client` a narrowed copy of the end
// kept from the provider's root, a `factory` a connection minted from it. The rest are the facts a manifest row has no
// words for, and each branch below is one of them - which of this program's handles a device or a privilege role means,
// the directory a volume client is confined to, a connection made once and handed out again.
//
// NOTHING HERE WAITS AND NOTHING IS SENT. A role comes to messages that can go now, to requests whose answers it needs
// first, or to the reason it cannot be filled; `start` does the sending.

use super::*;
use proto::system::{Error, ProviderKind, network, provider_catalogue_admin, tpm_admin, volume, volume_admin};
use service_logic::start_failure::{StartFailure, class_of};

// WHERE THE BOND STORE'S STATE LIVES. Named here rather than in the service because the supervisor
// is what makes the directory and what scopes the client to it; the service is handed a client it
// cannot widen and a path inside it.
const BOND_STATE_PARENT: &str = "vol://system/state";
const BOND_STATE_DIRECTORY: &str = "vol://system/state/bluetooth-bonds";
// ADMINSERVICE'S DECISION JOURNAL, directly under the system volume's root.
const ADMIN_JOURNAL_DIRECTORY: &str = "vol://system/admin-audit";
// CONFIGSERVICE'S OWN DIRECTORY, where the configuration tree is. It writes through a client scoped to it, and
// DeviceManager reads the stored device policy through a read-only one.
pub(super) const CONFIG_DIRECTORY: &str = "vol://system/libexec/config_service";

// What a client of another service may do with its channel: talk on it, and pass it on once - a capability that cannot be
// transferred cannot be delivered.
pub(super) const CLIENT_RIGHTS: u32 = RIGHT_SEND | RIGHT_RECEIVE | RIGHT_WAIT | RIGHT_TRANSFER;
// What a privileged capability is copied with: the holder may duplicate it for whoever it launches.
const PRIVILEGE_RIGHTS: u32 = RIGHT_TRANSFER | RIGHT_DUPLICATE;

// One message to a service that is starting. What it carries is closed with it if it never leaves.
pub(super) struct Message {
	pub bytes: Vec<u8>,
	pub handle: u64,
}

impl Message {
	pub fn new(bytes: &[u8], handle: u64) -> Message {
		Message { bytes: bytes.to_vec(), handle }
	}
}

// Whose answer a request brings, and so how it is read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reads {
	// The reserved CONNECT's: a channel, or nothing where the mint failed.
	Connection,
	// `volume-admin.open-directory`'s.
	Directory,
	// `provider-catalogue-admin.open-consumer`'s.
	Consumer,
	// `network.open`'s.
	Network,
	// VT 1's session, minted once for the life of the system.
	Session,
	// A directory made, or there already: either way the next request says whether it can be used.
	Made,
	// A private connection to TpmService's minting root, on which the grant is then asked for.
	SealRoot,
	// The grant.
	Seal,
}

// One request whose answer a role needs.
pub(super) struct Ask {
	pub on: u64,
	pub bytes: Vec<u8>,
	pub handles: Vec<u64>,
	pub reads: Reads,
	// The message the answer goes into, and the rights it goes with - none where it goes as it was minted.
	pub tag: &'static [u8],
	pub rights: Option<u32>,
	// Whether the tag goes carrying nothing where the answer is no channel.
	pub optional: bool,
}

pub(super) enum Fill {
	Send(Vec<Message>),
	Ask(Vec<Ask>),
	Fails(StartFailure),
}

// The near end of a channel made for a role, kept only once the start has succeeded.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Near {
	Door(Door),
	// The registry channel's far end, which the development agent is given.
	Registry,
}

// What a role made beside its messages.
pub(super) struct Made {
	// The near end of the serve root in this slot.
	pub root: u64,
	pub near: Option<(Near, u64)>,
}

fn nothing(tag: &[u8]) -> Fill {
	Fill::Send(alloc::vec![Message::new(tag, 0)])
}

fn one(tag: &[u8], handle: u64) -> Fill {
	Fill::Send(alloc::vec![Message::new(tag, handle)])
}

fn no_room(tag: &[u8]) -> Fill {
	Fill::Fails(StartFailure::transient(alloc::format!("{}: the kernel had no room for its channel", text(tag))))
}

pub(super) fn text(bytes: &[u8]) -> &str {
	core::str::from_utf8(bytes).unwrap_or("?")
}

// `handle`'s copy under `tag`, or what a failed copy means: this program still holds the original, and the next try may
// find room.
fn copied(tag: &[u8], handle: u64, rights: u32) -> Fill {
	match io::copy_of(handle, rights) {
		Some(copy) => one(tag, copy),
		None => no_room(tag),
	}
}

// A PRIVILEGE IS THE KERNEL'S, HANDED ON. Duplicated rather than transferred, because this supervisor keeps its own copy
// for whoever needs one next - a replacement among them. AND THE TAG TRAVELS EVEN WHEN THE PRIVILEGE DOES NOT: the
// bootstrap is read positionally, and a message nobody sends is one its reader waits for.
fn privilege(tag: &[u8], held: u64) -> Fill {
	if held == 0 { nothing(tag) } else { copied(tag, held, PRIVILEGE_RIGHTS) }
}

// A connection this program serves itself.
fn served(tag: &[u8], minted: Option<u64>) -> Fill {
	match minted.and_then(|connection| io::narrowed(connection, CLIENT_RIGHTS)) {
		Some(connection) => one(tag, connection),
		None => no_room(tag),
	}
}

fn connect(tag: &'static [u8], on: u64, rights: Option<u32>, optional: bool) -> Fill {
	if on == 0 {
		return if optional { nothing(tag) } else { Fill::Fails(StartFailure::permanent(alloc::format!("{}: there is no provider to connect to", text(tag)))) };
	}
	let (bytes, handles) = io::connect_request();
	Fill::Ask(alloc::vec![Ask { on, bytes, handles, reads: Reads::Connection, tag, rights, optional }])
}

pub(super) fn open_directory(on: u64, path: &str, writable: bool, tag: &'static [u8], rights: Option<u32>) -> Ask {
	let (bytes, handles) = io::request_of(|script| volume_admin::Client::new(script).open_directory(path, &writable));
	Ask { on, bytes, handles, reads: Reads::Directory, tag, rights, optional: false }
}

fn make_directory(on: u64, path: &str, tag: &'static [u8]) -> Ask {
	let (bytes, handles) = io::request_of(|script| volume::Client::new(script).mkdir(path));
	Ask { on, bytes, handles, reads: Reads::Made, tag, rights: None, optional: true }
}

// A KIND-SCOPED CONNECTION IS ASKED FOR BY NAME, and the reserved CONNECT opcode cannot carry the subset: it takes no
// arguments, which is why every catalogue connection used to reach every kind. A role that names kinds is minted through
// the provider's ADMIN root instead, which has an operation that takes them - ON THE ROOT ITSELF, since this program is
// its one client and the generated dispatcher answers nothing at all to an opcode its interface does not have.
//
// THE WIRE NUMBERS COME FROM THE MANIFEST AND ARE TURNED BACK INTO THE PROTOCOL'S OWN ENUM HERE: the generated encoder is
// what decides how a kind travels. A number the enum does not have is dropped, and the catalogue refuses an empty set.
fn open_consumer(on: u64, kinds: &[u16], tag: &'static [u8], rights: Option<u32>, optional: bool) -> Fill {
	if on == 0 {
		return connect(tag, 0, rights, optional);
	}
	let named: Vec<ProviderKind> = kinds.iter().filter_map(|wire| u8::try_from(*wire).ok()).filter_map(|wire| ProviderKind::decode(&[wire])).collect();
	let (bytes, handles) = io::request_of(|script| provider_catalogue_admin::Client::new(script).open_consumer(&named));
	Fill::Ask(alloc::vec![Ask { on, bytes, handles, reads: Reads::Consumer, tag, rights, optional }])
}

// The connection an answer brought, or why there is none.
pub(super) fn connection_of(reads: Reads, bytes: Vec<u8>, handles: Vec<u64>) -> Result<u64, StartFailure> {
	let typed = |answer: Option<Result<u64, Error>>| match answer {
		Some(Ok(connection)) if connection != 0 => Ok(connection),
		Some(Err(error)) => Err(StartFailure { class: class_of(error), why: alloc::format!("it was refused: {error:?}") }),
		_ => Err(StartFailure::transient("its answer does not read")),
	};
	match reads {
		Reads::Connection | Reads::Session | Reads::SealRoot => io::connection_in(handles).ok_or_else(|| StartFailure::transient("no connection was minted")),
		Reads::Directory => typed(io::answer_of(bytes, handles, |script| volume_admin::Client::new(script).open_directory("", &false))),
		Reads::Consumer => typed(io::answer_of(bytes, handles, |script| provider_catalogue_admin::Client::new(script).open_consumer(&Vec::new()))),
		Reads::Network => typed(io::answer_of(bytes, handles, |script| network::Client::new(script).open())),
		Reads::Seal => typed(io::answer_of(bytes, handles, |script| tpm_admin::Client::new(script).mint(&TpmGrant::TpmSeal, "", &0))),
		Reads::Made => {
			io::close_all(&handles);
			Ok(0)
		}
	}
}

// THE HIBERNATION IMAGE COMPONENT'S SEAL GRANT, asked on the connection just minted: for its component name - the one name
// its key is sealed and unsealed under - and tied to this start's task, as PermissionManager's grants are.
pub(super) fn seal_grant(on: u64, task: u64, tag: &'static [u8]) -> Option<Ask> {
	let owner = io::copy_of(task, RIGHT_WAIT | RIGHT_TRANSFER)?;
	let (bytes, handles) = io::request_of(|script| tpm_admin::Client::new(script).mint(&TpmGrant::TpmSeal, "hibernation_service", &owner));
	Some(Ask { on, bytes, handles, reads: Reads::Seal, tag, rights: Some(CLIENT_RIGHTS), optional: true })
}

impl Supervisor {
	// WHAT `idx`'S ROLE NUMBER `slot` CARRIES AT THIS START. `task` is the started process.
	pub(super) fn fill(&mut self, idx: usize, slot: usize, task: u64, made: &mut Made) -> Fill {
		let role: &'static Role = &ROLES[idx][slot];
		if let Some(fill) = self.fill_named(idx, role, task, made) {
			return fill;
		}
		match role.kind {
			RoleKind::ServeRoot => {
				let Some((server, client)) = channel() else { return no_room(role.tag) };
				// NARROWED TO WHAT SERVING NEEDS. A fresh end carries every right, and MANAGE, DUPLICATE and REVOKE
				// over one's own service channel are authority nobody asked for. AND THE RIGHT TO PASS IT ON
				// WHERE THE ROLE SAYS SO: ConsoleService spawns every shell there is and hands each this channel.
				let rights: u32 = if role.handed_on { CLIENT_RIGHTS | RIGHT_DUPLICATE } else { CLIENT_RIGHTS };
				match io::narrowed(server, rights) {
					Some(server) => {
						made.root = client;
						one(role.tag, server)
					}
					None => {
						close(client);
						no_room(role.tag)
					}
				}
			}
			RoleKind::Client => {
				let root: u64 = self.kept.end_of(role.provider, role.source);
				if root == 0 {
					// An absent provider is not a failure when the role is optional: a boot
					// with no second disk still sends the tag, carrying nothing.
					return connect(role.tag, 0, None, !role.required);
				}
				let rights: u32 = if role.handed_on { CLIENT_RIGHTS | RIGHT_DUPLICATE } else { CLIENT_RIGHTS };
				let Some(copy) = io::copy_of(root, rights) else { return no_room(role.tag) };
				// EXCLUSIVE MEANS THE END ITSELF, NOT A COPY OF IT. A duplicate leaves this supervisor holding
				// the other for the life of the system, and a channel whose peer is still open never reports it
				// closed: ConsoleService reloads the shell on a VT when that VT's channel closes, and would wait
				// for a peer this process still held. AFTER THE COPY EXISTS, so a copy that failed gives nothing
				// up.
				if role.exclusive {
					close(self.kept.take_end_of(role.provider, role.source));
				}
				one(role.tag, copy)
			}
			RoleKind::Factory => {
				let root: u64 = self.kept.end_of(role.provider, role.source);
				if role.kinds.is_empty() { connect(role.tag, root, Some(CLIENT_RIGHTS), !role.required) } else { open_consumer(root, role.kinds, role.tag, Some(CLIENT_RIGHTS), !role.required) }
			}
			// A MESSAGE OF BYTES IS ALWAYS SENT, with or without content. `READY` ends the sequence, and a receiver
			// that never sees it waits for a send nobody will make.
			RoleKind::Payload => nothing(role.tag),
			// A driver's handle or a privileged capability comes from outside the service graph, and one this
			// program knew of was filled above. For an optional role that is the ordinary shape of a smaller boot.
			_ => connect(role.tag, 0, None, !role.required),
		}
	}

	// THE ROLES THE MANIFEST CANNOT SAY ENOUGH ABOUT, by service. `None` for every other, which is filled as its row
	// says.
	fn fill_named(&mut self, idx: usize, role: &'static Role, task: u64, made: &mut Made) -> Option<Fill> {
		let tag: &'static [u8] = role.tag;
		// THE INIT PACKAGE, under the rights a launcher needs: read it, map it, pass it on. The message carries its
		// length behind the tag because a memory object does not say how much of itself is the archive.
		if tag == b"PACKAGE" {
			let Some(copy) = io::copy_of(self.boot.package_handle, RIGHT_READ | RIGHT_MAP | RIGHT_TRANSFER) else { return Some(no_room(tag)) };
			let mut message: Vec<u8> = tag.to_vec();
			message.extend_from_slice(&(self.boot.package_length as u64).to_le_bytes());
			return Some(one(&message, copy));
		}
		// WHAT ONLY THIS PROGRAM SERVES: the sleep, the orderly power-off and - through the connection held of
		// SystemManager's - the forced one. A fresh client each at every start, so a replaced policy still suspends on a
		// closed lid and still powers the machine off at `_CRT`.
		if matches!(MANIFEST[idx].name, b"power_service" | b"processor_power_service") {
			match tag {
				b"SLEEP" => return Some(served(tag, sleep::mint())),
				b"SHUTDOWN" => return Some(served(tag, shutdown::mint())),
				b"SYSPOWER" => return Some(connect(tag, self.boot.power, Some(CLIENT_RIGHTS), false)),
				_ => {}
			}
		}
		Some(match (MANIFEST[idx].name, tag) {
			(b"acpi_service", b"FIRMWARE") => privilege(tag, self.boot.firmware),
			(b"processor_power_service", b"PROCPOWER") => privilege(tag, self.boot.processor_power),
			(b"audio_service", b"LATENCY") => privilege(tag, self.boot.idle_latency),
			(b"hibernation_service", b"HIBERNATE") => privilege(tag, self.boot.hibernation),
			(b"display_service", b"DISPLAYCTL") => privilege(tag, self.boot.display),
			(b"console_service", b"CONSOLESINK") => privilege(tag, self.boot.console_sink),
			// INPUTSERVICE FEEDS THE CONSOLE for the Bluetooth keyboards, under a copy of the privilege the keyboard
			// drivers feed it under.
			(b"input_service" | b"device_manager", b"CONSOLE") => privilege(tag, self.boot.console_input),
			(b"device_manager", b"DEVPRIV") => privilege(tag, self.boot.devices),
			(b"device_manager", b"CLOCKSRC") => privilege(tag, self.boot.clock_source),
			// THE BMC SERVICE'S STATUS CHANNEL: the `supervisor` interface's `status`.
			(b"bmc_service", ROLE_STATUS) => return Some(self.door(tag, CLIENT_RIGHTS, Door::Status, made)),
			(b"watchdog_service", ROLE_LIVENESS) => return Some(self.door(tag, CLIENT_RIGHTS, Door::Liveness, made)),
			// ITS POLICY'S DEFAULTS FOLLOW THE BOOT MODE, and a payload the plan fills arrives as its bare tag.
			(b"watchdog_service", ROLE_MODE) => {
				let mut message: Vec<u8> = tag.to_vec();
				message.extend_from_slice(boot_mode(self.boot.selftest));
				one(&message, 0)
			}
			(b"hibernation_service", b"RESTORE") => served(tag, restore::mint()),
			(b"hibernation_service", b"TPMSEAL") => {
				let root = self.kept.end_of(b"tpm_service", b"ADMIN");
				if root == 0 || task == 0 {
					return Some(nothing(tag));
				}
				let (bytes, handles) = io::connect_request();
				Fill::Ask(alloc::vec![Ask { on: root, bytes, handles, reads: Reads::SealRoot, tag, rights: None, optional: true }])
			}
			// VT 1'S SESSION IS MINTED ONCE and reused for the life of the system, so its working directory survives a
			// logout and a reload; a fresh connection per shell would lose it silently.
			(b"shell", CAP_SESSION) => self.session(tag, false),
			// A MEMORY VOLUME IS ASKED FOR ITS SIZE, and a size is content rather than shape: a number in the manifest
			// would be a policy declared in the one file that is meant to describe wiring.
			(b"ram_storage", b"RAMVOL") => one(&memory_volume_request(b"RAMVOL", RAM_VOLUME_BYTES), 0),
			(b"tmp_storage", b"TMPVOL") => one(&memory_volume_request(b"TMPVOL", TMP_VOLUME_BYTES), 0),
			// A BLOCK SERVICE COMES FROM A DRIVER, not from the service graph: each media volume is handed the disk
			// phase two left it, once.
			(b"media_storage", b"FATBLOCK") => one(tag, core::mem::take(&mut self.media.fat)),
			(b"iso_storage", b"ISOBLOCK") => one(tag, core::mem::take(&mut self.media.iso)),
			(b"udf_storage", b"UDFBLOCK") => one(tag, core::mem::take(&mut self.media.udf)),
			(b"storage_service", b"BLOCK") => return Some(self.system_disk(tag)),
			// THE RAW EVENT CHANNELS COME FROM DRIVERS, routed up by DeviceManager, and are handed on exactly once. A
			// zero handle is an absent source, and InputService serves an empty stream rather than refusing to start.
			(b"input_service", b"KEYS") => one(tag, core::mem::take(&mut self.keys)),
			(b"input_service", b"TRUSTEDKEYS") => one(tag, core::mem::take(&mut self.trusted_keys)),
			// The pointer-forward end InputService was given the other half of.
			(b"console_service", CAP_POINTER) => one(tag, self.kept.take_end_of(b"input_service", b"FORWARD")),
			// THREE CLIENTS OF ONE DIRECTORY EACH, minted afresh from the private one this program keeps per directory -
			// see `Scopes`. Never from the endpoint the directories are opened on: that one's holder can open any.
			(b"config_service", CAP_STORAGE) => self.confined(tag, Scope::Config),
			(b"admin_service", b"JOURNAL") => self.in_directory(tag, Scope::AdminJournal),
			(b"bluetooth_bond_store", CAP_STORAGE) => self.in_directory(tag, Scope::Bonds),
			// THE FONT CATALOGUE GETS A READ-ONLY CLIENT OF ONE DIRECTORY. A CATALOGUE THAT CANNOT READ A FACE would
			// answer "nothing installed" to every client, which is a truthful sentence about a broken boot: a mint that
			// fails is a start that failed.
			(b"font_catalogue", b"FONTDIR") => Fill::Ask(alloc::vec![open_directory(self.kept.end_of(b"storage_service", b"ADMIN"), service_logic::font_record::FONT_DIRECTORY, false, tag, Some(CLIENT_RIGHTS))]),
			// DEVICEMANAGER CARRIES THE POWER PATH TO THE KEYBOARD DRIVERS, because the Power key must keep working when
			// this supervisor does not. What travels is a SystemPower connection, not the root Domain that used to.
			(b"device_manager", b"SYSPOWER") => connect(tag, self.boot.power, None, false),
			// THE SLEEP BUTTONS' DOOR: DeviceManager asks on it for the fixed sleep button and mints one from it for each
			// control-method sleep button's driver.
			(b"device_manager", b"SLEEP") => match sleep::mint() {
				Some(minted) => one(tag, minted),
				None => no_room(tag),
			},
			// AND THE BUTTONS' CONNECTIONS, MINTED AHEAD into a channel of their own - see the manifest's row.
			(b"device_manager", b"SLEEPPOOL") => {
				let Some((near, far)) = channel() else { return Some(no_room(tag)) };
				for _ in 0..sleep::BUTTON_POOL {
					let Some(minted) = sleep::mint() else { break };
					if !try_send(near, &[], minted) {
						close(minted);
						break;
					}
				}
				close(near);
				one(tag, far)
			}
			// THE BOOT WINDOW, AND THE DEADLINE WHILE THE BOOT LASTS. Every manager started during bring-up competes with
			// the boot, a second attempt no less than the first, and none of them moves its end. One started afterwards
			// reads a zero deadline and bounds itself by the LENGTH alone, measured from its own now: a deadline in the
			// past handed to a recovery is a budget spent before the work was asked for.
			(b"device_manager", b"BOOTWIN") => {
				let mut message: Vec<u8> = tag.to_vec();
				message.extend_from_slice(&self.boot_deadline().to_le_bytes());
				message.extend_from_slice(&BOOT_WINDOW.load(Ordering::Relaxed).to_le_bytes());
				one(&message, 0)
			}
			// PROCESSSERVICE HOLDS AN END NOBODY IS ON YET. The development agent is started later, by DeviceManager, and
			// takes the far end then.
			(b"process_service", b"REGISTRY") => {
				let Some((far, near)) = channel() else { return Some(no_room(tag)) };
				made.near = Some((Near::Registry, far));
				one(tag, near)
			}
			(b"system_graph_service", _) => return self.fill_graph(role, made),
			(b"permission_manager", _) => return self.fill_permissions(role, made),
			_ => return None,
		})
	}

	// A channel this program answers on: the near end is a door of the standing loop once the start has succeeded.
	fn door(&mut self, tag: &[u8], rights: u32, door: Door, made: &mut Made) -> Fill {
		let Some((near, far)) = channel() else { return no_room(tag) };
		match io::narrowed(far, rights) {
			Some(far) => {
				made.near = Some((Near::Door(door), near));
				one(tag, far)
			}
			None => {
				close(near);
				no_room(tag)
			}
		}
	}

	fn session(&mut self, tag: &'static [u8], optional: bool) -> Fill {
		if self.session == 0 {
			let on = self.kept.end_of(b"session_service", CAP_SERVE);
			if on == 0 {
				return connect(tag, 0, None, optional);
			}
			let (bytes, handles) = io::connect_request();
			return Fill::Ask(alloc::vec![Ask { on, bytes, handles, reads: Reads::Session, tag, rights: Some(CLIENT_RIGHTS), optional }]);
		}
		match copied(tag, self.session, CLIENT_RIGHTS) {
			Fill::Fails(_) if optional => nothing(tag),
			fill => fill,
		}
	}

	// THE DISK OR THE IMAGE, IN THE SAME POSITION. A live system serves its volume from a filesystem image copied into
	// memory and an installed one from the disk, and the two arrive under different tags in the one place the plan has
	// for them: an extra message instead would shift every read after it.
	//
	// WHAT THE LOADER CHOSE AND HOW MANY PROBE CONNECTIONS FOLLOW TRAVEL IN THE MESSAGE, for the same reason, and the
	// instance reads exactly that many. A count rather than a sentinel after the last one: a reader looking for a
	// terminator consumes whatever comes next. Where the image is served there is nothing to choose - it is the one the
	// loader verified.
	fn system_disk(&mut self, tag: &[u8]) -> Fill {
		let probes: Vec<u64> = core::mem::take(&mut self.probes);
		let mut message: Vec<u8>;
		let disk: u64;
		if self.boot.in_memory {
			message = b"LIVEVOL".to_vec();
			disk = core::mem::take(&mut self.boot.live_volume);
		} else {
			message = tag.to_vec();
			for word in self.boot.root {
				message.extend_from_slice(&word.to_le_bytes());
			}
			disk = 0;
		}
		message.extend_from_slice(&(probes.len() as u32).to_le_bytes());
		let mut messages: Vec<Message> = alloc::vec![Message { bytes: message, handle: disk }];
		messages.extend(probes.into_iter().map(|probe| Message::new(b"PROBE", probe)));
		Fill::Send(messages)
	}

	// A connection minted from the client kept of one directory. NOTHING WIDER IN ITS PLACE where there is none.
	fn confined(&self, tag: &'static [u8], scope: Scope) -> Fill {
		match self.scopes.of(scope) {
			0 => Fill::Fails(StartFailure::permanent(alloc::format!("{}: no client of {} could be opened", text(tag), scope.path()))),
			on => connect(tag, on, Some(CLIENT_RIGHTS), false),
		}
	}

	// A client confined to a directory that is made first: a scoped client can create inside its scope and cannot create
	// the scope. `mkdir` on one that is there is what every boot after the first does, and its refusal says nothing.
	fn in_directory(&mut self, tag: &'static [u8], scope: Scope) -> Fill {
		let volume = self.kept.end_of(b"storage_service", CAP_SERVE);
		let confined = self.confined(tag, scope);
		let Fill::Ask(connection) = confined else { return confined };
		let mut asks: Vec<Ask> = Vec::new();
		if volume != 0 {
			// TOP-DOWN: `vol://system/state` is a new place on the volume, and nothing else keeps state there.
			if scope == Scope::Bonds {
				asks.push(make_directory(volume, BOND_STATE_PARENT, tag));
			}
			asks.push(make_directory(volume, scope.path(), tag));
		}
		asks.extend(connection);
		Fill::Ask(asks)
	}

	// THE GRAPH'S ROLES: one `NODE` message per running component - its name, its declared edges and a read-only copy of its
	// Process, the source of its live counters - and connections of its own to what it reads. The shell and the graph
	// itself are no nodes of it.
	fn fill_graph(&mut self, role: &'static Role, made: &mut Made) -> Option<Fill> {
		let tag: &'static [u8] = role.tag;
		Some(match tag {
			b"NODE" => {
				let mut messages: Vec<Message> = Vec::new();
				for idx in 0..N {
					let name: &[u8] = MANIFEST[idx].name;
					let row = &self.set.rows[idx];
					if row.state != State::Ready || row.task == 0 || name == b"shell" || name == b"system_graph_service" {
						continue;
					}
					let Some(copy) = io::copy_of(row.task, RIGHT_READ | RIGHT_TRANSFER) else {
						messages.iter().for_each(|message| close(message.handle));
						return Some(no_room(tag));
					};
					let mut payload: Vec<u8> = tag.to_vec();
					payload.extend_from_slice(name);
					payload.push(b'\n');
					payload.extend_from_slice(&MANIFEST[idx].deps.join(&b','));
					messages.push(Message { bytes: payload, handle: copy });
				}
				Fill::Send(messages)
			}
			CAP_DEVICE => connect(tag, self.kept.end_of(b"device_service", CAP_SERVE), None, false),
			b"BINDINGS" => connect(tag, self.kept.end_of(b"device_manager", CAP_SERVE), None, true),
			CAP_SUPERVISOR => {
				let Some((near, far)) = channel() else { return Some(no_room(tag)) };
				made.near = Some((Near::Door(Door::Status), near));
				one(tag, far)
			}
			// THE OBSERVATION ROOTS, which can answer what is held and played and can change nothing.
			CAP_DISPLAY => connect(tag, self.kept.end_of(b"display_service", b"STATS"), None, true),
			CAP_AUDIO => connect(tag, self.kept.end_of(b"audio_service", b"STATS"), None, true),
			_ => return None,
		})
	}

	// PERMISSIONMANAGER'S, which holds authority to hand ON: its clients arrive as they were minted, so it can duplicate and
	// attenuate them for what it sandboxes, and the operator's roots go over whole.
	fn fill_permissions(&mut self, role: &'static Role, made: &mut Made) -> Option<Fill> {
		let tag: &'static [u8] = role.tag;
		let serve = |service: &[u8]| self.kept.end_of(service, CAP_SERVE);
		Some(match tag {
			// THE ADMIN ENDPOINT, DUPLICATED AND NEVER GRANTED ONWARD: PermissionManager mints directory-confined clients from
			// it for `app-assets`. AFTER THIS IT IS THE ONLY ONE WHO ASKS ON IT: an answer there does not say whose request it
			// is, and one of this program's taken by the other side would confine an application to the wrong directory.
			CAP_STORAGE_ADMIN => copied(tag, self.kept.end_of(b"storage_service", b"ADMIN"), CLIENT_RIGHTS),
			CAP_STORAGE => connect(tag, serve(b"storage_service"), None, false),
			CAP_LOG => copied(tag, serve(b"log_service"), CLIENT_RIGHTS | RIGHT_DUPLICATE),
			// A connection the manager holds and withholds from the sandboxed probe: the policy declines to pass on a
			// capability it possesses.
			CAP_NETWORK => {
				let on = serve(b"network_service");
				if on == 0 {
					return Some(connect(tag, 0, None, false));
				}
				let (bytes, handles) = io::request_of(|script| network::Client::new(script).open());
				Fill::Ask(alloc::vec![Ask { on, bytes, handles, reads: Reads::Network, tag, rights: None, optional: false }])
			}
			CAP_TIME => connect(tag, serve(b"time_service"), None, false),
			// VT 1's SESSION, the one the shell holds, so `kill 2` names the job `jobs` printed. OPTIONAL: one governed command
			// needs it, and a capability the manager can live without must not be able to stop it starting.
			CAP_SESSION => return Some(self.session(tag, true)),
			CAP_CONFIG => connect(tag, serve(b"config_service"), None, false),
			CAP_DEVICE => connect(tag, serve(b"device_service"), None, false),
			// AND THE OPERATOR'S WRITE, held apart from that read: the only path to the four verbs. DeviceManager serves them on
			// one endpoint and this program holds its far end solely to hand it on here.
			CAP_DEVPOLICY => connect(tag, self.policy_admin, None, true),
			CAP_FONT => connect(tag, serve(b"font_catalogue"), None, true),
			// THE CATALOGUE'S ADMIN ROOT ITSELF, TAKEN WHERE IT IS HANDED OVER AND NOWHERE BEFORE. The catalogue tells an
			// operator's request from an ordinary one by the channel it arrives on, so there is one end and one holder - and a
			// start of anything else that emptied this slot would leave `lsfont --rescan` refused for the whole boot.
			CAP_FONTADMIN => one(tag, self.kept.take_end_of(b"font_catalogue", CAP_ADMIN)),
			CAP_AUDIO => connect(tag, serve(b"audio_service"), None, false),
			CAP_DISPLAY_ADMIN => one(tag, self.kept.take_end_of(b"display_service", CAP_ADMIN)),
			CAP_INPUT_ADMIN => one(tag, self.kept.take_end_of(b"input_service", CAP_ADMIN)),
			CAP_AUDIO_ADMIN => one(tag, self.kept.take_end_of(b"audio_service", CAP_ADMIN)),
			CAP_RESOURCE => connect(tag, serve(b"resource_manager"), None, false),
			// A connection for `ps`, separate from the launch mechanism below, so a granted tool's queries never interleave with
			// the manager's loads.
			CAP_PROCESS_GRANT | CAP_PROCESS => connect(tag, serve(b"process_service"), None, false),
			CAP_SUPERVISOR => return Some(self.door(tag, RIGHTS_ALL, Door::Admin, made)),
			// A volume whose disk is absent has no root and is handed over as nothing, which `lsvol` shows as zero files.
			CAP_STORAGE_MEDIA => connect(tag, serve(b"media_storage"), None, true),
			CAP_STORAGE_ISO => connect(tag, serve(b"iso_storage"), None, true),
			CAP_STORAGE_UDF => connect(tag, serve(b"udf_storage"), None, true),
			CAP_STORAGE_USB => connect(tag, serve(b"usb_storage"), None, true),
			CAP_STORAGE_RAM => connect(tag, serve(b"ram_storage"), None, true),
			CAP_STORAGE_TMP => connect(tag, serve(b"tmp_storage"), None, true),
			// AND THE HOST SHARE'S INSTANCE, which is not in that bundle: the manager mints from it for the host-share capability
			// alone.
			b"STORAGE_HOST" => connect(tag, serve(b"host_storage"), None, true),
			CAP_SERVICES => return Some(self.door(tag, RIGHTS_ALL, Door::Status, made)),
			// THE USB BUS'S QUERY CHANNEL for `lsusb` - AND IN A DEVELOPMENT BUILD A FIXTURE'S CONTROL ENDPOINT, for the probe a
			// gate drives. Spelled here and not in the row, because the row is the configuration that ships.
			b"CATALOGUE" => {
				#[cfg(not(feature = "development"))]
				let kinds: &[u16] = role.kinds;
				#[cfg(feature = "development")]
				let kinds: &[u16] = &[role.kinds, &[driver_protocol::provider::FIXTURE_CONTROL]].concat();
				open_consumer(self.kept.end_of(b"device_manager", b"CATADMIN"), kinds, tag, None, true)
			}
			_ => return None,
		})
	}
}

// The two memory StorageService instances. Unlike every other volume there is no block service to
// hand over - the filesystem holds its files on the heap - so the tag carries the capacity in bytes
// instead of a handle.
//
// `vol://ram` is reserved: it takes its memory when it mounts, so a later write cannot fail because
// something else took it. `vol://tmp` is capped: it holds only what is stored and refuses the write
// that would cross the limit. One filesystem, two moments of charging.
const RAM_VOLUME_BYTES: usize = 4 * 1024 * 1024;
const TMP_VOLUME_BYTES: usize = 16 * 1024 * 1024;

fn memory_volume_request(tag: &[u8], bytes: usize) -> Vec<u8> {
	let mut request: Vec<u8> = tag.to_vec();
	request.extend_from_slice(alloc::format!("{bytes}").as_bytes());
	request
}

// ---- the directories this program keeps a client of --------------------------------

// Whose directory, and where it is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
	Config,
	AdminJournal,
	Bonds,
}

impl Scope {
	pub const ALL: [Scope; 3] = [Scope::Config, Scope::AdminJournal, Scope::Bonds];

	pub fn path(self) -> &'static str {
		match self {
			Scope::Config => CONFIG_DIRECTORY,
			Scope::AdminJournal => ADMIN_JOURNAL_DIRECTORY,
			Scope::Bonds => BOND_STATE_DIRECTORY,
		}
	}
}

// ONE PRIVATE CLIENT PER DIRECTORY, opened before StorageService's admin endpoint is shared and kept for as long as that
// StorageService lives. Every start of the directory's service is then given a connection minted from its own client, and
// neither it nor a replacement hours later asks anything on the endpoint PermissionManager reads its answers from.
pub(super) struct Scopes {
	clients: [u64; 3],
	// Those StorageService refused for good: what needs one fails its start, and the others are opened all the same.
	refused: [bool; 3],
}

impl Scopes {
	pub const fn new() -> Scopes {
		Scopes { clients: [0; 3], refused: [false; 3] }
	}

	pub fn of(&self, scope: Scope) -> u64 {
		self.clients[scope as usize]
	}

	pub fn keep(&mut self, scope: Scope, client: u64) {
		close_all_of(&mut self.clients[scope as usize]);
		self.clients[scope as usize] = client;
	}

	pub fn refuse(&mut self, scope: Scope) {
		self.refused[scope as usize] = true;
	}

	// The next one to open.
	pub fn missing(&self) -> Option<Scope> {
		Scope::ALL.into_iter().find(|scope| self.of(*scope) == 0 && !self.refused[*scope as usize])
	}

	// What is held, given up for the caller to close.
	pub fn take(&mut self) -> [u64; 3] {
		self.refused = [false; 3];
		core::mem::take(&mut self.clients)
	}
}

fn close_all_of(slot: &mut u64) {
	if *slot != 0 {
		close(core::mem::take(slot));
	}
}
