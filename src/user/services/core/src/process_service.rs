// ProcessService - the userspace typed process-lifecycle service.
//
// ServiceManager starts this program from the init package and hands it a
// bootstrap channel, over which it receives a StorageService client (the system
// volume, from which it loads on-disk programs through their manifest paths), a
// read-only view of the init package (the bring-up fallback when no storage client is
// wired) and a "SERVE" channel its clients reach it on. Over that channel clients speak
// the generated `liber:system` Process bindings: they START a named program unattended,
// LAUNCH one with a caller-provided bootstrap channel (so a policy front end like
// PermissionManager can grant the new process its capabilities over that channel), LAUNCH
// BOUNDED with the same bootstrap under a memory-limited child Domain of its own,
// receive back the live process handle for job control, and LIST the processes started so
// far as typed `process-info` records (koid + name) that render as CLI / JSON on the client.
//
// The storage client is the loading mechanism only - reading its own binaries off the
// system volume; the service holds no grantable service clients and decides no grants,
// so the policy of what a launched program may reach lives in the front end that drives
// `launch`.
//
// When the supervisor that started it drops the bootstrap channel, the service
// exits.
//
// TWO ROOTS, AND WHO ASKS DECIDES WHERE A LAUNCH LANDS. The client root (`SERVE`) is every manifest role's and
// PermissionManager's: each launch on it - a `start`, a `launch`, a prepared one, the bounded and limited forms - lands
// in ONE applications Domain this service creates at start, a per-launch Domain becoming its child, so every job, every
// tool `run` starts and every shell but VT 1's is in one subtree. The supervisor root (`SUPERVISE`) is ServiceManager's
// alone - no role is minted from it - and a launch on it keeps the control-plane Domain, as every launch did before;
// it also carries `application-freeze`, which freezes and thaws the applications Domain for a sleep. A client's launch
// during the freeze is not refused: its process, created in the frozen subtree, starts frozen and runs at the thaw.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use ipc_client::ChannelTransport;
use proto::system::application_freeze;
use proto::system::process::{self, Service};
use proto::system::volume;
use proto::system::{Budget, Error, OpenOpts, ProcessInfo, ResourceLimits, ResourceType, ResourceUsage, StartResult};
use rt::*;
use service_logic::start_failure::{refusal_of, weightier};
use services::REGISTRY_ANNOUNCEMENT;
use services::executable;
use services::graph_limits;

const LIBRARY_BASE: u64 = 0x2000_0000;
const LIBRARY_SLOT_SIZE: u64 = 0x0100_0000;
const IDENTITY_FORMAT: &[u8] = b"format=liber-image-identity-v2";
#[cfg(target_arch = "x86_64")]
const IMAGE_TARGET: &str = "x86_64-unknown-none";
#[cfg(target_arch = "aarch64")]
const IMAGE_TARGET: &str = "aarch64-unknown-none";
#[cfg(target_arch = "riscv64")]
const IMAGE_TARGET: &str = "riscv64gc-unknown-none-elf";

include!(concat!(env!("OUT_DIR"), "/library_paths.rs"));
include!(concat!(env!("OUT_DIR"), "/program_path.rs"));

struct MappedFile {
	handle: u64,
	address: u64,
	len: usize,
}

impl MappedFile {
	unsafe fn open(storage: u64, path: String) -> Result<MappedFile, Error> {
		unsafe {
			let mut client = volume::Client::new(ChannelTransport { chan: storage });
			// An answer that cannot be read says nothing about the file.
			let result = client.open(&OpenOpts { path, write: false, create: false }).ok_or(Error::Closed)??;
			if result.file == 0 {
				return Err(Error::Invalid);
			}
			let mapped = match usize::try_from(result.size) {
				Ok(len) if len != 0 => map_object(result.file).map(|address| MappedFile { handle: result.file, address, len }).ok_or(Error::Again),
				_ => Err(Error::Invalid),
			};
			if mapped.is_err() {
				close(result.file);
			}
			mapped
		}
	}

	unsafe fn bytes(&self) -> &[u8] {
		unsafe { core::slice::from_raw_parts(self.address as *const u8, self.len) }
	}
}

impl Drop for MappedFile {
	fn drop(&mut self) {
		unmap_object(self.handle);
		close(self.handle);
	}
}

struct Identity {
	digest: [u8; 32],
	providers: Vec<(String, [u8; 32])>,
	/// The declared selection slots, in record order.
	///
	/// A SLOT IS A PROVIDER POSITION THIS CONSUMER WAS BUILT AGAINST WITHOUT NAMING ONE. It carries
	/// a KIND and the CLOSED SET OF DIGESTS the consumer accepts in it, signed into the record like
	/// every other provider digest. At launch one of those digests is chosen from what is staged and
	/// bound into the slot, and the exact-equality check below then holds unchanged - because the
	/// chosen provider was named, by digest, in the authenticated record before the launch.
	///
	/// THAT IS WHAT MAKES DISCOVERY A POLICY INPUT RATHER THAN AN AUTHORITY. An operator or a
	/// registry may choose which admitted provider runs; it cannot introduce one the consumer was not
	/// built against, because a digest outside the set is not in the record and the check refuses it.
	slots: Vec<service_logic::selection::Slot>,
}

fn valid_identity_name(name: &str) -> bool {
	!name.is_empty() && !name.starts_with("lib") && name.len() <= 58 && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn identity_value<'a>(line: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
	line.starts_with(key).then(|| &line[key.len()..])
}

fn identity_field_matches(line: &[u8], key: &[u8], value: &[u8]) -> bool {
	identity_value(line, key).is_some_and(|actual| actual == value)
}

fn hex_value(byte: u8) -> Option<u8> {
	match byte {
		b'0'..=b'9' => Some(byte - b'0'),
		b'a'..=b'f' => Some(byte - b'a' + 10),
		b'A'..=b'F' => Some(byte - b'A' + 10),
		_ => None,
	}
}

fn valid_hex(bytes: &[u8], len: usize) -> bool {
	bytes.len() == len && bytes.iter().all(|byte| hex_value(*byte).is_some())
}

fn parse_digest(bytes: &[u8]) -> Option<[u8; 32]> {
	if !valid_hex(bytes, 64) {
		return None;
	}
	let mut digest = [0u8; 32];
	for (index, pair) in bytes.chunks_exact(2).enumerate() {
		digest[index] = (hex_value(pair[0])? << 4) | hex_value(pair[1])?;
	}
	Some(digest)
}

fn parse_identity(bytes: &[u8], kind: &str, artifact: &str) -> Option<Identity> {
	if bytes.is_empty() || bytes.len() > bootproto::elf::MAX_LIBER_IDENTITY_RECORD_BYTES || !bytes.ends_with(b"\n") || !valid_identity_name(artifact) {
		return None;
	}
	let mut lines = bytes[..bytes.len() - 1].split(|byte| *byte == b'\n');
	if lines.next()? != IDENTITY_FORMAT || !identity_field_matches(lines.next()?, b"kind=", kind.as_bytes()) || !identity_field_matches(lines.next()?, b"artifact=", artifact.as_bytes()) {
		return None;
	}
	let package = identity_value(lines.next()?, b"package=")?;
	let source = identity_value(lines.next()?, b"source-sha256=")?;
	if package.is_empty() || !valid_hex(source, 64) || !identity_field_matches(lines.next()?, b"target=", IMAGE_TARGET.as_bytes()) || !identity_field_matches(lines.next()?, b"profile=", b"release") {
		return None;
	}
	// THE LANGUAGE SECTION, AND ITS KEY DECIDES WHAT THE LINES UNDER IT MEAN. The common section
	// above is what every artifact has whatever produced it; below this point the fields belong to
	// one producer, and a record naming a producer this service has no rule for is refused rather
	// than skipped past. Identity still covers the whole record: the digest is over these bytes too,
	// so a provider that changed its compiler or its flags changes every digest that names it.
	match identity_value(lines.next()?, b"language=")? {
		b"rust" => {
			let rustc = identity_value(lines.next()?, b"rustc-commit=")?;
			let rustflags = identity_value(lines.next()?, b"rustflags=")?;
			let features = identity_value(lines.next()?, b"features=")?;
			if !valid_hex(rustc, 40) || !rustflags.starts_with(b"-C relocation-model=pic") || features.is_empty() {
				return None;
			}
		}
		b"foreign" => {
			// THE PRODUCER'S IDENTITY, NOT ITS SOURCES. A foreign artifact's sources are covered by
			// the common section's digest like any other; what these lines add is WHAT TURNED THEM
			// INTO CODE - the three tools, the flags they were given, the sysroot they compiled
			// against and the configure inputs that selected what was built. Each of those can
			// change the ABI without changing a single source byte.
			// EACH TOOL TWICE: the version line a person reads, and the digest of the binary that
			// actually ran. Two builds of one release are two different compilers, and the
			// difference between them changes code generation without changing a source byte.
			let compiler = identity_value(lines.next()?, b"compiler=")?;
			let compiler_digest = identity_value(lines.next()?, b"compiler-sha256=")?;
			let archiver = identity_value(lines.next()?, b"archiver=")?;
			let archiver_digest = identity_value(lines.next()?, b"archiver-sha256=")?;
			let linker = identity_value(lines.next()?, b"linker=")?;
			let linker_digest = identity_value(lines.next()?, b"linker-sha256=")?;
			let cflags = identity_value(lines.next()?, b"cflags=")?;
			let sysroot = identity_value(lines.next()?, b"sysroot-sha256=")?;
			let configure = identity_value(lines.next()?, b"configure-sha256=")?;
			// WHAT ACTUALLY WENT INTO THE LINK. Everything above says what should produce the
			// objects; this says what did, so a record cannot describe one compile while the
			// artifact beside it is another.
			let objects = identity_value(lines.next()?, b"objects-sha256=")?;
			// THE PATCH SERIES AND THE LICENCE. Both are definite answers even when there is nothing
			// to say - an empty series hashes to the digest of an empty input, and a source this tree
			// wrote is carried under `project` - because a field that may be ABSENT is a field an
			// artifact can be silent about, and silence is what an obligation travels through.
			let patches = identity_value(lines.next()?, b"patches-sha256=")?;
			let licence = identity_value(lines.next()?, b"licence=")?;
			if compiler.is_empty() || archiver.is_empty() || linker.is_empty() || cflags.is_empty() || licence.is_empty() {
				return None;
			}
			if !valid_hex(compiler_digest, 64) || !valid_hex(archiver_digest, 64) || !valid_hex(linker_digest, 64) || !valid_hex(sysroot, 64) || !valid_hex(configure, 64) || !valid_hex(objects, 64) || !valid_hex(patches, 64) {
				return None;
			}
		}
		_ => return None,
	}
	let mut providers: Vec<(String, [u8; 32])> = Vec::new();
	let mut slots: Vec<service_logic::selection::Slot> = Vec::new();
	for line in lines {
		// THE SLOTS FOLLOW THE PROVIDERS AND MAY NOT BE INTERLEAVED. The provider list is checked for
		// strict ascending order, which is what makes a duplicate impossible to express; a slot line
		// in the middle of it would break that reading with no benefit at all.
		if let Some(value) = identity_value(line, b"selection=") {
			if slots.len() >= service_logic::selection::MAX_SLOTS {
				return None;
			}
			// THE RULE ITSELF IS IN `service-logic` and not here, because `services` builds against the
			// freestanding runtime and cannot run a host test: a launch-path rule with no test is a rule
			// the next change does not know it broke. What stays here is the record's shape - where the
			// line sits and what the service does with the result.
			let Ok(slot) = service_logic::selection::parse_slot(value, valid_library_name) else { return None };
			slots.push(slot);
			continue;
		}
		if !slots.is_empty() {
			// A `provider=` line after a slot: see above.
			return None;
		}
		let value = identity_value(line, b"provider=")?;
		let separator = value.iter().position(|byte| *byte == b':')?;
		let provider = core::str::from_utf8(&value[..separator]).ok()?;
		if !valid_identity_name(provider) || providers.len() >= graph_limits::MAX_MODULES || providers.last().is_some_and(|(previous, _)| provider <= previous.as_str()) {
			return None;
		}
		providers.push((String::from(provider), parse_digest(&value[separator + 1..])?));
	}
	Some(Identity { digest: bootproto::sha256::digest(bytes), providers, slots })
}

fn verify_identity(elf: &bootproto::elf::Elf<'_>, kind: &str, artifact: &str) -> Option<Identity> {
	parse_identity(elf.liber_identity_note()?, kind, artifact)
}

// Where a loaded provider's bytes come from. The installed image is mapped from the volume
// and read in place; a registry generation is held as bytes, because there is no file behind
// it. Nothing below this type cares which it is: a generation only reaches here after it has
// been proven to stand in for the installed image.
enum Image {
	Installed(MappedFile),
	Registry(Vec<u8>),
}

impl Image {
	fn bytes(&self) -> &[u8] {
		match self {
			Image::Installed(file) => unsafe { file.bytes() },
			Image::Registry(bytes) => bytes,
		}
	}
}

struct Module {
	name: String,
	image: Image,
	dependencies: Vec<String>,
	// The identity digest of the *installed* image at this name, which is what a consumer's
	// record names whether or not a registry generation is standing in for it. For an installed
	// module it is that module's own digest; for a shadowing generation it is the digest of the
	// image the generation was proven interchangeable with. Keeping the installed digest is what
	// lets the dependency check below stay a plain comparison: the compatibility argument was
	// made once, where both images were in hand, rather than repeated per consumer.
	baseline: [u8; 32],
}

/// Does the authenticated record account for exactly this dependency set?
///
/// EXACT EQUALITY, AND THE SLOTS DO NOT WEAKEN IT. A bound slot is not an append to the record: the
/// provider occupying it was named, by name and by digest, in the record before the launch. So the
/// arithmetic is the same as it always was - the record accounts for every dependency and every
/// dependency is accounted for - with each bound slot consumed exactly once so two dependencies
/// cannot both claim the same declared position.
fn identity_matches_dependencies(identity: &Identity, dependencies: &[String], modules: &[Module], bound: &[(String, usize)]) -> bool {
	// The arithmetic is `service-logic`'s, for the reason the module says; the service's part is to
	// supply what only it can, which is the baseline digest each staged dependency was loaded with.
	let mut staged: Vec<(String, [u8; 32])> = Vec::with_capacity(dependencies.len());
	for dependency in dependencies {
		let Some(module) = modules.iter().find(|module| module.name.as_str() == dependency.as_str()) else { return false };
		staged.push((dependency.clone(), module.baseline));
	}
	service_logic::selection::accounts_for(&identity.providers, bound, &staged)
}

struct Resolver {
	storage: u64,
	// The development registry, or zero. Zeroed for the rest of this resolution as soon as a
	// query goes unanswered: one launch must not pay the answer timeout once per provider
	// because the agent is busy or gone.
	registry: u64,
	modules: Vec<Module>,
	visiting: Vec<String>,
}

impl Resolver {
	fn collect(&mut self, name: &str, depth: usize) -> Result<(), Error> {
		unsafe {
			if self.modules.iter().any(|module| module.name == name) {
				return Ok(());
			}
			if !graph_limits::can_visit(depth, self.modules.len(), self.visiting.iter().any(|visiting| visiting == name)) || !valid_library_name(name) {
				// AND THIS ONE IS NAMED TOO, for the reason the closure below it is: a cycle, a
				// closure deeper than the launch admits, one with more modules than it admits, and a
				// name that is not a library name are four different things an operator would do
				// four different things about, and all four were one silent `false`.
				print(b"loader: ");
				print(name.as_bytes());
				print(b": is not a library name, or the closure is cyclic or larger than a launch admits\n");
				return Err(Error::Invalid);
			}
			self.visiting.push(String::from(name));
			let module = (|| {
				// WHICH STEP REFUSED, SAID, AT EVERY ONE OF THEM. Each step below was a `?` that
				// unwound into one bare "could not start", and this closure has eight of them: a
				// name that is not a provider name, an install path nothing declares, a missing
				// file, an image that does not parse, one that is not a shared object, one whose
				// identity record this loader will not read, a missing dynamic section, and a
				// dependency list it refuses. An operator can act on any of those and on none of
				// "could not start".
				let say = |why: &[u8]| {
					print(b"loader: ");
					print(name.as_bytes());
					print(b": ");
					print(why);
					print(b"\n");
				};
				let Some(stem) = name.strip_suffix(".lslib") else {
					say(b"is not a provider name");
					return Err(Error::Invalid);
				};
				// Name the provider that is missing. Everything below unwinds through `?` into a
				// bare "could not start", which tells a caller nothing about WHICH library the
				// image lacks - and a missing provider is the most likely reason a correctly
				// built program will not start on an incorrectly built image.
				let Some(path) = library_path(name) else {
					print(b"loader: ");
					print(name.as_bytes());
					print(b": no install path is declared for this provider\n");
					return Err(Error::NotFound);
				};
				let installed = match MappedFile::open(self.storage, String::from(path)) {
					Ok(installed) => installed,
					Err(error) => {
						print(b"loader: ");
						print(name.as_bytes());
						print(if error == Error::NotFound { b": provider not found at " } else { b": provider not readable at " });
						print(path.as_bytes());
						print(b"\n");
						return Err(error);
					}
				};
				// The installed image is read first even when a generation will replace it, and
				// that order is the whole of the rule: the digest a consumer's record names is
				// this one, and compatibility is a statement about these two images.
				let Some(installed_elf) = bootproto::elf::Elf::parse(installed.bytes()) else {
					say(b"is not an ELF this loader can parse");
					return Err(Error::Invalid);
				};
				let Some(installed_identity) = verify_identity(&installed_elf, "library", stem) else {
					say(b"carries no identity record this loader accepts");
					return Err(Error::Invalid);
				};
				let baseline = installed_identity.digest;
				drop(installed_elf);
				drop(installed_identity);
				let image = match registry_generation(&mut self.registry, stem) {
					// A generation may stand in for the installed provider only when the written
					// rule says a process that has already resolved against the installed one
					// could not tell the difference. The publication reported the same verdict
					// when it arrived, but the loader decides for itself: the registry holds
					// incompatible generations too, and this is the point where they are refused.
					// Refused, not skipped - loading the installed image instead would run
					// something other than what was published while looking like success.
					Some(shadow) => {
						let compatible = bootproto::compat::decide(installed.bytes(), &shadow).is_compatible();
						drop(installed);
						if !compatible {
							say(b"has a published generation that cannot stand in for the installed provider");
							return Err(Error::Invalid);
						}
						Image::Registry(shadow)
					}
					None => Image::Installed(installed),
				};
				let bytes = image.bytes();
				let Some(elf) = bootproto::elf::Elf::parse(bytes) else {
					say(b"is not an ELF this loader can parse");
					return Err(Error::Invalid);
				};
				if elf.image_type != bootproto::elf::ET_DYN {
					say(b"is not a shared object");
					return Err(Error::Invalid);
				}
				let Some(identity) = verify_identity(&elf, "library", stem) else {
					say(b"carries no identity record this loader accepts");
					return Err(Error::Invalid);
				};
				let Some(Some(dynamic)) = elf.dynamic_info() else {
					say(b"has no dynamic section");
					return Err(Error::Invalid);
				};
				let Some(mut dependencies) = dependencies(&elf, &dynamic) else {
					say(b"has a dependency list this loader refuses");
					return Err(Error::Invalid);
				};
				for dependency in &dependencies {
					self.collect(dependency, depth + 1)?;
				}
				// RESOLUTION HAPPENS BEFORE THE EQUALITY CHECK, which is the whole of the new
				// mechanism. A digest occupying a slot enters none of the ordinary dependency
				// machinery by itself - it would simply make the two sets differ in length and fail
				// the launch - so the slot is bound first, the bound provider joins the effective
				// dependency set and the recursive collection that walks it, and only then are the
				// sets compared.
				//
				// THE CONSUMER NEEDS NO `DT_NEEDED` ENTRY FOR IT, which is the point: it was built
				// against a SET of candidates and not against one of them.
				let bound = self.bind_slots(&identity, &mut dependencies, depth + 1).inspect_err(|_| say(b"declares a selection slot no staged candidate fills"))?;
				if !identity_matches_dependencies(&identity, &dependencies, &self.modules, &bound) {
					// NAMED, LIKE THE TWO ABOVE IT AND FOR THE SAME REASON. A provider whose own
					// record does not match what is installed beside it is the second most likely
					// reason a correctly built program will not start on an incorrectly built image,
					// and it unwound through `?` into a bare refusal that named nothing.
					print(b"loader: ");
					print(name.as_bytes());
					print(b": this provider was built against providers that are not the ones installed\n");
					return Err(Error::Invalid);
				}
				Ok(Module { name: String::from(name), image, dependencies, baseline })
			})();
			self.visiting.pop();
			self.modules.push(module?);
			Ok(())
		}
	}

	/// Bind every declared selection slot, adding each bound provider to `dependencies`.
	///
	/// THE FIRST ADMITTED CANDIDATE THAT IS STAGED AND HAS THE ADMITTED BYTES WINS, and the order is
	/// the consumer's own - it is part of the signed record, so "which one runs" is a decision the
	/// consumer made at build time and an operator may later narrow, never widen. A candidate that is
	/// staged under an admitted name but is NOT the admitted bytes is refused rather than skipped:
	/// silently moving on would let a replaced provider hide behind the next name in the list.
	///
	/// A slot nothing filled is refused with what kept its candidates out, so one that could not be read for a moment
	/// is not reported as one that is not there.
	fn bind_slots(&mut self, identity: &Identity, dependencies: &mut Vec<String>, depth: usize) -> Result<Vec<(String, usize)>, Error> {
		let mut bound: Vec<(String, usize)> = Vec::new();
		for (index, slot) in identity.slots.iter().enumerate() {
			// STAGE IN THE CONSUMER'S OWN ORDER AND STOP AT THE FIRST CANDIDATE THAT IS PRESENT. The
			// decision is `selection::bind`'s; this loop only answers the one question that needs the
			// image, which is whether a name is staged and with what bytes. Staging past the point the
			// decision is made would pull provider images into the closure the launch has no use for.
			let mut staged: Vec<(String, [u8; 32])> = Vec::new();
			let mut refused = Error::NotFound;
			for (name, _) in &slot.admitted {
				if dependencies.iter().any(|held| held.as_str() == name.as_str()) {
					break;
				}
				if let Err(error) = self.collect(name, depth) {
					refused = weightier(refused, error);
					continue;
				}
				let module = self.modules.iter().find(|module| module.name.as_str() == name.as_str()).ok_or(Error::Invalid)?;
				staged.push((name.clone(), module.baseline));
				break;
			}
			let decision = service_logic::selection::bind(slot, dependencies, |name| staged.iter().find(|(held, _)| held.as_str() == name).map(|(_, digest)| *digest));
			let service_logic::selection::Binding::Bind(name) = decision else {
				return Err(if staged.is_empty() { refused } else { Error::Invalid });
			};
			dependencies.push(name.clone());
			bound.push((name, index));
		}
		Ok(bound)
	}

	fn order(&self) -> Option<Vec<String>> {
		let mut order = Vec::with_capacity(self.modules.len());
		while order.len() < self.modules.len() {
			let module = self.modules.iter().filter(|module| !order.iter().any(|name: &String| name == &module.name) && module.dependencies.iter().all(|dependency| order.iter().any(|name| name == dependency))).min_by(|left, right| left.name.cmp(&right.name))?;
			order.push(module.name.clone());
		}
		Some(order)
	}

	unsafe fn load(self, process: u64, order: &[String]) -> Result<(), Error> {
		unsafe {
			for (index, name) in order.iter().enumerate() {
				let module = self.modules.iter().find(|module| &module.name == name).ok_or(Error::Invalid)?;
				let bias = LIBRARY_BASE.checked_add((index as u64).checked_mul(LIBRARY_SLOT_SIZE).unwrap_or(u64::MAX)).ok_or(Error::Invalid)?;
				let loaded = process_load_module(process, module.image.bytes(), bias);
				if loaded < 0 {
					return Err(refusal_of(loaded));
				}
			}
			Ok(())
		}
	}
}

fn valid_library_name(name: &str) -> bool {
	name.strip_suffix(".lslib").is_some_and(valid_identity_name)
}

fn dependencies(elf: &bootproto::elf::Elf<'_>, dynamic: &bootproto::elf::DynamicInfo) -> Option<Vec<String>> {
	let mut dependencies = Vec::new();
	for name in elf.needed_names(dynamic)? {
		if !valid_library_name(name) || dependencies.iter().any(|dependency: &String| dependency == name) {
			return None;
		}
		dependencies.push(String::from(name));
	}
	Some(dependencies)
}

// The processes started so far (in order), the StorageService client the on-disk
// binaries are loaded through, and the init package they fall back to.
//
// The storage client is the loading mechanism - it is not a grantable capability and
// nothing about a launched program's authority passes through it; the policy of what a
// program may reach lives in the front end that drives `launch`. When no storage client
// is wired (early or isolated bring-up), programs are loaded from the built-in package
// instead.
struct Processes<'a> {
	package: Package<'a>,
	storage: u64,
	// The development registry, when there is one. A launch asks it whether it holds a
	// generation of the artifact about to be loaded, and uses those bytes instead.
	//
	// The handle is present on every boot, because it is handed over before anything could
	// know whether an agent will exist. What decides is `registry_armed`: the agent announces
	// itself on this channel when it is given the other end, and until that announcement
	// arrives nothing is asked and every launch reads the volume. Querying an unarmed channel
	// would block this service - the one every launch goes through - against a peer that may
	// never exist, which is a boot that never finishes.
	registry: u64,
	registry_armed: bool,
	started: Vec<Launched>,
	// Launches that exist but have not run, by koid and start token. A pipeline prepares every
	// stage, installs the endpoints between them and then releases them, so that no stage can
	// write into a consumer that has not been given its reader.
	//
	// A token left here is a process that never runs, which is what an abandoned transaction
	// should leave behind: harmless, and reaped with everything else.
	// (owner channel, koid, token). The OWNER is what makes this safe.
	//
	// A prepared launch was keyed by koid alone, and a koid is not a secret - `process.list` returns
	// them. Any client of this shared service could therefore release, and so START, another
	// client's prepared launch: the one step a pipeline builder performs precisely because it wants
	// to decide when the program runs. The channel a request arrived on is the client's identity and
	// `serve_multi` already provides it; it was simply being discarded.
	prepared: Vec<(u64, u64, Spawned)>,
	// The channel the request being dispatched arrived on, set by the serve loop before dispatch.
	// Zero means "no client" - a self-call or a test - which owns nothing and can release nothing.
	client: u64,
	// THE APPLICATIONS DOMAIN, where a launch on the client root lands - see the head of this file.
	apps: u64,
	// Whether the request being dispatched arrived through the supervisor root, set with `client`.
	supervised: bool,
}

// THE APPLICATIONS' FREEZE, for ServiceManager's sleep: the kernel parks every thread of the subtree and answers once
// none runs user code, within its bound. A thaw leaves a job a person stopped stopped.
struct Freezer {
	apps: u64,
}

impl application_freeze::Service for Freezer {
	fn freeze(&mut self) -> Result<(), Error> {
		match domain_freeze(self.apps, true) {
			0 => Ok(()),
			ERR_TIMED_OUT => Err(Error::TimedOut),
			_ => Err(Error::Io),
		}
	}

	fn thaw(&mut self) -> Result<(), Error> {
		if domain_freeze(self.apps, false) == 0 { Ok(()) } else { Err(Error::Io) }
	}
}

// One launched process, and the handle that lets this service find out whether it is still
// running. The record used to be the `ProcessInfo` alone, which is why `ps` listed every
// process the system had ever started: nothing removed an entry, because nothing could tell
// that a process had ended. `launch` transfers its handle to the caller for job control, so
// the handle kept here is a duplicate with READ only - enough for `process_stats` and not
// enough to signal or otherwise act on somebody else's job.
//
// A duplicate keeps the Process object alive after the program exits, which is a zombie of
// exactly one small kernel object and no memory: a process's mappings go with its threads.
// `reap` closes it at the first opportunity anyone asks anything, so the zombie lasts until
// the next launch or the next `ps` rather than until reboot.
struct Launched {
	info: ProcessInfo,
	handle: u64,
	// The Domain this launch runs in, when it was given one of its own. Kept so `accounting`
	// can report what it is holding: a per-launch Domain is invisible to ResourceManager,
	// which reports only the Domains it was handed, so isolation was enforced and could not
	// be observed. It is closed by the same `reap` that closes the process handle, so it
	// still lives exactly as long as what it accounts - handing this handle to an observer
	// instead would keep the Domain alive until that observer learned the process had ended,
	// which is the lifetime problem a Domain-per-launch was created to remove.
	//
	// 0 for a launch that runs in the caller's Domain, which is every launch without a stated
	// memory limit.
	domain: u64,
}

impl<'a> Processes<'a> {
	// Record a launch, having first dropped whatever has ended since the last one. Reaping
	// here as well as in `list` is what bounds the record by the number of live processes
	// rather than by how long the system has been up: a guest nobody runs `ps` on would
	// otherwise accumulate an entry per command exactly as before, just without lying about
	// them when finally asked.
	fn record(&mut self, info: ProcessInfo, handle: u64, domain: u64) {
		self.reap();
		self.started.push(Launched { info, handle, domain });
	}

	// Drop every process that is no longer running, closing the handle that was holding its
	// kernel object. A handle this service could not duplicate (0) is kept rather than
	// guessed about - reporting a live process as gone is the failure this replaced, in the
	// other direction - and `process_stats` returning None means the object is already gone,
	// which is as terminated as it gets.
	fn reap(&mut self) {
		let mut live: Vec<Launched> = Vec::new();
		for entry in core::mem::take(&mut self.started) {
			if entry.handle == 0 {
				live.push(entry);
				continue;
			}
			match process_stats(entry.handle) {
				Some(stats) if stats.state == PROC_STATE_RUNNING => live.push(entry),
				// STOPPED and never finished: it has not STARTED yet.
				//
				// `PROC_STATE_STOPPED` is `live_threads().is_empty()`, which is true of a process
				// whose threads have all exited AND of one whose entry thread has been started but
				// not yet picked up by a scheduler. Reaping on the state alone cannot tell those
				// apart, so a launch recorded microseconds before the next one was dropped on the
				// next one's way in - and `ps` showed one process where two had started.
				//
				// Seen twice: riscv64 2026-08-10 in a run of 208, x86_64 2026-08-09 once in 211 and
				// not on the immediate re-run. The window is general; x86_64 merely hits it less.
				//
				// SEEN AGAIN, x86_64 2026-08-13, and this branch cannot be the reason: it keeps a
				// STOPPED entry, so the one that disappeared reported either an exit status or no
				// stats at all - it had really finished. The immediate re-run of the same tree
				// passed. What that points at is the HARNESS rather than the reap: the child's only
				// reason to live is its bootstrap channel, and whether it has reached the end of it
				// by the time the list request is drained is not something the test controls. The
				// discriminator this branch adds is still right; it is not the whole race, and
				// The sighting is recorded with the allocator's own evidence.
				//
				// `completion_valid` is the discriminator the state does not carry: the kernel sets
				// it from `exit_status()`, which exists only once the process has actually finished.
				// So "not running and no exit status" means not started yet, and the entry stays.
				//
				// This does not leak, and the leak is the reason the obvious fix - remember whether
				// an entry was ever seen RUNNING - was rejected. A launch that FAILS is never
				// recorded at all (`record` runs after `spawn_program` succeeded), a killed process
				// reads `PROC_STATE_FAILED` and is reaped, and a vanished one gives `None`. The only
				// entry kept indefinitely would be a process that never runs and never exits, which
				// is a kernel fault rather than a bookkeeping one - and keeping a live process is
				// the direction this whole function is supposed to err in.
				Some(stats) if stats.state == PROC_STATE_STOPPED && stats.completion_valid == 0 => live.push(entry),
				_ => {
					close(entry.handle);
					// The Domain goes with the process it accounted. The kernel frees it once
					// nothing holds it, and this record was the last holder.
					if entry.domain != 0 {
						close(entry.domain);
					}
				}
			}
		}
		self.started = live;
	}

	// A resource Domain for one launch, and only that one.
	//
	// It used to be one Domain per distinct limit, shared by every launch that asked for the
	// same number, which made the limit an aggregate budget: two concurrent runs of the same
	// tool divided it. The one limit in the system is `imgconv`'s, and it was measured as the
	// whole-Domain peak of a SINGLE run - so the aggregate reading was the one the number was
	// not sized for, and a second concurrent run would have failed inside a budget that looked
	// generous. Per launch, each run gets what was measured.
	//
	// It also makes the Domain the scope of the thing it accounts. The shared ones were created
	// on first use and never released, because there was nothing to release them at: a cache
	// keyed by a number has no idea when the last user is gone. One per launch is handed to the
	// process and forgotten, and the kernel frees it when the process does.
	fn bounded_domain(&mut self, memory_limit: u64) -> Result<u64, Error> {
		let domain = self.new_domain(memory_limit, u64::MAX, u64::MAX);
		if domain < 0 {
			return Err(Error::Again);
		}
		Ok(domain as u64)
	}

	// The same, with all six limits in place before the caller ever sees the Domain.
	//
	// THE RECORD IS VALIDATED BEFORE A DOMAIN EXISTS. A field left at `u64::MAX` is not "no opinion
	// about that one" - it is a limit nobody decided, and the whole point of this record is that a
	// service's footprint is stated. A zero is refused for the five that must admit something: a
	// Domain that may hold no handles cannot open the bootstrap channel it was handed, so the launch
	// would fail later and somewhere else. DMA IS THE EXCEPTION AND ZERO IS ITS ORDINARY VALUE: a
	// service with no device claim has no business addressing a device's memory.
	//
	// THREE LIMITS ARE THE DOMAIN'S BIRTH AND THREE ARE PROPERTIES OF IT, which is the kernel's
	// division and not one this chose. Every property assignment is checked, and a refusal tears the
	// Domain down rather than leaving a half-limited one behind - the caller is answered with a
	// failure, which is the one answer that cannot be mistaken for a service running inside limits
	// it is not inside.
	fn limited_domain(&mut self, limits: &ResourceLimits) -> Result<u64, Error> {
		for finite in [limits.memory, limits.handles, limits.threads, limits.ipc_queue, limits.stack] {
			if finite == 0 || finite == u64::MAX {
				return Err(Error::Invalid);
			}
		}
		if limits.dma == u64::MAX {
			return Err(Error::Invalid);
		}
		let domain = self.new_domain(limits.memory, limits.handles, limits.threads);
		if domain < 0 {
			return Err(Error::Again);
		}
		let domain = domain as u64;
		for (prop, limit) in [(PROP_IPC_QUEUE_LIMIT, limits.ipc_queue), (PROP_STACK_LIMIT, limits.stack), (PROP_DMA_LIMIT, limits.dma)] {
			if domain_set_limit(domain, prop, limit) < 0 {
				close(domain);
				return Err(Error::Invalid);
			}
		}
		Ok(domain)
	}

	// Whether the development agent has announced itself on the registry channel. Checked
	// without blocking, and only until it has: after that the channel is known live.
	fn registry_ready(&mut self) -> bool {
		if self.registry == 0 {
			return false;
		}
		if !self.registry_armed && channel_peek(self.registry) >= 0 {
			let mut buf: [u8; 16] = [0u8; 16];
			if let Received::Message { .. } = recv_blocking(self.registry, &mut buf) {
				self.registry_armed = true;
			}
		}
		self.registry_armed
	}

	// A PER-LAUNCH DOMAIN, a child of the applications Domain for a client's launch and of this service's own for the
	// supervisor's.
	fn new_domain(&self, memory: u64, handles: u64, threads: u64) -> i64 {
		if self.supervised { domain_create(memory, handles, threads) } else { domain_create_in(self.apps, memory, handles, threads) }
	}

	// WHERE A LAUNCH WITH NO DOMAIN OF ITS OWN RUNS: the applications Domain for a client, this service's own - the
	// control plane's - for the supervisor.
	fn home(&self, domain: u64) -> u64 {
		if domain != 0 || self.supervised { domain } else { self.apps }
	}

	// Load program `name` and create a process from it, handing the child `bootstrap` as
	// its bootstrap capability. With a storage client wired, the binary is read from the
	// system volume's manifest-declared path; with none, it comes from the built-in package. Returns the
	// new process handle plus its canonical physical basename, or why nothing came of it: of
	// several candidates' refusals the one that says most about the next try.
	fn spawn_program(&mut self, name: &str, bootstrap: u64, domain: u64) -> Result<(Spawned, String), Error> {
		let domain = self.home(domain);
		if let Some((path, basename)) = executable::explicit_path(name) {
			if self.storage == 0 {
				return Err(Error::NotFound);
			}
			let registry: u64 = if self.registry_ready() { self.registry } else { 0 };
			let spawned = spawn_from_path(self.storage, registry, path, basename, bootstrap, domain)?;
			name_process(spawned.process, basename);
			return Ok((spawned, String::from(basename)));
		}
		let registry: u64 = if self.registry_ready() { self.registry } else { 0 };
		let mut refused = Error::NotFound;
		for artifact in executable::launch_candidates(name).ok_or(Error::Invalid)? {
			let spawned = if self.storage != 0 {
				let logical_name = executable::logical_name(&artifact).ok_or(Error::Invalid)?;
				let path = program_path(logical_name).ok_or(Error::NotFound)?;
				spawn_from_path(self.storage, registry, path, &artifact, bootstrap, domain)
			} else {
				self.package.lookup(artifact.as_bytes()).ok_or(Error::NotFound).and_then(|elf| spawn_program_bytes(self.storage, 0, elf, None, bootstrap, domain))
			};
			match spawned {
				Ok(spawned) => {
					name_process(spawned.process, &artifact);
					return Ok((spawned, artifact));
				}
				Err(error) => refused = weightier(refused, error),
			}
		}
		Err(refused)
	}

	// THE SUPERVISOR IS TOLD WHY, because it decides from that whether to try again. Every other client is told what it
	// always was: a program that did not start is not there.
	fn told(&self, error: Error) -> Error {
		if self.supervised { error } else { Error::NotFound }
	}

	// Load a program for a launch that is to be released later. THE BOOTSTRAP IS THIS SERVICE'S UNTIL THE CHILD HAS IT:
	// closed here on every failure, so that whoever holds the other end sees it end, and never afterwards - the number
	// may by then name something else.
	fn spawn_held(&mut self, name: &str, bootstrap: u64, domain: u64) -> Result<(Spawned, String), Error> {
		self.spawn_program(name, bootstrap, domain).map_err(|error| {
			for handle in [bootstrap, domain] {
				if handle != 0 {
					close(handle);
				}
			}
			self.told(error)
		})
	}
}

// Label the new process with the artifact it was launched as, so a fault message can name it.
// The kernel reads a name out of a staged image's identity note, which covers everything on
// the volume; the static programs in the init package carry no note, and this is the only
// place their name is known. Best effort by design - a process that could not be labelled is
// still a process, and refusing the launch over a label would trade a working system for a
// better log message.
fn name_process(handle: u64, artifact: &str) {
	set_object_name(handle, artifact);
}

// Read one exact `.lsexe` path through the storage client, map its shared buffer,
// create a process from the mapped ELF image, then release the mapping. Returns the new
// process handle. `NotFound` means the artifact is not there, `Invalid` that it was refused.
fn spawn_from_path(storage: u64, mut registry: u64, path: &str, artifact: &str, bootstrap: u64, domain: u64) -> Result<Spawned, Error> {
	unsafe {
		let logical_name = executable::logical_name(artifact).ok_or(Error::Invalid)?;
		// Ask the development registry first. It answers with a generation of exactly this
		// artifact or with nothing, and the name it is asked for is the manifest-resolved one -
		// so a registry generation can shadow a declared artifact and can shadow nothing else.
		// Everything after this point is identical either way: the image is verified against
		// its own identity record and its providers are checked against what that record names,
		// so a shadowing generation earns its launch by the same rules the installed one does.
		//
		// No compatibility rule applies to an executable, and none is missing: that rule exists
		// because a running process has already resolved against a provider, and nothing has
		// resolved against a program that has not started yet.
		if let Some(shadow) = registry_generation(&mut registry, logical_name) {
			return spawn_program_bytes(storage, registry, &shadow, Some(logical_name), bootstrap, domain);
		}
		// SAID HERE AS WELL AS ANSWERED: an artifact that is absent and one that was refused are two different things to
		// do something about, and every client but the supervisor is answered the same for both.
		let main = MappedFile::open(storage, String::from(path)).inspect_err(|error| {
			print(if *error == Error::NotFound { b"ProcessService: no artifact at " } else { b"ProcessService: could not read the artifact at " });
			print(path.as_bytes());
			print(b"\n");
		})?;
		spawn_program_bytes(storage, registry, main.bytes(), Some(logical_name), bootstrap, domain).inspect_err(|_| {
			print(b"ProcessService: the image at ");
			print(path.as_bytes());
			print(b" was refused\n");
		})
	}
}

// Ask the development registry for a generation of `artifact`. None when there is no
// registry, when it holds nothing for that name, or when it does not answer - all of which
// mean the installed artifact is what gets loaded.
//
// The handle is taken by reference and zeroed when the registry does not answer, which ends
// the questioning for the rest of this resolution. One launch reaches this once for the
// program and once per provider in its closure, so an agent that has gone quiet would
// otherwise cost the answer timeout on every one of them. Only this launch's copy is
// zeroed - the silence may be nothing more than an agent busy inside another call.
// How long a launch waits for the registry to answer, in scheduler ticks (100 Hz).
const REGISTRY_ANSWER_TICKS: u64 = 100;

fn registry_generation(registry: &mut u64, artifact: &str) -> Option<Vec<u8>> {
	let handle: u64 = *registry;
	if handle == 0 || artifact.len() > 64 {
		return None;
	}
	// Drop anything already queued before asking. A query whose deadline expired leaves its
	// reply to arrive later, and reading that as the answer to the NEXT query puts this
	// channel permanently one answer behind - every launch then loads what the registry
	// held at the previous launch, which is worse than not resolving at all because it
	// looks like it worked.
	while channel_peek(handle) >= 0 {
		match recv_vec_blocking(handle) {
			ReceivedVec::Closed | ReceivedVec::Failed => {
				*registry = 0;
				return None;
			}
			ReceivedVec::Message { .. } => {}
		}
	}
	// Never block on this send. The registry is a development convenience whose whole
	// contract is that an unanswered end costs a launch nothing, and `send_blocking` breaks
	// that contract the moment the queue fills: an agent that takes queries and answers none
	// stops being ignorable and starts stopping the boot, one launch at a time, until
	// ProcessService is wedged and every service after it never starts. Measured before this
	// was written: on an aarch64 development boot the 42nd query blocked forever and the
	// chain ended at DisplayService, with nothing anywhere saying why.
	//
	// A refused send means the agent is not keeping up, which is the same answer as no
	// generation - so the launch reads the volume, which is what it would have done anyway.
	if !try_send(handle, artifact.as_bytes(), 0) {
		return None;
	}
	// Look before waiting. The agent can answer before this ever reaches the wait, and a
	// wait that is asked to sleep until something arrives has nothing left to wake it when
	// it already has - so a fast answer would time out while sitting in the queue. Bounded
	// even so: an agent that died between announcing itself and this query must not take
	// every later launch down with it.
	let limit: u64 = clock() + REGISTRY_ANSWER_TICKS;
	loop {
		if channel_peek(handle) >= 0 {
			return match recv_vec_blocking(handle) {
				// A replacement agent announcing itself, which can land in the middle of a
				// query because an agent can be restarted at any moment. It is not an answer
				// and must not be read as one: a five-byte image would fail to parse and take
				// the launch down with it. Keep waiting for the real reply instead.
				ReceivedVec::Message { bytes, .. } if bytes == REGISTRY_ANNOUNCEMENT => continue,
				ReceivedVec::Message { bytes, .. } if !bytes.is_empty() => Some(bytes),
				ReceivedVec::Message { .. } => None,
				// Either way there is no answer coming on this channel.
				ReceivedVec::Closed | ReceivedVec::Failed => {
					*registry = 0;
					None
				}
			};
		}
		if clock() >= limit || wait(handle, limit) < 0 {
			*registry = 0;
			return None;
		}
	}
}

fn spawn_program_bytes(storage: u64, registry: u64, bytes: &[u8], expected_identity: Option<&str>, bootstrap: u64, domain: u64) -> Result<Spawned, Error> {
	unsafe {
		let Some(elf) = bootproto::elf::Elf::parse(bytes) else { return Err(Error::Invalid) };
		let Some(dynamic) = elf.dynamic_info() else { return Err(Error::Invalid) };
		let Some(dynamic) = dynamic else {
			// A STATIC EXECUTABLE HAS NO PROVIDERS TO RESOLVE AND STILL HAS AN IDENTITY.
			//
			// This refused one outright whenever an identity was expected, and the expectation is
			// set by every launch that goes through a PATH - which is every service started from the
			// volume. So a statically linked service could not be launched at all: it was spawnable
			// only from the init package, where no identity is asked for. `font_catalogue` is the one
			// such service in this image, and the symptom was the whole boot chain behind it -
			// PermissionManager, ConsoleService, SystemGraphService and the shell - never starting,
			// with `FAILED to start` and no reason, because the refusal is a bare `None` four frames
			// below the supervisor.
			//
			// WHAT THE REFUSAL WAS PROTECTING IS THE IDENTITY CHECK, and the answer is to PERFORM it
			// rather than to refuse the image: a static program carries the same identity note a
			// dynamic one does, and what it does not carry is a dependency closure - which is
			// exactly why there is nothing else to check.
			// AND IT IS NOT ASKED FOR A NOTE IT CANNOT CARRY. The identity note is written by the
			// shared-image pipeline for DYNAMIC artifacts, and the packager records an identity for
			// `dynamic` and `library` rows and for no other kind - so a static executable has none
			// BY CONSTRUCTION. What stands in its place is the volume package: the bytes come from
			// a staged, audited artifact, and there is no dependency closure for a note to bind
			// them to.
			let (process, thread) = spawn_prepared_in(bytes, bootstrap, domain).map_err(refusal_of)?;
			return Ok(Spawned { process, thread });
		};
		let Some(artifact) = expected_identity else { return Err(Error::Invalid) };
		let Some(identity) = verify_identity(&elf, "executable", artifact) else { return Err(Error::Invalid) };
		let Some(mut dependencies) = dependencies(&elf, &dynamic) else { return Err(Error::Invalid) };
		// A CONSUMER WITH NO `DT_NEEDED` EDGES MAY STILL DECLARE A SLOT, and that is the whole shape
		// of this mechanism: it was built against a SET of candidates rather than against one of
		// them, so it names none of them. Taking the static fast path for it would start it with an
		// empty closure and no provider at all.
		if dependencies.is_empty() && identity.slots.is_empty() {
			if !identity_matches_dependencies(&identity, &dependencies, &[], &[]) {
				return Err(Error::Invalid);
			}
			let (process, thread) = spawn_prepared_in(bytes, bootstrap, domain).map_err(refusal_of)?;
			return Ok(Spawned { process, thread });
		}
		if storage == 0 {
			return Err(Error::Invalid);
		}
		// WHICH REFUSAL IT WAS, SAID.
		//
		// This file's own note two screens up says two refusals that looked the same from outside cost
		// a reader the whole boot chain behind them. The same was true of the six below it: a program
		// that does not start prints `the image at ... was refused` and nothing else, and the causes
		// are a library that is not on the volume, a closure that does not resolve, an identity that
		// does not match what was staged, a cycle, and three kernel refusals. An operator cannot act
		// on any of them from that one line, and neither can the person who built the program.
		let refused = |why: &[u8]| {
			print(b"ProcessService: ");
			print(why);
			print(b"\n");
		};
		let mut resolver = Resolver { storage, registry, modules: Vec::new(), visiting: Vec::new() };
		for dependency in &dependencies {
			resolver.collect(dependency, 0).inspect_err(|_| refused(b"a library this program needs is not on the volume, or its own closure does not resolve"))?;
		}
		let bound = resolver.bind_slots(&identity, &mut dependencies, 0).inspect_err(|_| refused(b"a selection slot this program declared has no candidate the volume can satisfy"))?;
		if !identity_matches_dependencies(&identity, &dependencies, &resolver.modules, &bound) {
			refused(b"this program was built against providers that are not the ones on the volume");
			return Err(Error::Invalid);
		}
		let Some(order) = resolver.order() else {
			refused(b"the dependency closure has no load order - a cycle, or deeper than the loader admits");
			return Err(Error::Invalid);
		};
		let process = process_create(domain);
		if process < 0 {
			refused(b"the kernel would not create a process for it");
			return Err(refusal_of(process));
		}
		let process = process as u64;
		if let Err(error) = resolver.load(process, &order) {
			refused(b"a library in its closure could not be mapped into it");
			close(process);
			return Err(error);
		}
		let entry = process_load_main(process, bytes);
		if entry < 0 {
			refused(b"the kernel refused its main image");
			close(process);
			return Err(refusal_of(entry));
		}
		// Prepare rather than start. The decision to run belongs to the caller, because a
		// pipeline must have every stage loaded and wired before ANY of them executes - an
		// early stage that ran now would write into a consumer with no reader yet. Every
		// ordinary launch releases immediately and is unchanged; only a prepared launch holds
		// the token back.
		let thread = process_prepare(process, entry as u64, bootstrap);
		if thread < 0 {
			close(process);
			return Err(refusal_of(thread));
		}
		Ok(Spawned { process, thread: thread as u64 })
	}
}

// A process that has been loaded but has not run: the process itself, and the token that
// starts it. The spawn path returns both because both are results of the same operation -
// carrying the token out of band would leave the two able to disagree about which launch they
// describe.
struct Spawned {
	process: u64,
	// The prepared first thread. Releasing it runs the program; dropping it leaves a process
	// that never does, which is what an abandoned transaction should leave behind.
	thread: u64,
}

impl Spawned {
	// Run it now. Every ordinary launch does this immediately; only a prepared launch holds
	// the token back.
	fn release(self) -> bool {
		process_release(self.thread) >= 0
	}

	// Abandon it: close what this record still holds, leaving nothing running and nothing leaked.
	//
	// `process` IS ZERO FOR A PREPARED LAUNCH. Its process handle is the `task` the reply
	// transfers to the caller, and the transfer CONSUMES the number from this service's table -
	// so a record that went on holding it would close, on cancel, whatever handle the kernel had
	// since handed out under the same number. `hold_prepared` clears it at the moment the task
	// leaves; the thread token is the whole of what a prepared record owns.
	fn abandon(self) {
		close(self.thread);
		if self.process != 0 {
			close(self.process);
		}
	}
}

impl Processes<'_> {
	// Abandon every prepared launch belonging to `client`. Called when its channel closes.
	fn abandon_prepared_of(&mut self, client: u64) {
		let mut index = 0usize;
		while index < self.prepared.len() {
			if self.prepared[index].0 == client {
				let (_, koid, spawned) = self.prepared.remove(index);
				spawned.abandon();
				self.forget(koid);
			} else {
				index += 1;
			}
		}
	}

	// Hold a loaded, stopped program behind the start gate and hand its task out.
	//
	// The record is made before the token is held, so a `cancel` finds something to forget; the
	// task handle is taken OUT of the token before the token is stored, because the reply
	// transfers it and a transferred number must not be closed twice (see `Spawned::abandon`).
	// `domain` is the Domain a bounded launch runs in (0 for the caller's), recorded so `forget`
	// closes it with the record.
	fn hold_prepared(&mut self, spawned: Spawned, artifact: String, domain: u64) -> Result<StartResult, Error> {
		let Some(koid) = (object_info(spawned.process)).map(|i| i.koid) else {
			// A prepared launch nobody can identify could never be released - a process
			// stopped forever. Abandoning it closes both handles, so nothing runs and nothing
			// leaks.
			spawned.abandon();
			if domain != 0 {
				close(domain);
			}
			return Err(Error::Again);
		};
		let info = ProcessInfo { koid, name: artifact };
		let observer: i64 = duplicate(spawned.process, RIGHT_READ);
		if observer <= 0 && self.supervised {
			// A record nothing can be asked through outlives every reap, and the supervisor starts the same program again.
			spawned.abandon();
			if domain != 0 {
				close(domain);
			}
			return Err(Error::Again);
		}
		self.record(info.clone(), if observer > 0 { observer as u64 } else { 0 }, domain);
		let task = spawned.process;
		let mut held = spawned;
		held.process = 0;
		self.prepared.push((self.client, koid, held));
		Ok(StartResult { task, info })
	}

	// Drop this service's OWN record of a launch that never ran.
	//
	// `record` keeps a read duplicate of the process so `list` can report it and `reap` can tell
	// when it ends. For a cancelled launch that duplicate is the last thing holding the kernel
	// object alive - closing the caller's handle and the start token frees neither the address
	// space nor the frames while this one lives. A launch that never started has nothing to report
	// and nothing to reap, so the entry goes with it (IDL-001).
	fn forget(&mut self, koid: u64) {
		let mut index = 0usize;
		while index < self.started.len() {
			if self.started[index].info.koid == koid {
				let entry = self.started.remove(index);
				if entry.handle != 0 {
					close(entry.handle);
				}
				if entry.domain != 0 {
					close(entry.domain);
				}
			} else {
				index += 1;
			}
		}
	}
}

impl<'a> Service for Processes<'a> {
	fn start(&mut self, name: String) -> Result<ProcessInfo, Error> {
		// spawn with no bootstrap capability (phase 1: started processes run
		// unattended), then read back the new process's koid and record it. Unlike `launch`
		// nothing else wants this handle, so it is recorded directly rather than duplicated.
		let (spawned, artifact) = self.spawn_program(&name, 0, 0).map_err(|_| Error::NotFound)?;
		let process = spawned.process;
		spawned.release();
		let koid: u64 = object_info(process).map(|i| i.koid).ok_or(Error::Again)?;
		let info: ProcessInfo = ProcessInfo { koid, name: artifact };
		self.record(info.clone(), process, 0);
		Ok(info)
	}

	fn list(&mut self) -> Result<Vec<ProcessInfo>, Error> {
		self.reap();
		Ok(self.started.iter().map(|p| p.info.clone()).collect())
	}

	// What this service is currently accounting: one budget per live launch that runs in a
	// Domain of its own, named after the program so a reader can tell which run it is. A
	// launch without a stated memory limit runs in the caller's Domain and has nothing of its
	// own to report, so it is absent rather than listed with somebody else's numbers.
	//
	// Values, never handles. Sending the Domain itself would make the receiver its last
	// holder and keep it alive past the process it accounts, which is exactly the lifetime
	// the Domain-per-launch change removed.
	fn accounting(&mut self) -> Result<Vec<Budget>, Error> {
		self.reap();
		let mut budgets: Vec<Budget> = Vec::new();
		for entry in &self.started {
			if entry.domain == 0 {
				continue;
			}
			let Some(stats) = domain_stats(entry.domain) else { continue };
			budgets.push(Budget {
				name: entry.info.name.clone(),
				usage: alloc::vec![
					ResourceUsage { r#type: ResourceType::Memory, used: stats.memory_used, limit: stats.memory_limit },
					ResourceUsage { r#type: ResourceType::Handles, used: stats.handles_used, limit: stats.handles_limit },
					ResourceUsage { r#type: ResourceType::Threads, used: stats.threads_used, limit: stats.threads_limit },
					ResourceUsage { r#type: ResourceType::IpcQueue, used: stats.ipc_used, limit: stats.ipc_limit },
					ResourceUsage { r#type: ResourceType::Dma, used: stats.dma_used, limit: stats.dma_limit },
					ResourceUsage { r#type: ResourceType::Stack, used: stats.stack_used, limit: stats.stack_limit },
				],
			});
		}
		Ok(budgets)
	}

	fn launch(&mut self, name: String, bootstrap: u64) -> Result<StartResult, Error> {
		// spawn with the caller-provided bootstrap channel (the policy front end's end of
		// the new process's bootstrap), then read back the new process's koid. The live
		// process handle is handed back to the caller for job control - so unlike `start`
		// we do not close it here; it is transferred out as the reply's handle.
		let (spawned, artifact) = self.spawn_program(&name, bootstrap, 0).map_err(|_| Error::NotFound)?;
		let process = spawned.process;
		spawned.release();
		let koid: u64 = object_info(process).map(|i| i.koid).ok_or(Error::Again)?;
		let info: ProcessInfo = ProcessInfo { koid, name: artifact };
		let observer: i64 = duplicate(process, RIGHT_READ);
		self.record(info.clone(), if observer > 0 { observer as u64 } else { 0 }, 0);
		Ok(StartResult { task: process, info })
	}

	// Load a program and leave it stopped. Identical to `launch` except that the process has
	// not begun: the start token stays here and `release` queues it. This is what lets a
	// pipeline exist whole before it runs - `a | b` needs b's reader installed before a writes.
	fn launch_prepared(&mut self, name: String, bootstrap: u64) -> Result<StartResult, Error> {
		let (spawned, artifact) = self.spawn_held(&name, bootstrap, 0)?;
		self.hold_prepared(spawned, artifact, 0)
	}

	// The same gate under a Domain of its own: `launch-bounded`'s limit, `launch-prepared`'s
	// hold. This is what lets a bounded tool be granted BEFORE it runs - the live bounded launch
	// started the program first and granted afterwards, which is the one launch shape that could
	// not be rolled back to "it never ran".
	fn launch_prepared_bounded(&mut self, name: String, memory_limit: u64, bootstrap: u64) -> Result<StartResult, Error> {
		let domain = self.bounded_domain(memory_limit).inspect_err(|_| {
			if bootstrap != 0 {
				close(bootstrap);
			}
		})?;
		let (spawned, artifact) = self.spawn_held(&name, bootstrap, domain)?;
		self.hold_prepared(spawned, artifact, domain)
	}

	// The same gate with EVERY limit rather than one, for a program whose footprint is stated in
	// full - which is what a long-running service's is.
	//
	// ONE NUMBER IS WHAT A TOOL NEEDS AND NOT WHAT A SERVICE NEEDS. A tool runs briefly and the
	// resource it could exhaust is memory; the rest are bounded by how little a short life can
	// reach. A service runs for the boot, holds channels to other services, and grows without bound
	// through handles it never closes, threads it keeps creating and queued messages nobody drains -
	// none of which a memory ceiling notices until the machine is already in trouble.
	//
	// EVERY ASSIGNMENT IS CHECKED AND A REFUSED ONE FAILS THE LAUNCH. A Domain created with three of
	// six limits in place is a Domain whose other three are unlimited, and a service running inside
	// one is a service whose stated footprint describes nothing. There is no fallback to an
	// unbounded launch for the same reason: the fallback would be the case nobody notices.
	fn launch_prepared_limited(&mut self, name: String, limits: ResourceLimits, bootstrap: u64) -> Result<StartResult, Error> {
		let domain = self.limited_domain(&limits).inspect_err(|_| {
			if bootstrap != 0 {
				close(bootstrap);
			}
		})?;
		let (spawned, artifact) = self.spawn_held(&name, bootstrap, domain)?;
		self.hold_prepared(spawned, artifact, domain)
	}

	// Start a launch prepared earlier.
	//
	// THREE ANSWERS, because a caller that has granted a program its capabilities needs to know
	// which one it is before it can undo anything:
	//   `Ok(true)`   started - the thread is queued;
	//   `Ok(false)`  a PRE-START REFUSAL - no pending launch of this caller's by that koid (already
	//                released, never prepared, cancelled, or somebody else's). Nothing changed,
	//                nothing ran, and there is no record to cancel;
	//   `Err(..)`    a POST-REMOVAL START FAILURE - the token was taken out of the prepared list and
	//                the kernel refused to queue the thread. The token is spent either way
	//                (`process_release` closes it), so the launch cannot be cancelled afterwards;
	//                this service forgets the record and its Domain HERE, synchronously, which is
	//                the only place that can. Nothing is running: a thread that failed to start
	//                never ran.
	// These used to collapse into one `false`, and the front end could not tell a refusal it
	// should cancel from a failure it could not.
	fn release(&mut self, koid: u64) -> Result<bool, Error> {
		// ITS OWN CLIENT'S, or nobody's. A koid names a prepared launch and proves nothing about who
		// prepared it; matching the owner too is what stops one client starting another's program.
		// A client that names a koid it does not own gets the same answer as one naming a koid that
		// does not exist - the truth from where it stands, and no evidence that the koid is real.
		let Some(index) = self.prepared.iter().position(|(owner, pending, _)| *pending == koid && *owner == self.client) else {
			return Ok(false);
		};
		let (_, _, spawned) = self.prepared.remove(index);
		if spawned.release() {
			return Ok(true);
		}
		self.forget(koid);
		Err(Error::Invalid)
	}

	// The other end of `release`: drop a prepared launch and tear the loaded process down.
	//
	// Without this the only ways out of a prepared launch were to start it or to leave it, and
	// leaving it means a process that is loaded, stopped, holding its Domain and its bootstrap
	// channel, forever - which is what PermissionManager's early returns produced whenever a
	// pipeline failed to assemble (IDL-001). `false` is "no such prepared launch of yours", the
	// same answer `release` gives and for the same reason.
	fn cancel(&mut self, koid: u64) -> Result<bool, Error> {
		let Some(index) = self.prepared.iter().position(|(owner, pending, _)| *pending == koid && *owner == self.client) else {
			return Ok(false);
		};
		let (_, _, spawned) = self.prepared.remove(index);
		spawned.abandon();
		self.forget(koid);
		Ok(true)
	}

	// Start a whole prepared pipeline, or none of it.
	//
	// EVERY TOKEN IS CHECKED BEFORE ANY THREAD IS QUEUED, and that ordering is the entire primitive.
	// `security.run-pipeline` promises that a failure at any stage starts none of them, and a caller
	// releasing one koid at a time cannot keep it: past the first release a stage may already have
	// written, sent or printed, so telling it to stop is not the same as it never having run. The
	// broker had no way to ask for the group as a unit, which is why the promise was false exactly
	// when it mattered.
	//
	// A koid this client does not own, one that was never prepared, one already released, and the
	// same koid named twice all answer `false` with nothing started - the same answer `release`
	// gives for a koid it cannot use, and for the same reason: a caller learns that its request was
	// refused and nothing about whose koid it named.
	fn release_group(&mut self, koids: Vec<u64>) -> Result<bool, Error> {
		if koids.is_empty() {
			return Ok(false);
		}
		let mut indices: Vec<usize> = Vec::new();
		for koid in &koids {
			let Some(index) = self.prepared.iter().position(|(owner, pending, _)| pending == koid && *owner == self.client) else {
				return Ok(false);
			};
			// The same koid twice would resolve to one prepared launch and release it once while the
			// caller believes two stages started.
			if indices.contains(&index) {
				return Ok(false);
			}
			indices.push(index);
		}
		// Taken high index first so the ones not yet removed keep their positions.
		indices.sort_unstable();
		let mut ready: Vec<(u64, Spawned)> = Vec::new();
		for index in indices.iter().rev() {
			let (_, koid, spawned) = self.prepared.remove(*index);
			ready.push((koid, spawned));
		}
		// PAST HERE IT IS NOT A POLICY DECISION ANY MORE. Queueing a thread that already exists is a
		// local operation; if one refuses, the group is half-started and no answer this returns can
		// make that untrue, so it is reported as a fault rather than as a refusal a caller could
		// mistake for "nothing happened".
		//
		// A MEMBER THAT FAILED TO START IS FORGOTTEN HERE, the way a single failed release is: its
		// token is spent, so nothing can cancel it later, and a record kept for a process that never
		// ran would be reported by `list` until the next reap noticed it had no thread. The members
		// that DID start keep their records - they are running, and the caller's group handle is what
		// ends them.
		let mut queued = true;
		for (koid, spawned) in ready {
			if !spawned.release() {
				self.forget(koid);
				queued = false;
			}
		}
		if queued { Ok(true) } else { Err(Error::Invalid) }
	}

	fn launch_bounded(&mut self, name: String, memory_limit: u64, bootstrap: u64) -> Result<StartResult, Error> {
		let domain = self.bounded_domain(memory_limit)?;
		let started = self.spawn_program(&name, bootstrap, domain);
		// The Domain was made for this one process, and the handle is kept only so
		// `accounting` can read its counters. A process holds its own Domain, so the kernel
		// frees it when the process ends whatever this service does; what the handle changes
		// is that the freeing waits for the next reap, which is the same bargain the process
		// handle already makes. A launch that never started keeps nothing.
		let Ok((spawned, artifact)) = started else {
			close(domain);
			return Err(Error::NotFound);
		};
		let process = spawned.process;
		spawned.release();
		let koid = object_info(process).map(|info| info.koid).ok_or(Error::Again)?;
		let info = ProcessInfo { koid, name: artifact };
		let observer: i64 = duplicate(process, RIGHT_READ);
		self.record(info.clone(), if observer > 0 { observer as u64 } else { 0 }, domain);
		Ok(StartResult { task: process, info })
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn __user_main(bootstrap: u64) -> ! {
	let mut buf: [u8; 256] = [0u8; 256];

	// 1. receive the init package shared buffer (the bring-up fallback source) and map it.
	let (_pkg_handle, archive): (u64, &[u8]) = unsafe { recv_package(bootstrap, &mut buf) }.unwrap_or_else(|(class, why)| fail_bootstrap(bootstrap, class, b"package", why));
	let package: Package = Package::parse(archive).unwrap_or_else(|| fail_bootstrap(bootstrap, FailureClass::Permanent, b"package", b"init package malformed"));

	// 2. receive the StorageService client the on-disk binaries are loaded through. A 0
	//    handle (no client wired, e.g. an isolated bring-up) leaves us loading from the
	//    package instead.
	let storage: u64 = recv_tagged(bootstrap, &mut buf, b"STORAGE").unwrap_or(0);

	// 2b. receive the development registry channel. Handed over even when nothing will ever
	//     answer on it, so this service never has to learn about a capability arriving after
	//     it started serving; an unanswered end simply means every launch reads the volume.
	let registry: u64 = recv_tagged(bootstrap, &mut buf, b"REGISTRY").unwrap_or(0);

	// 3. wait for the serve channel clients reach us on, and the supervisor's beside it.
	let service: u64 = require_tagged(bootstrap, &mut buf, b"SERVE");
	let supervise: u64 = require_tagged(bootstrap, &mut buf, b"SUPERVISE");
	// THE APPLICATIONS DOMAIN, a child of this service's own: unlimited, since each launch that is bounded is bounded by a
	// Domain of its own beneath it.
	let apps: i64 = domain_create(u64::MAX, u64::MAX, u64::MAX);
	if apps < 0 {
		fail_bootstrap(bootstrap, FailureClass::Transient, b"applications", b"the applications Domain could not be created");
	}

	// 4. report in to the supervisor that started us.
	{
		send_blocking(bootstrap, b"ProcessService: online", 0);
	}

	// 5. serve generated start/list requests until the client side closes.
	let mut procs: Processes = Processes { package, storage, registry, registry_armed: false, started: Vec::new(), prepared: Vec::new(), client: 0, apps: apps as u64, supervised: false };
	let mut request: [u8; 256] = [0u8; 256];
	let mut reply: [u8; 4096] = [0u8; 4096];
	serve_multi_rooted(&[service, supervise], &mut request, &mut reply, |origin, chan, req, handle, out, reply_handle| -> Option<usize> {
		// The client's identity, carried into the dispatch that cannot take an extra argument:
		// the generated trait's shape is fixed, and the serve loop is the only place that knows
		// which channel a request arrived on.
		procs.client = chan;
		procs.supervised = origin == 1;
		// THE FREEZE, on the supervisor root alone: a client's frame with these numbers is one the process contract does
		// not carry, and is answered as such below.
		if procs.supervised && req.len() >= 2 && matches!(u16::from_le_bytes([req[0], req[1]]), application_freeze::OP_FREEZE | application_freeze::OP_THAW) {
			return application_freeze::dispatch(&mut Freezer { apps: procs.apps }, req, handle, out, reply_handle);
		}
		// A CLIENT THAT SIMPLY GOES (IDL-001). `serve_multi` synthesises this when a client's
		// channel closes; everything that client prepared and never released is abandoned here,
		// which is the difference between a transaction that was dropped and a process loaded,
		// stopped and holding its Domain for the life of the system.
		if req.len() == 2 && u16::from_le_bytes([req[0], req[1]]) == abi::DISCONNECT_OP {
			procs.abandon_prepared_of(chan);
			return None;
		}
		process::dispatch(&mut procs, req, handle, out, reply_handle)
	});
	exit();
}
