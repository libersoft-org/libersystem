//! WHOM `restartctl` TALKS TO: the supervisor that answers PermissionManager's questions, the status and the settings; the
//! device manager behind the real DeviceService; and a configuration that can be sealed. What each says is the scenario's.

use super::machine::{ended, start, with};
use super::{device_service, manager, tool};
use proto::codec::Handles;
use proto::system::{BindingRecord, BindingState, Capability, ConfigEntry, Error, FailureCause, LaunchContext, ProviderInfo, ProviderKind, RestartChange, RestartOutcome, RestartParameter, SupervisorStat, config, provider_catalogue, restart_policy, supervisor};
use rt::*;
use services::capability_names::CAP_RESTART_POLICY;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// How the supervisor answers for one name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answer {
	/// With a connection of this launch's own.
	Fresh,
	Down,
	Denied,
	/// `OK`, and nothing with it.
	Empty,
	/// Something else, and a handle.
	Garbled,
	/// Not at all: it goes.
	Gone,
}

#[derive(Clone)]
pub struct World {
	pub device: Answer,
	pub config: Answer,
	pub services: Answer,
	pub policy: Answer,
	/// Whether DeviceService was started with a way to DeviceManager.
	pub catalogue: bool,
	pub rows: Vec<SupervisorStat>,
	pub bindings: Vec<BindingRecord>,
	pub store: BTreeMap<String, String>,
	/// Whether the configuration can be sealed.
	pub seals: bool,
	/// Whether whoever is launched is there to take what it is handed.
	pub taken: bool,
}

/// What the servers saw.
#[derive(Default)]
pub struct Seen {
	pub asked: Vec<String>,
	pub sealed: usize,
	pub edits: Vec<String>,
}

/// What one launch came to.
pub struct Ran {
	pub granted: Vec<(Capability, bool)>,
	/// Why the launch was refused, where it was.
	pub refused: Option<String>,
	pub printed: String,
	pub complained: String,
}

pub fn service(name: &str, state: &str) -> SupervisorStat {
	SupervisorStat { name: String::from(name), state: String::from(state), desired: String::from("running"), epoch: 7, last_reason: String::from("reported ready"), restarts: 0, watchdog_trips: 0, last_failure: String::new(), policy: String::from("attempts=5 delay=1s backoff=2 max-delay=1min reset-after=10min then=stop"), spent: 0, due_ms: None }
}

pub fn driver(name: &str) -> SupervisorStat {
	SupervisorStat { policy: String::new(), ..service(&format!("driver.{name}"), "not-present") }
}

/// A device as DeviceManager says it: bound, under the shipped policy.
pub fn binding(index: u32, artifact: &str) -> BindingRecord {
	BindingRecord { index, bus: 0, dev: index % 32, func: index / 32, generation: 1, state: BindingState::Online, cause: FailureCause::None, attempts: 1, artifact: format!("driver.{artifact}"), rule: 0, providers: 1, resources: 2, platform: None, memory_used: 4096, memory_peak: 8192, dma_used: 0, policy: String::from("attempts=3 delay=100ms backoff=2 max-delay=1s reset-after=10min then=stop"), exemption: String::new(), spent: 0, due_ms: None }
}

impl World {
	/// A machine on which everything is up and nothing is stored.
	pub fn new() -> World {
		let mut rows: Vec<SupervisorStat> = super::SERVICES.iter().map(|name| service(name, "running")).collect();
		rows.push(service("watchdog_probe", "running"));
		rows.push(service("sleep", "awake"));
		rows.extend(super::DRIVERS.iter().map(|name| driver(name)));
		World { device: Answer::Fresh, config: Answer::Fresh, services: Answer::Fresh, policy: Answer::Fresh, catalogue: true, rows, bindings: vec![binding(3, "virtio_net"), binding(4, "virtio_blk")], store: BTreeMap::new(), seals: true, taken: true }
	}

	pub fn row(&mut self, name: &str) -> &mut SupervisorStat {
		self.rows.iter_mut().find(|row| row.name == name).unwrap()
	}

	/// PERMISSIONMANAGER'S PART AND THEN THE TOOL'S, both the real ones: the grants in the order the vocabulary has, each
	/// asked of the supervisor, and the program run on what it was handed.
	pub fn launch(&self, arguments: &str) -> (Ran, Seen) {
		let seen: Arc<Mutex<Seen>> = Arc::default();
		let broker = self.supervisor(&seen);
		let (near, far) = channel().unwrap();
		let output = Collector::new(near, CAP_STDOUT);
		let errors = Collector::new(near, CAP_STDERR);
		assert!(send_ready(near));
		let context = LaunchContext { arguments: String::from(arguments), cwd: String::from("vol://system"), environment: Vec::new() };
		assert!(send_blocking(near, &context.encode_vec().unwrap(), 0));
		// THE PROGRAM IS HELD until every grant is in its channel, as ProcessService holds it.
		let far = if self.taken {
			far
		} else {
			close(far);
			0
		};
		let before = with(|kernel| kernel.held_by(kernel.running));
		let (granted, refused) = manager::deliver(near, broker);
		let mut ran = Ran { granted, refused, printed: String::new(), complained: String::new() };
		assert_eq!(with(|kernel| kernel.held_by(kernel.running)), before, "what was fetched for one launch and not handed over is left open");
		if ran.refused.is_none() {
			let program = start("restartctl", far, &[], |bootstrap| tool::__user_main(bootstrap));
			ended(program);
			assert_eq!(with(|kernel| kernel.held_by(program)), 0);
		} else if far != 0 {
			close(far);
		}
		close(near);
		ran.printed = output.text();
		ran.complained = errors.text();
		close(broker);
		assert_eq!(with(|kernel| core::mem::take(&mut kernel.faults)), Vec::<String>::new());
		let seen = core::mem::take(&mut *seen.lock().unwrap());
		(ran, seen)
	}

	// The supervisor's end of PermissionManager's channel, with everything it leads to behind it.
	fn supervisor(&self, seen: &Arc<Mutex<Seen>>) -> u64 {
		let world = self.clone();
		let (broker, its) = channel().unwrap();
		let devices = self.device_service();
		let configuration = root("config_service", 8 * 1024, Settings { world: self.clone(), seen: seen.clone(), sealed: Vec::new() }, |settings, on, request, handles, out, given| {
			settings.on(on);
			config::dispatch(settings, request, handles, out, given)
		});
		let status = root("status", 64 * 1024, self.rows.clone(), |rows, _, request, handles, out, given| supervisor::dispatch(&mut Rows(rows), request, handles, out, given));
		let policy = root("policy", 8 * 1024, seen.clone(), |seen, _, request, handles, out, given| restart_policy::dispatch(&mut Policy(seen), request, handles, out, given));
		let seen = seen.clone();
		start("service_manager", its, &[devices, configuration, status, policy], move |broker| {
			let mut name = [0u8; 64];
			while let Received::Message { len, .. } = recv_blocking(broker, &mut name) {
				assert_eq!(name[..2], RESOLVE_OP.to_le_bytes());
				let asked = &name[2..len];
				seen.lock().unwrap().asked.push(String::from_utf8_lossy(asked).into_owned());
				let (answer, root) = match asked {
					CAP_DEVICE => (world.device, devices),
					CAP_CONFIG => (world.config, configuration),
					CAP_SERVICES => (world.services, status),
					CAP_RESTART_POLICY => (world.policy, policy),
					_ => (Answer::Denied, 0),
				};
				let (word, handle): (&[u8], u64) = match answer {
					Answer::Fresh => (b"OK", service_connect(root).unwrap()),
					Answer::Down => (b"DOWN", 0),
					Answer::Denied => (b"DENIED", 0),
					Answer::Empty => (b"OK", 0),
					Answer::Garbled => (b"WELL", service_connect(root).unwrap()),
					Answer::Gone => return,
				};
				send_blocking(broker, word, handle);
			}
		});
		broker
	}

	// THE REAL DEVICESERVICE, started with its two roles as the supervisor hands them over, in front of a device manager
	// that answers with the buffer the real one has for it.
	fn device_service(&self) -> u64 {
		let (near, far) = channel().unwrap();
		let (root, serve) = channel().unwrap();
		assert!(send_blocking(near, b"SERVE", narrowed(serve)));
		let catalogue = if self.catalogue { narrowed(self::root("device_manager", service_logic::binding_rows::reply_bytes(super::NODES, super::LONGEST_DRIVER + "driver.".len()), self.bindings.clone(), |rows, _, request, handles, out, given| provider_catalogue::dispatch(&mut Nodes(rows), request, handles, out, given))) } else { 0 };
		assert!(send_blocking(near, b"BINDINGS", catalogue));
		start("device_service", far, &[], |bootstrap| device_service::__user_main(bootstrap));
		let mut report = [0u8; 64];
		let Received::Message { len, .. } = recv_blocking(near, &mut report) else { panic!("DeviceService did not start") };
		assert_eq!(&report[..len], b"DeviceService: online");
		root
	}
}

// What a role arrives with: a program refuses one that may do more.
fn narrowed(handle: u64) -> u64 {
	let made = duplicate(handle, RIGHT_SEND | RIGHT_RECEIVE | RIGHT_WAIT | RIGHT_TRANSFER);
	close(handle);
	made as u64
}

// One of the servers, on a root of its own: `reply` bytes are what it can answer with.
fn root<T: Send + 'static>(name: &str, reply: usize, mut state: T, mut answer: impl FnMut(&mut T, u64, &[u8], &mut Handles, &mut [u8], &mut Handles) -> Option<usize> + Send + 'static) -> u64 {
	let (near, far) = channel().unwrap();
	start(name, far, &[], move |root| {
		serve_multi(root, &mut [0u8; 1024], &mut vec![0u8; reply], |on, request, handles, out, given| answer(&mut state, on, request, handles, out, given));
	});
	near
}

struct Rows<'a>(&'a Vec<SupervisorStat>);

impl supervisor::Service for Rows<'_> {
	fn status(&mut self) -> Result<Vec<SupervisorStat>, Error> {
		Ok(self.0.clone())
	}
}

struct Nodes<'a>(&'a Vec<BindingRecord>);

impl provider_catalogue::Service for Nodes<'_> {
	fn subscribe(&mut self, _kind: ProviderKind) -> Vec<ProviderInfo> {
		Vec::new()
	}
	fn bindings(&mut self) -> Vec<BindingRecord> {
		self.0.clone()
	}
	fn open(&mut self, _provider: ProviderInfo) -> Result<u64, Error> {
		Err(Error::Denied)
	}
}

struct Policy<'a>(&'a Arc<Mutex<Seen>>);

impl Policy<'_> {
	fn edit(&mut self, edit: String, target: String) -> Result<Vec<RestartChange>, Error> {
		self.0.lock().unwrap().edits.push(edit);
		Ok(vec![RestartChange { target, outcome: RestartOutcome::Applied, why: String::new() }])
	}
}

impl restart_policy::Service for Policy<'_> {
	fn set(&mut self, target: String, parameters: Vec<RestartParameter>) -> Result<Vec<RestartChange>, Error> {
		let parameters: Vec<String> = parameters.iter().map(|one| format!("{}={}", one.name, one.value)).collect();
		self.edit(format!("set {target} {}", parameters.join(" ")), target)
	}
	fn reset(&mut self, target: String) -> Result<Vec<RestartChange>, Error> {
		self.edit(format!("reset {target}"), target)
	}
}

struct Settings {
	world: World,
	seen: Arc<Mutex<Seen>>,
	// The connection the request is on, first, and those that were sealed.
	sealed: Vec<u64>,
}

impl Settings {
	fn on(&mut self, on: u64) {
		if self.sealed.is_empty() {
			self.sealed.push(0);
		}
		self.sealed[0] = on;
	}
}

impl config::Service for Settings {
	fn get(&mut self, key: String) -> Result<String, Error> {
		assert!(self.sealed[1..].contains(&self.sealed[0]), "the settings are read on a connection that can also write");
		self.world.store.get(&key).cloned().ok_or(Error::NotFound)
	}
	fn list(&mut self) -> Result<Vec<ConfigEntry>, Error> {
		Err(Error::Again)
	}
	fn set(&mut self, _entry: ConfigEntry) -> Result<(), Error> {
		panic!("the tool writes a setting itself")
	}
	fn remove(&mut self, _key: String) -> Result<(), Error> {
		panic!("the tool removes a setting itself")
	}
	fn seal(&mut self) -> Result<(), Error> {
		if !self.world.seals {
			return Err(Error::Again);
		}
		self.sealed.push(self.sealed[0]);
		self.seen.lock().unwrap().sealed += 1;
		Ok(())
	}
}

// What comes on one of the program's outputs, read as it comes: a listing is longer than a queue.
struct Collector {
	read: Arc<Mutex<Vec<u8>>>,
	reader: usize,
}

impl Collector {
	fn new(near: u64, name: &[u8]) -> Collector {
		let (end, output) = channel().unwrap();
		assert!(send_blocking(near, name, output));
		let read: Arc<Mutex<Vec<u8>>> = Arc::default();
		let into = read.clone();
		let reader = start("a terminal", end, &[], move |output| {
			let mut buf = vec![0u8; 64 * 1024];
			while let Received::Message { len, .. } = recv_blocking(output, &mut buf) {
				into.lock().unwrap().extend_from_slice(&buf[..len]);
			}
		});
		Collector { read, reader }
	}

	// All of it, once the program and whoever could still write there have gone.
	fn text(self) -> String {
		ended(self.reader);
		String::from_utf8(core::mem::take(&mut *self.read.lock().unwrap())).unwrap()
	}
}
