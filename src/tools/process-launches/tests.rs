//! EVERY WAY A LAUNCH CAN FAIL, asked for as ServiceManager asks and read as it reads it: what is wrong with the program is
//! permanent and what the machine had no room for is not. And whatever came of it, nothing of it is left: the program's end
//! of its first channel is closed, and the service holds what it held before.

use super::images::{alone, library, program};
use super::kernel::Pid;
use super::machine::{start, with};
use super::process_service;
use abi::*;
use ipc_client::ChannelTransport;
use proto::system::{Error, OpenOpts, OpenResult, ResourceLimits, StartResult, process};
use rt::*;
use service_logic::start_failure::{Class, class_of};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const ALONE: (&str, &str) = ("font_catalogue", "vol://system/libexec/font_catalogue.lsexe");
const LINKED: (&str, &str) = ("device_service", "vol://system/libexec/device_service.lsexe");
const WIRE: &str = "vol://system/lib/ipc/wire.lslib";
const PROTO: &str = "vol://system/lib/protocol/base-proto.lslib";

/// What the volume answers for one path, where it is not the file.
#[derive(Clone, Copy)]
enum How {
	Refuses(Error),
	/// An object, and no bytes in it.
	Empties,
	/// Its service goes.
	Goes,
	/// Nothing that can be read.
	Garbles,
}

#[derive(Default)]
struct Volume {
	files: BTreeMap<String, Vec<u8>>,
	how: BTreeMap<String, How>,
}

struct Bed {
	volume: Arc<Mutex<Volume>>,
	service: Pid,
	// The roots of its clients and of the supervisor.
	clients: u64,
	supervisor: u64,
	_first: u64,
}

fn limits() -> ResourceLimits {
	ResourceLimits { memory: 1 << 20, handles: 64, threads: 4, ipc_queue: 1 << 16, stack: 1 << 16, dma: 0 }
}

/// How long another program is waited for, in ticks: it runs beside this one.
const PATIENCE: u64 = 300;

/// The two launches ServiceManager makes.
const LIMITED: [bool; 2] = [false, true];

impl Bed {
	/// The real ProcessService, up, in front of a volume with one program of each kind on it.
	fn new() -> Bed {
		let wire = library("wire", &[]);
		let proto = library("base-proto", &[("wire", &wire)]);
		let volume: Arc<Mutex<Volume>> = Arc::default();
		volume.lock().unwrap().files = BTreeMap::from([
			(String::from(ALONE.1), alone()),
			(String::from(LINKED.1), program(LINKED.0, &[("wire", &wire), ("base-proto", &proto)])),
			(String::from(WIRE), wire),
			(String::from(PROTO), proto),
		]);
		let (storage, its) = channel().unwrap();
		let served = volume.clone();
		start("storage_service", its, &[], move |on| {
			let mut buf = [0u8; 512];
			while let Received::Message { len, .. } = recv_blocking(on, &mut buf) {
				let volume = served.lock().unwrap();
				assert_eq!(buf[..2], proto::system::volume::OP_OPEN.to_le_bytes());
				let asked = OpenOpts::decode(&buf[6..len]).unwrap();
				let how = volume.how.get(&asked.path).copied();
				let (tail, file): (Vec<u8>, u64) = match (how, volume.files.get(&asked.path)) {
					(Some(How::Goes), _) => return,
					(Some(How::Garbles), _) => (vec![1], 0),
					(Some(How::Refuses(error)), _) => ([&[0][..], &error.encode_vec().unwrap()].concat(), 0),
					(None, None) => ([&[0][..], &Error::NotFound.encode_vec().unwrap()].concat(), 0),
					(how, held) => {
						let bytes = if how.is_some() { Vec::new() } else { held.unwrap().clone() };
						let size = bytes.len() as u64;
						let file = with(|kernel| kernel.memory(kernel.running, bytes));
						(([&[1][..], &OpenResult { file, size }.encode_message().unwrap().0].concat()), file)
					}
				};
				send_blocking(on, &[&buf[2..6], &tail].concat(), file);
			}
		});
		let (first, far) = channel().unwrap();
		let package = [PKG_MAGIC, &[0u8; 8][..]].concat();
		let mut role = b"PACKAGE".to_vec();
		role.extend_from_slice(&(package.len() as u64).to_le_bytes());
		assert!(send_blocking(first, &role, with(|kernel| kernel.memory(kernel.running, package))));
		assert!(send_blocking(first, b"STORAGE", storage));
		assert!(send_blocking(first, b"REGISTRY", 0));
		let mut roots = [0u64; 2];
		for (root, tag) in roots.iter_mut().zip([b"SERVE".as_slice(), b"SUPERVISE"]) {
			let (near, far) = channel().unwrap();
			assert!(send_blocking(first, tag, far));
			*root = near;
		}
		let service = start("process_service", far, &[], |bootstrap| process_service::__user_main(bootstrap));
		let mut report = [0u8; 64];
		let Received::Message { len, .. } = recv_blocking(first, &mut report) else { panic!("ProcessService did not start") };
		assert_eq!(&report[..len], b"ProcessService: online");
		Bed { volume, service, clients: roots[0], supervisor: roots[1], _first: first }
	}

	fn ask(on: u64, name: &str, limited: bool, limits: ResourceLimits) -> (Result<StartResult, Error>, u64) {
		let (near, far) = channel().unwrap();
		let mut client = process::Client::new(ChannelTransport { chan: on });
		let answer = if limited { client.launch_prepared_limited(name, &limits, &far) } else { client.launch_prepared(name, &far) };
		(answer.expect("an answer"), near)
	}

	/// How many handles the service holds, and how many Domains there are.
	fn held(&self) -> (usize, usize) {
		with(|kernel| (kernel.held_by(self.service), kernel.domains()))
	}

	/// One launch that must fail, as `error`, and leave nothing behind; and the next one works.
	#[track_caller]
	fn refuses(&self, what: &str, name: &str, limited: bool, limits: ResourceLimits, error: Error) {
		let before = self.held();
		let (answer, near) = Bed::ask(self.supervisor, name, limited, limits);
		assert_eq!(answer.err(), Some(error), "{what}");
		self.is_as_it_was(what, before, near);
	}

	#[track_caller]
	fn is_as_it_was(&self, what: &str, before: (usize, usize), near: u64) {
		assert!(wait(near, clock() + PATIENCE) == 0 && matches!(recv_blocking(near, &mut [0u8; 8]), Received::Closed), "{what}: whoever started it has to see it end");
		close(near);
		assert_eq!(process::Client::new(ChannelTransport { chan: self.supervisor }).list(), Some(Ok(Vec::new())), "{what}");
		// A CLIENT THAT WENT is put away when its turn comes, which may be after this one's.
		let until = clock() + PATIENCE;
		while self.held() != before && clock() < until {
			std::thread::yield_now();
		}
		assert_eq!(self.held(), before, "{what}: something of it is left behind");
		assert_eq!(with(|kernel| (core::mem::take(&mut kernel.faults), kernel.refuses.len())), (Vec::new(), 0), "{what}");
	}

	/// A launch that works: prepared, released, running, ended.
	#[track_caller]
	fn starts(&self, name: &str, limited: bool) {
		let before = self.held();
		let (answer, near) = Bed::ask(self.supervisor, name, limited, limits());
		let made = answer.unwrap();
		assert_eq!(made.info.name, format!("{name}.lsexe"));
		let pid = with(|kernel| kernel.pid_of_koid(made.info.koid)).unwrap();
		assert!(!with(|kernel| kernel.runs(pid)), "it is held until it is released");
		let mut client = process::Client::new(ChannelTransport { chan: self.supervisor });
		assert_eq!(client.release(&made.info.koid), Some(Ok(true)));
		assert!(with(|kernel| kernel.runs(pid)));
		with(|kernel| kernel.end(pid));
		close(made.task);
		self.is_as_it_was(name, before, near);
	}
}

#[test]
fn what_is_wrong_with_the_program_is_permanent() {
	let bed = Bed::new();
	let wire = bed.volume.lock().unwrap().files[WIRE].clone();
	let other = library("wire", &[("base-proto", &library("base-proto", &[]))]);
	let garbage = b"this is no program".to_vec();
	let cases: [(&str, &str, &str, Option<Vec<u8>>, Error); 11] = [
		("no program", ALONE.0, ALONE.1, None, Error::NotFound),
		("a malformed program", ALONE.0, ALONE.1, Some(garbage.clone()), Error::Invalid),
		("a program for another machine", ALONE.0, ALONE.1, Some([&alone()[..18], &[0xff, 0xff], &alone()[20..]].concat()), Error::Invalid),
		("another program under its name", LINKED.0, LINKED.1, Some(program("log_service", &[("wire", &wire)])), Error::Invalid),
		("a record that is not one", LINKED.0, LINKED.1, Some(program("no such name", &[])), Error::Invalid),
		("a library under a program's name", LINKED.0, LINKED.1, Some(library(LINKED.0, &[])), Error::Invalid),
		("a library that does not exist", LINKED.0, LINKED.1, Some(program(LINKED.0, &[("nobodys", &wire)])), Error::NotFound),
		("no library", LINKED.0, WIRE, None, Error::NotFound),
		("a malformed library", LINKED.0, WIRE, Some(garbage), Error::Invalid),
		("a library the program was not built against", LINKED.0, WIRE, Some(library("wire", &[])).map(|_| library("base-proto", &[])), Error::Invalid),
		("a library that needs whoever needs it", LINKED.0, WIRE, Some(other), Error::Invalid),
	];
	for limited in LIMITED {
		for (what, name, path, bytes, error) in &cases {
			let held = bed.volume.lock().unwrap().files.remove(*path);
			if let Some(bytes) = bytes {
				bed.volume.lock().unwrap().files.insert(String::from(*path), bytes.clone());
			}
			bed.refuses(what, name, limited, limits(), *error);
			assert_eq!(class_of(*error), Class::Permanent, "{what}");
			bed.volume.lock().unwrap().files.insert(String::from(*path), held.unwrap());
			bed.starts(name, limited);
		}
		bed.refuses("no such program", "nobody_s", limited, limits(), Error::NotFound);
		bed.volume.lock().unwrap().how.insert(String::from(ALONE.1), How::Empties);
		bed.refuses("an empty program", ALONE.0, limited, limits(), Error::Invalid);
		bed.volume.lock().unwrap().how.clear();
	}
	bed.refuses("a limit nobody decided", ALONE.0, true, ResourceLimits { threads: 0, ..limits() }, Error::Invalid);
}

#[test]
fn what_the_machine_had_no_room_for_may_pass() {
	let bed = Bed::new();
	for limited in LIMITED {
		for path in [LINKED.1, PROTO, WIRE] {
			for error in [Error::Again, Error::TimedOut, Error::Closed, Error::Io] {
				bed.volume.lock().unwrap().how.insert(String::from(path), How::Refuses(error));
				bed.refuses(path, LINKED.0, limited, limits(), error);
				assert_eq!(class_of(error), Class::Transient);
			}
			bed.volume.lock().unwrap().how.clear();
			bed.starts(LINKED.0, limited);
		}
		for (name, refused) in [
			(ALONE.0, SYS_MEMORY_MAP),
			(ALONE.0, SYS_PROCESS_CREATE),
			(ALONE.0, SYS_PROCESS_LOAD),
			(ALONE.0, SYS_THREAD_CREATE),
			(LINKED.0, SYS_MEMORY_MAP),
			(LINKED.0, SYS_PROCESS_CREATE),
			(LINKED.0, SYS_PROCESS_LOAD_MODULE),
			(LINKED.0, SYS_PROCESS_LOAD),
			(LINKED.0, SYS_THREAD_CREATE),
			// WHAT THE RECORD OF THE LAUNCH IS MADE OF, once the program is there and could be started.
			(ALONE.0, SYS_OBJECT_INFO_GET),
			(ALONE.0, SYS_HANDLE_DUPLICATE),
			(LINKED.0, SYS_HANDLE_DUPLICATE),
		] {
			for code in [ERR_NO_MEMORY, ERR_RESOURCE_EXHAUSTED] {
				with(|kernel| kernel.refuses.push((refused, code)));
				bed.refuses(&format!("syscall {refused} of {name}"), name, limited, limits(), Error::Again);
				bed.starts(name, limited);
			}
		}
	}
	for code in [ERR_NO_MEMORY, ERR_RESOURCE_EXHAUSTED] {
		with(|kernel| kernel.refuses.push((SYS_DOMAIN_CREATE, code)));
		bed.refuses("no Domain", ALONE.0, true, limits(), Error::Again);
	}
	with(|kernel| kernel.refuses.push((SYS_OBJECT_PROPERTY_SET, ERR_INVALID)));
	bed.refuses("a limit that is not taken", ALONE.0, true, limits(), Error::Invalid);
}

// THE VOLUME'S SERVICE ENDS UNDER THE LAUNCH, or answers with what cannot be read: neither says anything about the program,
// and its replacement may have it.
#[test]
fn a_volume_that_goes_is_no_missing_program() {
	for path in [LINKED.1, WIRE] {
		let bed = Bed::new();
		bed.volume.lock().unwrap().how.insert(String::from(path), How::Garbles);
		bed.refuses(path, LINKED.0, true, limits(), Error::Closed);
		bed.volume.lock().unwrap().how.insert(String::from(path), How::Goes);
		// ASKED AND NOT ANSWERED, and then nobody to ask.
		bed.refuses(path, LINKED.0, true, limits(), Error::CommitUncertain);
		bed.refuses(path, LINKED.0, false, limits(), Error::Again);
	}
	assert!([Error::Closed, Error::CommitUncertain, Error::Again].into_iter().all(|error| class_of(error) == Class::Transient));
}

// EVERY OTHER CLIENT IS TOLD WHAT IT ALWAYS WAS: a program that did not start is not there.
#[test]
fn a_client_hears_that_the_program_is_not_there() {
	let bed = Bed::new();
	bed.volume.lock().unwrap().how.insert(String::from(WIRE), How::Refuses(Error::Again));
	bed.volume.lock().unwrap().files.insert(String::from(ALONE.1), b"garbage".to_vec());
	for name in [LINKED.0, ALONE.0] {
		let before = bed.held();
		let (answer, near) = Bed::ask(bed.clients, name, false, limits());
		assert_eq!(answer.err(), Some(Error::NotFound));
		bed.is_as_it_was(name, before, near);
	}
}

// A LAUNCH NOBODY RELEASES: given up by name, and with the connection it was asked for on.
#[test]
fn a_launch_that_is_given_up_never_runs() {
	let bed = Bed::new();
	for limited in LIMITED {
		let before = bed.held();
		let own = service_connect(bed.supervisor).unwrap();
		let (answer, near) = Bed::ask(own, LINKED.0, limited, limits());
		let made = answer.unwrap();
		let pid = with(|kernel| kernel.pid_of_koid(made.info.koid)).unwrap();
		close(made.task);
		if limited {
			assert_eq!(process::Client::new(ChannelTransport { chan: own }).cancel(&made.info.koid), Some(Ok(true)));
			assert_eq!(process::Client::new(ChannelTransport { chan: own }).release(&made.info.koid), Some(Ok(false)));
		}
		close(own);
		bed.is_as_it_was("given up", before, near);
		assert!(with(|kernel| kernel.has_ended(pid) && !kernel.runs(pid)));
		bed.starts(LINKED.0, limited);
	}
}
