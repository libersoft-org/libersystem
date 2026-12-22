// ConfigService - the userspace typed configuration service.
//
// ServiceManager starts this program from the init package and hands it a
// bootstrap channel. ConfigService reports in, then waits for its bootstrap
// deliveries: a "STORAGE" message carrying a client scoped to its own directory (the
// persistence backing), then a "SERVE" message carrying the channel its clients
// reach it on. Over that channel clients speak the
// generated `liber:system` Config bindings: they GET a node by its dotted-path key,
// LIST the whole tree, or SET a node, receiving typed `config-entry` records that
// render as CLI / JSON on the client. Configuration is structured data - a typed
// tree, never parsed from text; a textual form would only ever be a representation
// of these nodes.
//
// The tree is durable: it loads from `vol://system/libexec/config_service/config.tree` at start - the
// persisted nodes overriding (and extending) the seeded defaults, so a new default
// key in a later build still appears while an operator's `set` values win - and
// every successful SET writes the whole tree back through the volume client. A
// `config set` therefore survives both a transparent ConfigService restart (the
// replacement reloads the file) and a reboot. When the supervisor that started it
// drops the bootstrap channel, the service exits.
//
// WHAT IS STORED CAN BE UNKNOWN, AND THAT IS NOT THE SAME AS NOTHING BEING STORED. With no
// "STORAGE" message at all (a test scenario) the tree is in memory by design. A "STORAGE" with no
// handle, a volume that does not answer or a file that is not a whole tree leaves it unknown:
// ordinary reads are then served from the defaults, while a policy question is refused and nothing
// is written until the volume has been read. Every one of those decisions is
// `service_logic::config_store`'s; this program is the wire and the volume around it.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use ipc_client::{ChannelTransport, make_buffer};
use proto::codec::TransportError;
use proto::system::config::{self, Service};
use proto::system::{ConfigEntry, Error, OpenOpts, volume};
use rt::*;
use service_logic::config_store::{Caller, Namespace, Store, Volume, Written};
use service_logic::config_tree::{self, Read};

include!(concat!(env!("OUT_DIR"), "/runtime_path.rs"));

fn tree_path() -> &'static str {
	runtime_path("config-tree").expect("manifest config-tree path")
}

// The default tree: a few real system facts the other services also know, and
// the bounded-by-nature policy knobs their owning services read from here (each
// seeded with the value that used to be that service's compiled-in constant).
//
// ConsoleService reads `console.*` at every VT creation, so a set applies to the
// next VT; LogService reads its journal depth when the supervisor delivers
// its config client; NetworkService reads the neighbor-cache size at start;
// ServiceManager reads its supervision knobs once ConfigService is up.
// `log.disk-cap` is bytes per boot file (0 = derive from the volume's size) and
// `log.boots` how many boots to keep.
const DEFAULTS: [(&str, &str); 11] = [
	("system.name", "LiberSystem"),
	("system.volume", "system"),
	("shell.prompt", "> "),
	("console.scrollback", "1000"),
	("console.history", "512"),
	("log.capacity", "4096"),
	("log.disk-cap", "0"),
	("log.boots", "8"),
	("net.arp-cache", "1024"),
	("net.mtu", "1500"),
	("service.watchdog-ticks", "100"),
];

fn defaults() -> Vec<(String, String)> {
	DEFAULTS.iter().map(|(key, value)| (String::from(*key), String::from(*value))).collect()
}

// The volume client the supervisor scoped to this service's directory, or 0 for one that was promised and did not
// arrive: every read of that one fails, which is how the tree behind it stays unknown rather than empty.
struct Directory {
	client: u64,
}

impl Volume for Directory {
	// Open and map the stored tree and decode it. ONLY THE VOLUME'S OWN "not found" says there is none.
	fn read(&mut self) -> Read {
		if self.client == 0 {
			return Read::Unreadable;
		}
		let mut client = volume::Client::new(ChannelTransport { chan: self.client });
		let opts: OpenOpts = OpenOpts { path: String::from(tree_path()), write: false, create: false };
		let result = match client.open(&opts) {
			Some(Ok(result)) if result.file != 0 => result,
			Some(Err(Error::NotFound)) => return Read::Absent,
			_ => return Read::Unreadable,
		};
		let read = match unsafe { map_object(result.file) } {
			Some(base) => {
				let read = Read::Tree(config_tree::decode(unsafe { core::slice::from_raw_parts(base as *const u8, result.size as usize) }));
				unmap_object(result.file);
				read
			}
			None => Read::Unreadable,
		};
		close(result.file);
		read
	}

	fn write(&mut self, bytes: &[u8]) -> Written {
		let data: proto::codec::Buffer = match unsafe { make_buffer(bytes) } {
			Some(b) => b,
			None => return Written::Refused,
		};
		let mut client = volume::Client::new(ChannelTransport { chan: self.client });
		let tree_path = tree_path();
		let owner_directory = tree_path.rsplit_once('/').map(|(directory, _)| directory).expect("manifest config-tree parent");
		let artifact_directory = owner_directory.rsplit_once('/').map(|(directory, _)| directory).expect("manifest config-tree artifact parent");
		let _ = client.mkdir(artifact_directory);
		let _ = client.mkdir(owner_directory);
		match client.write(tree_path, &data) {
			Some(Ok(_)) => Written::Stored,
			Some(Err(Error::CommitUncertain)) => Written::Uncertain,
			Some(Err(_)) => Written::Refused,
			// A REQUEST THAT NEVER LEFT WROTE NOTHING. One that left and was not answered may have.
			None if client.last_error() == Some(TransportError::SendRefused) => Written::Refused,
			None => Written::Uncertain,
		}
	}
}

// The configuration tree, behind the generated Config contract. Keys are dotted
// paths (the tree path); the value is the node.
//
// `caller` IS SET PER REQUEST from the channel `serve_multi` reports, which is the only identity a server has for its
// callers: one connection owns the reserved namespace, some are sealed and may only read, and neither is anything a
// request says about itself. Sealing is done by whoever GRANTS the connection - PermissionManager seals the client it
// mints for a status tool before handing it over - and there is no unseal.
struct Config {
	store: Store<Directory>,
	caller: Caller,
}

impl Config {
	// Say how a write that did not reach the volume ended. The caller is told as well; this is for whoever reads the log.
	// `known` is whether what is stored was known when the edit was asked for: one refused because it was not wrote
	// nothing.
	fn report(known: bool, ended: &Result<(), Error>) {
		match ended {
			_ if !known => {}
			Err(Error::CommitUncertain) => print(b"ConfigService: the volume did not say whether the tree was written - nothing is served as stored until it has been read again\n"),
			Err(Error::Io) => print(b"ConfigService: the tree could not be written through to its volume - the change is refused rather than kept in memory alone\n"),
			_ => {}
		}
	}

	// Learn what is stored, if that is not known yet and it is time to ask again.
	fn refresh(&mut self) {
		if self.store.refresh(clock()) {
			print(b"ConfigService: the stored tree has been read; policy is answered from it again\n");
		}
	}
}

impl Service for Config {
	fn get(&mut self, key: String) -> Result<String, Error> {
		self.store.get(&key).map(String::from)
	}

	fn list(&mut self) -> Result<Vec<ConfigEntry>, Error> {
		Ok(self.store.list()?.map(|(key, value)| ConfigEntry { key: String::from(key), value: String::from(value) }).collect())
	}

	fn set(&mut self, entry: ConfigEntry) -> Result<(), Error> {
		let known = self.store.is_settled();
		let ended = self.store.set(self.caller, entry.key, entry.value, clock());
		Config::report(known, &ended);
		ended
	}

	fn remove(&mut self, key: String) -> Result<(), Error> {
		let known = self.store.is_settled();
		let ended = self.store.remove(self.caller, &key, clock());
		Config::report(known, &ended);
		ended
	}

	fn seal(&mut self) -> Result<(), Error> {
		self.store.seal(self.caller.connection)
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn __user_main(bootstrap: u64) -> ! {
	let mut buf: [u8; 256] = [0u8; 256];

	// 1. report in to the supervisor that started us.
	{
		send_blocking(bootstrap, b"ConfigService: online", 0);
	}

	// 2. wait for the bootstrap deliveries: a "STORAGE" client scoped to this service's
	//    directory (absent in a scenario without storage, the tree then stays in-memory),
	//    then the serve channel clients reach us on. If
	//    the supervisor drops the bootstrap channel first (no clients this boot), we
	//    are done.
	let mut storage: Option<Directory> = None;
	// THE OWNERS' SERVE ROOTS, minted by the supervisor like every other. They arrive BEFORE `SERVE`,
	// because the loop below ends on `SERVE` - see the roles' comments in the manifest.
	let mut policy_owner: u64 = 0;
	let mut restart_owner: u64 = 0;
	let service: u64 = loop {
		match recv_blocking(bootstrap, &mut buf) {
			// THE MESSAGE IS THE PROMISE OF A VOLUME, with or without a handle in it. One without is a hand-off that
			// failed, and taking it for a tree kept in memory would serve the defaults as an operator's settings.
			Received::Message { len, handle } if len >= 7 && &buf[..7] == b"STORAGE" => storage = Some(Directory { client: handle }),
			Received::Message { len, handle } if len >= 11 && &buf[..11] == b"POLICYOWNER" => policy_owner = handle,
			Received::Message { len, handle } if len >= 12 && &buf[..12] == b"RESTARTOWNER" => restart_owner = handle,
			Received::Message { len, handle } if len >= 5 && &buf[..5] == b"SERVE" && handle != 0 => break handle,
			Received::Message { .. } => {}
			Received::Closed => exit(),
		}
	};

	// 3. serve generated get/list/set requests until the client side closes, over
	//    the durable tree (the persisted nodes overlaid on the seeded defaults).
	let mut config: Config = Config { store: Store::load(defaults(), storage, clock()), caller: Caller { connection: 0, owns: None } };
	if !config.store.is_settled() {
		print(b"ConfigService: the stored tree could not be read - the defaults serve, no policy is answered and nothing is written until it can be\n");
	}
	let mut request: [u8; 512] = [0u8; 512];
	let mut reply: [u8; 4096] = [0u8; 4096];
	// THE OWNERS' CONNECTIONS, SEEDED SO THEIR CHANNELS ARE KNOWABLE.
	//
	// A connection minted on demand from the ordinary root is indistinguishable from every other, so
	// no server can tell which of its callers is allowed a reserved namespace. Each of these is a serve
	// root of its own: the supervisor minted the pair and gave this end to this program, and seeding
	// it into the serve set is what makes its channel value the identity a write is judged
	// by. The supervisor hands the client end of the device policies' to DeviceManager and keeps the
	// one of the restart policies for itself.
	let owners: [(u64, Namespace); 2] = [(policy_owner, Namespace::DevicePolicy), (restart_owner, Namespace::ServiceRestart)];
	let seeded: Vec<u64> = owners.iter().map(|(channel, _)| *channel).filter(|&channel| channel != 0).collect();
	serve_multi_seeded(service, &seeded, &mut request, &mut reply, |chan, req, handle, out, reply_handle| -> Option<usize> {
		config.caller = Caller { connection: chan, owns: owners.iter().find(|(channel, _)| *channel != 0 && *channel == chan).map(|(_, namespace)| *namespace) };
		config.refresh();
		config::dispatch(&mut config, req, handle, out, reply_handle)
	});
	exit();
}
