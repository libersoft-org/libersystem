// The check catalog: everything the planner can emit, and the variants each of those has.
//
// It covers EVERY executable planner item without exception - builds, host suites, gates,
// conformance runs, kernel tests and the development checks. Builds are in it for the same reason
// as everything else: `build.kernel / riscv64 / host / test` is something the planner emits, and
// the invariant is that the planner emits nothing outside the catalog.
//
// What a build detects is a compile failure, so its `covers` is the set of components it compiles.
//
// The catalog is also the answer to "which keys exist at all". Tests are compiled per target and
// the counts differ - 205 on x86_64, 196 on aarch64 - so a bound keyed on (test, architecture)
// without this reports the missing pairs as permanently stale and chases combinations that cannot
// exist. Applicability cannot be read off a path either: `cfg(target_arch)` gating is scattered
// through `test_suites/kernel.rs`, `hardware.rs` and `sched/tests.rs`, not confined to the arch
// trees. It has to come from what actually compiles.

use crate::crates::Crate;
use crate::graph::Graph;
use crate::registry::{ARCHITECTURES, Registry};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckKind {
	Build,
	HostSuite,
	Gate,
	Conformance,
	KernelTest,
	DevCheck,
	// A guest step chosen by the STATE of a target rather than by what it covers.
	//
	// Two of them, and they exist because a booted target with no selected test used to be lowered
	// into a step carrying NO KEYS - which `record_step` returns on, so the largest item in a driver
	// plan was invisible to the estimator that ordered it, permanently and by construction. A step
	// that runs tests and discharges nothing is the one shape this model may not emit.
	//
	// `select` never picks these: their reason is "this target is booted and nothing else answers
	// for it", which is a fact about the plan and not about coverage, so the planner adds them after
	// the ordinary selection has run.
	GuestFallback,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Environment {
	#[serde(rename = "host")]
	Host,
	#[serde(rename = "test-guest")]
	TestGuest,
	#[serde(rename = "dev-guest")]
	DevGuest,
}

impl Environment {
	pub fn as_str(&self) -> &'static str {
		match self {
			Environment::Host => "host",
			Environment::TestGuest => "test-guest",
			Environment::DevGuest => "dev-guest",
		}
	}

	// The inverse, for reading a key back out of a shadow log. Exhaustive against `as_str` so the
	// two cannot drift: a name this does not know is not silently mapped to a default.
	pub fn from_str(text: &str) -> Option<Environment> {
		match text {
			"host" => Some(Environment::Host),
			"test-guest" => Some(Environment::TestGuest),
			"dev-guest" => Some(Environment::DevGuest),
			_ => None,
		}
	}
}

// One runnable thing. `architecture` is "host" for work that is not per target.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Variant {
	pub architecture: String,
	pub environment: Environment,
	pub configuration: String,
}

// THE CLOSED CLASS OF A ROW, from which the release obligation is DERIVED. A concrete required
// profile, an umbrella name, a fallback row and a producer are distinguishable by data rather than
// by convention: deleting one row cannot quietly shrink the obligation, because the obligation is
// a property of the class and a frozen key list (`release-required.toml`) is compared against the
// derived set exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckClass {
	// A build part on a target: release-required.
	Build,
	// A crate's host suite in one configuration: release-required.
	HostSuite,
	// A concrete gate (one profile, one command): release-required.
	Profile,
	// An umbrella over several profiles, kept for a person: never required, never a planner step.
	Umbrella,
	// A guest step chosen by a target's state: never required.
	Fallback,
	// The whole kernel suite on one target, which the release boots: release-required, and it
	// discharges every kernel test key of that target.
	WholeSuite,
	// One kernel test: covered by the whole suite, never required on its own.
	KernelTest,
	// An image conformance suite: release-required.
	Conformance,
	// A check that needs the development guest: release-required, with the lifecycle rows as its
	// prerequisites.
	DevCheck,
	// A step that BUILDS an artifact another row consumes - an image, the development instance:
	// release-required whenever a required row names its product.
	Producer,
}

impl CheckClass {
	pub fn release_required(self) -> bool {
		match self {
			CheckClass::Build | CheckClass::HostSuite | CheckClass::Profile | CheckClass::WholeSuite | CheckClass::Conformance | CheckClass::DevCheck | CheckClass::Producer => true,
			CheckClass::Umbrella | CheckClass::Fallback | CheckClass::KernelTest => false,
		}
	}

	pub fn as_str(self) -> &'static str {
		match self {
			CheckClass::Build => "build",
			CheckClass::HostSuite => "host-suite",
			CheckClass::Profile => "profile",
			CheckClass::Umbrella => "umbrella",
			CheckClass::Fallback => "fallback",
			CheckClass::WholeSuite => "whole-suite",
			CheckClass::KernelTest => "kernel-test",
			CheckClass::Conformance => "conformance",
			CheckClass::DevCheck => "dev-check",
			CheckClass::Producer => "producer",
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Check {
	pub id: String,
	pub kind: CheckKind,
	pub covers: Vec<String>,
	pub variants: Vec<Variant>,
	// How the runner invokes it. Kept in the catalog so the plan is executable rather than a
	// description of one.
	pub command: String,
	pub class: CheckClass,
	// Derived from the class - see `CheckClass::release_required` - and carried so a consumer
	// reading the JSON does not have to know the derivation.
	pub release_required: bool,
	// Check ids that must have run, in this run, before this one: the producers of its inputs.
	#[serde(default)]
	pub prerequisites: Vec<String>,
	// Artifact ids this row consumes, produced by the rows in `prerequisites`.
	#[serde(default)]
	pub inputs: Vec<String>,
	// Artifact ids this row produces.
	#[serde(default)]
	pub produces: Vec<String>,
	// What the row must publish: `envelope` always; `result-log`, `guest-log` where a guest boots.
	#[serde(default)]
	pub evidence: Vec<String>,
}

impl Check {
	fn classified(id: String, kind: CheckKind, covers: Vec<String>, variants: Vec<Variant>, command: String, class: CheckClass) -> Check {
		Check { id, kind, covers, variants, command, class, release_required: class.release_required(), prerequisites: Vec::new(), inputs: Vec::new(), produces: Vec::new(), evidence: vec![String::from("envelope")] }
	}

	// The fully qualified keys of this row: one per variant.
	pub fn keys(&self) -> Vec<crate::plan::PlanItemKey> {
		self.variants.iter().map(|variant| crate::plan::PlanItemKey { check: self.id.clone(), architecture: variant.architecture.clone(), environment: variant.environment.clone(), configuration: variant.configuration.clone() }).collect()
	}
}

// THE SHIPPING IMAGES ARE BUILT WORK, NOT FOUND WORK: each construction the mandatory gates consume
// is a producer row with a key of its own, and the gates that read one name it as a prerequisite.
// `(id, command, artifact, volume)`.
//
// AND THE BOOTABLE VOLUME EACH LEAVES IN THE STAGING: `image.sh` rebuilds the shared
// `system-volume-bootable-x86_64.img` signed for its medium's DMA mode on the way to the medium, and
// a gate that assembles a medium of its own from that volume consumes it - `perf-anchor`, whose
// direct `qemu-run.sh` boot pairs it with an `enforcing-required` medium and had no declared producer
// for it.
//
// THE DEVELOPMENT IMAGE IN THE DEVELOPMENT PROFILE, as the lab builds it: `image.sh` builds in its
// caller's profile, and the development image of a shipping staging lacks every development-only
// program the instance needs.
pub const IMAGE_PRODUCERS: [(&str, &str, &str, &str); 3] = [
	("image.libersystem-iso", "./image.sh --format iso --dma-mode enforcing-required", "artifact:libersystem.iso", "artifact:system-volume-bootable-x86_64.enforcing-required"),
	("image.libersystem-no-iommu-iso", "./image.sh --format iso --dma-mode no-iommu", "artifact:libersystem-no-iommu.iso", "artifact:system-volume-bootable-x86_64.no-iommu"),
	("image.libersystem-dev-iso", "LIBER_DEVELOPMENT=1 ./image.sh --format iso --dma-mode harness", "artifact:libersystem-dev.iso", "artifact:system-volume-bootable-x86_64.harness"),
];

// Which gates consume which image. A gate not listed here reads no shipping image.
//
// A gate that ASSEMBLES the media it boots is its own producer and is not listed: `dma-mode-x86_64`
// builds all three images because its subject is the signed field each assembly freezes,
// `rollback-floor-x86_64` builds four media at three generations, and `qemu-virtio-iommu-x86_64`
// assembles the degraded image itself after its traffic phase. What they CONSUME from the release
// run is the shipping image the traffic half boots, and only that.
//
// HELD TO THE SCRIPTS: a gate whose scripts read a run's image (`evidence_image`) is listed with it.
// `verify-evidence` was not, and ran before the shipping image's producer in the sealed release of
// 2026-11-01, where it found no image; the order had hidden it before.
pub const GATE_IMAGE_INPUTS: [(&str, &[&str]); 5] = [
	("secure-boot", &["artifact:libersystem.iso"]),
	("signed-boot", &["artifact:libersystem.iso"]),
	("qemu-virtio-iommu-x86_64", &["artifact:libersystem.iso"]),
	("verify-evidence", &["artifact:libersystem.iso"]),
	("perf-anchor", &["artifact:system-volume-bootable-x86_64.enforcing-required"]),
];

// THE DEVELOPMENT GUEST HAS A RUNNABLE LIFECYCLE. One self-contained producer row owns setup,
// build, the immutable image, boot, readiness and teardown; the development checks name it as
// their prerequisite instead of depending on a guest a person happened to leave running.
pub const DEV_LIFECYCLE_PRODUCER: (&str, &str, &str) = ("dev.lifecycle", "./check.sh --gate development-lifecycle", "artifact:development-instance");

#[derive(Clone, Debug, Default, Serialize)]
pub struct Catalog {
	pub checks: Vec<Check>,
}

// The parts `./build.sh --part` accepts, and what each of them compiles. A build is per
// architecture and its configuration is the shipping one, because that is the build being checked.
pub(crate) const BUILD_PARTS: [&str; 7] = ["sdk", "libs", "user", "kernel", "loader", "packages", "volume"];

// The image conformance suites, mirroring check.sh's FORMATS. They are host work over external
// tool recipes and do not vary by target.
const CONFORMANCE_FORMATS: [&str; 11] = ["bmp", "gif", "ico", "icns", "jpeg", "pcx", "png", "ppm", "qoi", "tga", "webp"];

// The gates check.sh runs, and the component each one is about. A gate whose subject cannot be
// named belongs to the harness, which every guest run depends on anyway.
//
// This list and check.sh's must agree, and `verify-model check` compares them by reading check.sh
// rather than trusting that they do: a gate added there and not here would never be selected by a
// change to its subject, which is a false green of exactly the kind this milestone exists to close.
// GATES THAT READ WHAT A GUEST RUN WROTE, and therefore cannot run before one.
//
// `capability-trace` compares the newest x86_64 capability trace against the kernel binary beside
// it, and the trace is produced by the kernel suite. A full run builds first, which makes every
// existing trace older than the binary - so ordered before the guest steps this gate cannot pass on
// a clean tree however fresh the trace was when the run started. Measured twice on 2026-08-28, the
// second time with a trace confirmed green minutes earlier.
//
// A LIST RATHER THAN A GUESS. Nothing in a gate's command line says it consumes a guest's output,
// and inferring it from "the script mentions a log" would catch the ones that write their own.
pub const GATES_AFTER_A_GUEST: [&str; 1] = ["capability-trace"];

// THE CHECKS THAT READ THE BUILT TEST KERNELS. The planner's own tests plan real changes over the real tree, and the
// model enumerates a target's tests from the newest test kernel built for it (`kerneltests.rs`), which only a kernel
// suite compiles; with none, every plan is FULL and those tests fail. The tree always had one from an earlier run, and
// a sealed release built from nothing had none: all three failed in the first one. So each waits for every kernel suite
// of its plan (`commands.rs`).
pub const CHECKS_THAT_READ_THE_TEST_KERNELS: [&str; 3] = ["host.verify-model", "gate.verify-model-tests", "gate.host-tests"];

const GATES: [(&str, &str); 204] = [
	("development-gate", "harness.tools"),
	// No unreachable body in the compiled architecture surface. Its subject is the
	// kernel, so a kernel change selects it - which is what makes it a rule rather than a list.
	("arch-surface", "kernel"),
	// Every named interrupt and SMP profile, booted. Its subject is the architecture bring-up the
	// profiles exercise, so a kernel change selects it - and it is slow, because two of the three
	// ports are emulated here.
	("qemu-arch-profiles", "kernel"),
	// A machine with more cores than the kernel holds boots on the supported count, says what it
	// parked, and retires nothing. Its subject is the kernel, because what it proves is the bring-up
	// cap and the shootdown that depends on it - and it boots one guest, so it is not a fast gate.
	("smp-core-cap", "kernel"),
	// The harness anchor is published to the harness and to nobody else. Its subject is the kernel:
	// the emission is in `boot_main` and the condition is an arch `boot_profile`, so a kernel change
	// is what can break it - and it boots two guests, so it is not a fast gate.
	("perf-anchor", "kernel"),
	// Every gate that boots a guest reads the logs that guest named, rather than the newest file in
	// a shared directory. Its subject is the harness: the rule is about how a gate finds its
	// evidence, and it reads source, so it costs milliseconds and every harness change selects it.
	("gate-result-logs", "harness.tools"),
	// Every kernel test id a gate names is one the tree still declares. Its subject is the KERNEL,
	// because a rename in the test suite is what breaks it and a kernel change is what carries one -
	// the gate scripts themselves rot only when the tests under them move.
	("gate-oracles", "kernel"),
	// Every staged driver and service has a test that names it, or a written reason why it has none.
	// Its subject is the manifest, because what it enumerates is what the manifest stages: adding a
	// driver there is what makes this ask a new question.
	("component-oracles", "manifest"),
	// ONE KEY PER PROFILE. `qemu-arch-profiles` runs them all in one step, which is one duration
	// divided evenly - and `record_step` divides evenly, so every per-profile cost on disk was
	// an artefact of the batching. These are the same profiles as separately schedulable
	// steps, each with its own measured cost, which is what a cheapest-first order needs before it
	// can be trusted. The umbrella stays for a person who wants all of them in one command.
	("arch-profile-aarch64-gicv2-1", "kernel"),
	("arch-profile-aarch64-gicv2-4", "kernel"),
	("arch-profile-aarch64-gicv3-1", "kernel"),
	("arch-profile-aarch64-gicv3-4", "kernel"),
	("arch-profile-aarch64-gicv3-its-1", "kernel"),
	("arch-profile-aarch64-gicv3-its-4", "kernel"),
	// THE DEVICE-MSI CHECKPOINT ROW, which is not a discovery profile: it boots the ITS machine
	// through firmware, because the volume package a real driver's artifact is read from is what a
	// direct boot does not carry. Its subject is still the kernel - the delivery path it asserts on
	// is the GIC's acknowledge handler and the teardown is the claim release.
	("arch-profile-aarch64-gicv3-its-device-4", "kernel"),
	// The single-node UEFI regression rows. Not discovery evidence and not a no-DT boot: what they
	// carry is the loader path, and that a boot WITH a tree does not reach the static descriptor.
	("arch-profile-aarch64-uefi-1", "kernel"),
	("arch-profile-riscv64-aia-1", "kernel"),
	("arch-profile-riscv64-aia-4", "kernel"),
	("arch-profile-riscv64-uefi-1", "kernel"),
	// The positive no-device-tree rows: a loader built to withhold the firmware's tree, so the
	// kernel selects the static descriptor its named profile authorises.
	("arch-profile-aarch64-no-dt-1", "kernel"),
	("arch-profile-riscv64-no-dt-1", "kernel"),
	// The same treeless rows with the DMA-mode record withheld: the boot must refuse.
	("arch-profile-aarch64-no-dt-absent-1", "kernel"),
	("arch-profile-riscv64-no-dt-absent-1", "kernel"),
	// The staged tree's provider chains, and the eight ways the check that reads them can be given
	// input it cannot read. Its subject is what the build stages, so a userspace change selects it.
	("staged-consistency", "userspace.build"),
	// The system volume's two shapes are two artifacts, built in both orders. Its subject is what
	// the build produces rather than what any component contains - one name for a volume with a
	// kernel and a volume without one meant whichever command ran last decided what every consumer
	// read - so a change to what the build stages is what selects it.
	("build-order", "userspace.build"),
	// The capability transfer model. Its subject is the handle and channel state
	// machines, so a kernel change selects it - the specification is a model OF that code, and a
	// change to it that the model no longer describes is exactly what this is for.
	("capability-model", "kernel"),
	("capability-trace", "kernel"),
	("virtio-iommu-protocol", "dma"),
	// THE NUMA UMBRELLA AND ITS THREE PROFILES, exactly as `qemu-arch-profiles` above: the umbrella
	// stays runnable by name and is never selected, and the three profiles carry the keys.
	//
	// One step meant one duration divided three ways, with an x86_64 KVM boot and two emulated ones
	// averaged together, and the outer `--jobs` could not schedule them against each other at all.
	("qemu-numa", "kernel"),
	("numa-profile-x86_64", "kernel"),
	("numa-profile-aarch64", "kernel"),
	("numa-profile-riscv64", "kernel"),
	("qemu-virtio-iommu-x86_64", "kernel"),
	// THE DMA MODE. The carrier's format is host work over the harness producer and the two
	// consumer crates, so it belongs to the harness and every change selects it. The boot gates'
	// subject is the kernel's admission decision and the loader's hand-off, so a kernel change
	// selects them - and they boot guests, x86_64 under KVM and the two ports emulated.
	// The IPv6 layer against a controllable peer. Its subject is the network service and the pure
	// layer under it, so a userspace change selects it; it boots three guests, each with a scripted
	// far end of the wire, which is the only way that layer's behaviour is an oracle rather than an
	// assertion about a code path.
	("ipv6-peer", "userspace.build"),
	// The selection slot, end to end. Its subject is ProcessService's launch path, the identity
	// record that carries the candidates and the foreign artifact that fills the slot - a userspace
	// change selects it, and it boots a guest because a bound slot is only visible from inside one.
	("icd-selection", "userspace.build"),
	// THE BLUETOOTH HOST STACK, end to end, against the in-guest fixture: pairing, a durable bond, a
	// moving cursor, a restart and a cold reboot of the same disk. Its subject is the stack, the bond
	// store, the supervisor's restart ladder and the input service's slot - a userspace change selects
	// it - and it boots a development image twice because the fixture is development-only and a cold
	// reboot is two boots.
	("bluetooth-service", "userspace.build"),
	("bluetooth-classic", "userspace.build"),
	("bluetooth-codecs", "userspace.build"),
	("bluetooth-independent", "userspace.build"),
	("bluetooth-input", "userspace.build"),
	("bluetooth-le", "userspace.build"),
	("bluetooth-audio", "userspace.build"),
	("bluetooth-transfer", "userspace.build"),
	("bluetooth-le-audio", "userspace.build"),
	// AUDIOSERVICE'S DEVICE MODEL on the lab machine: two providers at boot, a third hot-plugged under a playing stream.
	("audio-routing", "userspace.build"),
	// POWERSERVICE, against the in-guest power fixture's HID-shaped and ACPI-shaped providers: canonical
	// units, the read, control and publication boundaries, subscriptions that coalesce and close as
	// stated, a withheld control reply, and a restart. Its subject is the service, the conversion leaf,
	// the protocol and the provider and grant plumbing - a userspace change selects it - and it boots
	// a development image because the fixture is development-only.
	("power-service", "userspace.build"),
	// AND A REAL HID PRODUCER THROUGH IT: a USB UPS the host builds (the gadget kind `ups`), bound by the xHCI
	// driver's HID Power Device class and read and driven through PowerService by a live client. Its subject is the
	// class, the service and the control path - a userspace change selects it - and it boots a development guest.
	("power-ups", "userspace.build"),
	// DISPLAY BRIGHTNESS THROUGH A REAL USB MONITOR the host builds (the gadget kind `monitor`): the xHCI driver's monitor
	// class, DisplayService's join, set and floor, the brightness policy's control, settings and automatic brightness,
	// and its restart. Its subject is the class, the services and the tool's path - a userspace change selects it - and
	// it boots a development guest.
	("brightness-usb", "userspace.build"),
	// AND THROUGH THE FIRMWARE, on the ACPI fixture: the boot framebuffer's decoder, the panel's join by its adapter,
	// `_DOS`, the hotkey notifications, the keypad, automatic brightness through `_ALR` and a restore across a reset. Its
	// subject is the kernel's decoder, the two ACPI drivers and the services above them, and it boots a development guest.
	("brightness-acpi", "kernel"),
	("brightness-acpi-no-dos", "kernel"),
	// IPMI, on development guests: the five system interfaces against QEMU's simulated BMCs, a pair, the harness BMC and
	// its hostile modes, malformed records and an orderly reboot. Its subject is the transports, the driver, the BMC
	// service and the tool - a userspace change selects it - and it boots guests.
	("ipmi", "userspace.build"),
	// The harness BMC's own encodings and framing, on the host.
	("ipmi-harness", "harness.tools"),
	// The BMC's administrative actions through the protected screen, cold: the tool, AdminService's path and the
	// driver's executors - a userspace change selects it - and it boots development images through the keyboard.
	("qemu-ipmi-admin", "userspace.build"),
	// USB Type-C over UCSI on development guests: the `ucsi-acpi` driver, TypeCService and the tool against the fixture's
	// harness PPM - a userspace change selects it - and it boots guests.
	("typec-ucsi", "userspace.build"),
	// The harness PPM's own answers and discipline checks, on the host.
	("ucsi-ppm", "harness.tools"),
	// A port controller's Power Delivery sink on a development guest: the `tcpci` driver and its engine against the
	// backend's controller and source partner - a userspace change selects it - and it boots a guest.
	("typec-tcpci", "userspace.build"),
	("typec-tcpci-aarch64", "userspace.build"),
	("typec-tcpci-riscv64", "userspace.build"),
	// SMARTCARDSERVICE, against the in-guest smart-card fixture: reader-scoped grants, the PIV allowlist, the
	// pinpad policy, transactions, removal and recovery, events and a restart, with the authentication
	// signature verified by OpenSSL on the host. Its subject is the service, its pure leaves, the protocol,
	// the manifest and the grant and bootstrap plumbing - a userspace change selects it - and it boots a
	// development image because the fixture is development-only.
	("smartcard-service", "userspace.build"),
	// THE HOST SHARE, on a development instance of its own with `virtiofsd` over a directory the gate made: the virtio-fs
	// driver, StorageService's `vol://host`, the host-share grant and the probe that holds it - with the host's own bytes
	// and what `cat` and `ls` cannot reach as the oracles. Its subject is the driver, the service and the grant plumbing -
	// a userspace change selects it - and it boots a development image because the driver is development-only.
	("host-share", "userspace.build"),
	// THE MEMORY BALLOON, on a development instance of its own with `virtio-balloon-pci`: the kernel's balloon object, the
	// driver, ResourceManager's allowance and the probe that needs memory - with QEMU's `actual`, its guest statistics and
	// the guest's own `free` as the oracles. Its subject is the kernel mechanism and the services and driver above it.
	("balloon", "kernel"),
	// PLUGGED MEMORY, on a development instance of its own with `virtio-mem-pci`: the kernel's plugged-memory regions, the
	// driver, ResourceManager's allowance and the probe that uses the memory - with QEMU's plugged size and the guest's
	// `free` as the oracles. Its subject is the kernel mechanism and the services and driver above it.
	("memory-hotplug", "kernel"),
	// THE EARLIER USB CONTROLLERS, on a development guest of their own with no xHCI: the kernel's shared level lines and
	// the PCI function's INTx under them, the shared USB core and the three engines, the HID and storage bindings and the
	// services they reach - with QMP's input events, device_del and device_add as the oracles' hands. Its subject is the
	// drivers and the kernel mechanism they stand on.
	("usb-legacy", "kernel"),
	// WHAT A DEPARTED USB DEVICE HELD, GIVEN BACK, on the ordinary development machine's xHCI: the stick out, one of the
	// gate's own in, read and out again, with the driver's Domain's DMA memory read through DeviceManager before and
	// after. Its subject is the driver and the kernel's DMA accounting it is read against.
	("usb-release", "kernel"),
	// MODEMSERVICE AND NETWORKSERVICE'S RAW-IP LINK, against the in-guest modem fixture: four separate
	// authorities, PIN handling without replay, traffic through ordinary network calls, context loss,
	// rollback, uplink replacement and fallback and reclamation, on a machine with no NIC and one with.
	// Its subject is the service, NetworkService's lifecycle and raw-IP medium, the MBIM validators the
	// fixture carries every record through, the pure leaves, the protocols and the grant and bootstrap
	// plumbing - a userspace change selects it - and it boots a development image twice because the
	// fixture is development-only and a NIC cannot be unplugged.
	("qemu-modem-service", "userspace.build"),
	// CAMERASERVICE, against the in-guest camera fixture: capture grants, exact negotiation, buffers the
	// client owns and leases, honest timing and loss, busy refusal, owner death, a failed launch, quarantine
	// and replacement. Its subject is the service, the UVC normalizer the fixture's descriptors go through,
	// the pure leaves, the protocols and the grant and bootstrap plumbing - a userspace change selects it -
	// and it boots a development image because the fixture is development-only.
	("qemu-camera-service", "userspace.build"),
	// MIDISERVICE, against the in-guest MIDI fixture: the bounded event vocabulary and queue, the USB-MIDI 1.0
	// decoder over scripted packets, SysEx bounds, typed faults, saturation, loss, unplug, grants and
	// reclamation. Its subject is the service, the generic queue, the decoder, the protocols and the grant and
	// bootstrap plumbing - a userspace change selects it - and it boots a development image because the
	// fixture is development-only.
	("qemu-midi-service", "userspace.build"),
	("qemu-gamepad-tool", "userspace.build"),
	// SPOOLSERVICE, against printers the kernel harness plays: admission, bounded staging, exact transmission by
	// acknowledged prefix, stalls, endings, withdrawal, reset and failed recovery, and the production grant of
	// `spool`. Its subject is the service, its pure leaves, the protocols and the grant plumbing - a userspace
	// change selects it - and it boots the test kernel, because the sink is a kernel harness.
	("spool-service", "userspace.build"),
	// THE I2C AND GPIO BUS CONTRACTS, on the translated machine: the kernel suite's two bus oracles booted with the
	// virtio-iommu, so the vhost-user controllers' addresses cross the backend's IOTLB. Its subject is the two
	// drivers, the scoped connection and the contracts' client side - a userspace change selects it - and it
	// boots the test kernel.
	("i2c-bus", "userspace.build"),
	// HID OVER I2C, on a development guest: the backend's HID models described by the firmware, bound as children through
	// scoped connections, delivering to InputService. Its subject is the child binding, the driver and the service's
	// following - a userspace change selects it - and it boots a guest.
	("i2c-hid", "userspace.build"),
	// THE BUS GATE'S DEVICE SIDE, on the host: the vhost-user backend's own suite.
	("i2c-backend", "harness.tools"),
	// The AML emitter the fixture SSDTs are built with: its encodings and its sample, which the interpreter loads.
	("aml-emitter", "harness.tools"),
	// The firmware fixtures: the ACPI gate's SSDT, and the shared device-tree editor.
	("firmware-fixtures", "harness.tools"),
	// MEDIAIMPORTSERVICE, against a PTP responder the kernel harness plays: exact pages, the over-limit storage,
	// scoped and stale identities, validated completion into a transactional destination, removal as a partial
	// ending, and the production grant. Its subject is the service, the PTP parser and the decisions leaf, the
	// protocols and the grant plumbing - a userspace change selects it - and it boots the test kernel.
	("media-import-service", "userspace.build"),
	// THE TRUSTED ADMINISTRATIVE PATH, cold, in a development image: one person's confirmation through the
	// emulated keyboard on a protected screen a hostile client keeps trying to cover, at most one attempt at
	// the confirmed operation against the in-guest executor, and none for refusal, contention, an unavailable
	// path, expiry, replay, a forged grant, a wrong or replaced target, a substituted payload, an owner's
	// death however its endpoints were delegated, held acknowledgments, a failed journal or a restarted
	// service - with the journal read back after a reboot. Its subject is AdminService and its pure leaves,
	// PermissionManager's task-bound grant, the bootstrap wiring, DisplayService's protected session,
	// InputService's trusted keyboard and the two keyboard drivers - a userspace change selects it - and it
	// boots a development image with the executor's QEMU test device and a persistent system volume.
	("qemu-admin-path", "userspace.build"),
	// THE SHIPPING FIRMWARE REQUESTER, end to end: the `dfu` tool, AdminService's protected screen and the USB DFU
	// executor against a runtime target the harness plays over `usb-redir`. Its subject is userspace - the tool, the
	// service and the driver - and it boots a development image through the emulated keyboard.
	("qemu-dfu-tool", "userspace.build"),
	// THE TPM FOR APPLICATIONS, end to end: the platform row, the TPM driver, TpmService, the `tpm` tool and its probe
	// over `swtpm` behind QEMU's two front-ends. Its subject is the driver and the service above the library, and it
	// boots a development image through the emulated keyboard.
	("qemu-tpm-tool", "userspace.build"),
	// OUTPUT PAST ONE STREAM CHUNK, through the shell's relay, a pipe's edge and `head`'s window, cold in a development
	// image. Its subject is the runtime's stdout writes, the stream reader and the shell's relay - a userspace change
	// selects it.
	("shell-large-output", "userspace.build"),
	// THE COM1 HANDOFF, on a development instance of its own: the kernel lets COM1 go to its userspace driver, takes
	// it back on a kill and on a disable with zero stray register accesses, and gets a panic onto the wire past a
	// driver that stopped draining. Its subject is the kernel's console and the driver above it.
	("serial-handoff", "kernel"),
	// THE SYSTEM VOLUME ON NVMe AND ON AHCI, end to end: the controllers' drivers bound before the volume, the volume
	// chosen by its pairing, written and read back across a cold reboot, `lsblk` naming the device, and a volume no
	// such driver reaches refused by name. Its subject is the drivers' staging and StorageService's choice.
	("boot-volume-controllers", "userspace.build"),
	("boot-volume-controllers-aarch64", "userspace.build"),
	("boot-volume-controllers-riscv64", "userspace.build"),
	// Bound EDID through virtio-gpu into DisplayService, followed by presentation; absent-feature fallback.
	("virtio-gpu-edid", "userspace.build"),
	("camera-usb", "userspace.build"),
	("camera-usb-aarch64", "userspace.build"),
	("camera-usb-riscv64", "userspace.build"),
	("virtio-gpu-edid-aarch64", "userspace.build"),
	("virtio-gpu-edid-riscv64", "userspace.build"),
	// THE HARDWARE WATCHDOG, on development instances of its own: the declared registers, the three drivers, the
	// watchdog service's choice and schedule, ServiceManager's liveness answer and its shutdown notice - with QEMU's
	// run state as the oracle. Its subject is the kernel mechanism and the drivers and services above it.
	("watchdog", "kernel"),
	// THE FIRMWARE'S NAMESPACE, on development instances of its own: the ACPI service over QEMU's DSDT and the fixture
	// SSDT, the kernel's publication and policy, DeviceManager's node channels and grants and the fixture driver's
	// probes. Its subject is the kernel mechanism and the services and drivers above it.
	("acpi", "kernel"),
	("firmware-tree-aarch64", "kernel"),
	("firmware-tree-riscv64", "kernel"),
	// SLEEP AND RESUME, on development instances of its own with S3 offered: the kernel's entry, freeze and clocks, the
	// transaction through the drivers and the services, the platform's half through the ACPI service and the fixture
	// SSDT's devices - with QEMU's run state and the host's stamps as the oracles. Its subject is the kernel mechanism
	// and everything above it.
	("sleep", "kernel"),
	// HIBERNATION, on development instances of its own with S4 offered and swtpm: the kernel's snapshot and whole-memory
	// replacement, the image component, the storage area and the transaction - with the held QMP connection and the
	// disk's header as the oracles. Its subject is the kernel mechanism and the services above it.
	("hibernate", "kernel"),
	// HIBERNATION ON THE DEVICE-TREE PORTS, on guests of its own with swtpm behind `tpm-tis-device` and then with none:
	// the per-core resume path, the snapshot and the replacement through the firmware's core control, the image
	// component sealed and in the clear - with the disk's header and QEMU's exit at the firmware's power-off as the
	// oracles. Its subject is the kernel mechanism and the services above it.
	("hibernate-ports", "kernel"),
	// And one per port, as the boot volume's controllers are: the pair's umbrella above is a command, these the keys.
	("hibernate-ports-aarch64", "kernel"),
	("hibernate-ports-riscv64", "kernel"),
	("system-suspend-riscv64", "kernel"),
	// PROCESSOR AND THERMAL POWER, on development instances of its own with the fixture's processors, zone and fans: the
	// kernel's tables, governors and register writes, ProcessorPowerService, the zone's and the fan's drivers and the
	// ACPI service's processor contract - with the registers the kernel writes and QEMU's exit as the oracles. Its
	// subject is the kernel mechanism and everything above it.
	("processor-power", "kernel"),
	// The lifecycle contract, end to end. Its subject is the runtime's init/fini runner, the kernel's
	// per-image lifecycle table and the two fixtures that exercise them - a userspace or kernel
	// change selects it, and it boots a guest because a constructor is only observable from inside
	// the process it runs in.
	("lifecycle", "userspace.build"),
	// The ported loader in a guest. Its subject is the audit link, the substrate and the quarantine
	// staging path, and it boots a development image because that is the only image the quarantine
	// artifact is in.
	("foreign-loader-guest", "userspace.build"),
	("foreign-facilities-guest", "userspace.build"),
	("dma-mode-carrier", "harness.tools"),
	("dma-mode-x86_64", "kernel"),
	// The ports umbrella and its two rows, exactly as `qemu-arch-profiles` and its profiles: the
	// umbrella stays runnable by name and is never selected, the rows carry the keys.
	("dma-mode-ports", "kernel"),
	("dma-mode-aarch64", "kernel"),
	("dma-mode-riscv64", "kernel"),
	// THE VIRTIO-IOMMU PROFILES OF THE PORTS, ONE ROW PER PHASE. A profile row spans two artifacts
	// - the hostile and transition phases boot the TEST kernel, the ordinary phases the built
	// system through `run.sh` - and the evidence of the one cannot stand for the other, so each
	// PHASE is the catalog row: its own key, its own command, its own log, its own envelope, its
	// own measured cost, release-required by class. The five composites below them are umbrellas:
	// runnable by name, never selected, never required. A row with a missing phase is a missing
	// REQUIRED key, which the dossier refuses by name rather than inferring the row from an exit.
	// THE 2D DEMO ON A REAL SCREEN. It boots a guest, runs the demo and reads three timed frames back
	// as pixels - the half of that proof a log cannot make, because a renderer that draws nothing
	// reports exactly what a renderer that draws everything reports.
	("qemu-2d-demo", "bin.test2d-sw"),
	// THE FRAME ACCOUNT, on the same demo and the real driver: its subject is the demo, whose modes arm,
	// drain and report, and the layers it accounts for are covered below.
	("qemu-2d-account", "bin.test2d-sw"),
	// THE 3D DEMO ON A REAL SCREEN, for the same reason and against a different stack: a rasteriser
	// whose depth test, texture addressing or blend equation is wrong reports exactly what a correct
	// one reports, and the difference is in the pixels.
	("qemu-3d-demo", "bin.test3d-sw"),
	// Extended retains its own phase/verdict and does not extend the Core gate.
	("qemu-3d-extended", "bin.test3d-sw"),
	// A DEVICE PLUGGED INTO A LIVE MACHINE. Its subject is the kernel, because what it drives is the
	// slot protocol, the writable inventory and the event that reaches the manager - three pieces
	// that only ever happen together on a machine that is already running.
	("qemu-pcie-hotplug", "kernel"),
	// A FUNCTION REPORTING AN ERROR ON A LIVE MACHINE. Its subject is the kernel too: the window it
	// reads extended config space through, the capability walk over it, and the quarantine that
	// follows a fatal record are all the kernel's.
	("qemu-pcie-aer", "kernel"),
	// AN IDLE MACHINE THAT TAKES NO TICK. Its subject is the kernel: the one-shot an idle core programs, the
	// console UART's receive line armed on every port, the one wired handler riscv64 shares with the slots,
	// and the per-core idle records the system graph reads.
	("tickless-idle", "kernel"),
	// THE VIRTIO-SERIAL CONTROL QUEUE, whose subject is the driver that negotiates it: a generic port
	// exists for a driver with MULTIPORT and for no other, so a change to this driver is what can
	// break it.
	("virtio-multiport", "bin.virtio_console"),
	("iommu-ports", "kernel"),
	("iommu-aarch64-direct-gicv2", "kernel"),
	("iommu-aarch64-direct-gicv2-hostile", "kernel"),
	("iommu-aarch64-direct-gicv2-ordinary", "kernel"),
	("iommu-aarch64-direct-gicv3-its", "kernel"),
	("iommu-aarch64-direct-gicv3-its-transition", "kernel"),
	("iommu-aarch64-direct-gicv3-its-ordinary", "kernel"),
	("iommu-aarch64-uefi-gicv2", "kernel"),
	("iommu-aarch64-uefi-gicv2-transition", "kernel"),
	("iommu-aarch64-uefi-gicv2-ordinary", "kernel"),
	("iommu-aarch64-uefi-gicv2-display", "kernel"),
	("iommu-riscv64-direct-aia", "kernel"),
	("iommu-riscv64-direct-aia-hostile", "kernel"),
	("iommu-riscv64-direct-aia-ordinary", "kernel"),
	("iommu-riscv64-uefi-aia", "kernel"),
	("iommu-riscv64-uefi-aia-transition", "kernel"),
	("iommu-riscv64-uefi-aia-ordinary", "kernel"),
	("iommu-riscv64-uefi-aia-display", "kernel"),
	("implementation-mutations", "kernel"),
	// The model's invariants proved capable of failing. Same subject as the model
	// itself, because a mutation is a statement about the code the model describes.
	("model-mutations", "kernel"),
	// The DRIVER decision modules proved capable of failing: ten deliberate defects, each required to
	// be caught by the host test named for it. Its subject is the drivers crate, because that is what
	// the mutations are planted in and what a change to them is about - a family whose parser is
	// edited should have to show that its tests would still notice.
	("driver-mutations", "drivers"),
	// THE ONE WAIT, ENFORCED. DeviceManager's supervisor loop must hold exactly one wait - its own
	// note says so - and five places broke it: a blocking receive or a blocking send with no
	// deadline, on a peer that can go quiet, stops the supervisor dead and everything it supervises
	// with it. Its subject is the services crate, because that is where the loop is and what a
	// change to it is about; the check is source-level and costs milliseconds.
	("supervisor-waits", "services"),
	// Which keys a loader carries. Its subject is the loader, so a boot change
	// selects it - and the two profiles differing only in a comment is the failure it exists for.
	("trust-profile", "bin.libersystem-loader"),
	// The boot that must NOT happen: a medium whose signed manifest was altered must stop it. Its
	// subject is the loader and the media the harness stages, so a boot change selects it.
	("signed-boot", "bin.libersystem-loader"),
	// The firmware's own verification of the loader. Subject is the loader.
	("secure-boot", "bin.libersystem-loader"),
	("rollback-floor-x86_64", "bin.libersystem-loader"),
	// The development configuration COMPILES. Its subject is every services and
	// drivers crate at once, which is a set no single component names - so it takes the
	// always-selected label for the reason the entry above it does, and for a second one: the fault
	// it catches is a source change that only the other configuration reads, and a change like that
	// need not touch anything the model would trace back to it.
	("development-build", "harness.tools"),
	("artifact-metadata", "harness.tools"),
	("dynamic-report", "manifest"),
	("test-tags", "kernel"),
	("host-tests", "harness.tools"),
	("static-image", "harness.tools"),
	("undeclared-edge", "manifest"),
	("duplicate-edge", "manifest"),
	("malformed-dynamic", "harness.tools"),
	("malformed-symbol-relocation", "harness.tools"),
	("identity-note", "harness.tools"),
	("volume-layout", "manifest"),
	// Its subject is the documentation rather than any built thing, so it belongs to the harness -
	// which also means every change selects it, and it costs milliseconds.
	("milestone-index", "harness.tools"),
	// The shell scheduler, driven over prepared plans: failed-descendant suppression, a shared
	// prerequisite, FAIL over INCOMPLETE, an unmeasured cost against a budget, and the guest-slot
	// reservation. Its subject is `verify-model` like the two below, because the plan format it is
	// driven with is that model's output and a change to either is what can break it - and it reads
	// no source and boots nothing, so it costs milliseconds.
	("verify-scheduler", "verify-model"),
	("verify-model", "verify-model"),
	("verify-model-tests", "verify-model"),
	// The evidence path's own fixtures: a producer's envelope survives its cleanup, a tool or a
	// firmware image replaced after it was hashed is not what boots, a release snapshot refuses a
	// write, a tree that moved fails its dossier, and a rehearsal run renders one. Host work,
	// minutes; it boots two short x86_64 guests.
	("verify-evidence", "verify-model"),
	// The 1 -> 4 handle migration's gate: building a capability list from ONE received
	// handle is banned outside the runtime primitive. It was added to `check.sh` and not here, so
	// `verify-model check` reported a gate nothing would ever select - which is the same class of
	// drift the two lists exist to catch, caught by them.
	("single-cap-receive", "harness.tools"),
	// An infallible allocation on a kernel path ring 3 can drive. Its subject is
	// the kernel, so a kernel change selects it - which is what makes it a rule rather than a list.
	// It arrived in `check.sh` before it arrived here, and `verify-model check` said so on the next
	// run, which is the drift these two lists exist to catch.
	("kernel-allocations", "kernel"),
	// The `--artifact` fast path must know a library's dependency closure, or it
	// reports an artifact current after a crate it compiles against changed - which makes every test
	// result taken on that artifact meaningless. Registered in `check.sh` on 2026-08-12 and not
	// here, so `verify-model check` had been reporting it as unselectable ever since.
	("targeted-cache", "harness.tools"),
	// A warning answered by switching the lint off. Its subject is every crate
	// under `src/`, so it belongs to the harness and every change selects it - which is right, since
	// the attribute it refuses can be added anywhere and costs milliseconds to look for.
	("no-suppression", "harness.tools"),
	// Every source the loader may boot from carries a manifest naming what will be
	// read from it. Its subject is the staging - `mkpackages`, `mkimage.sh`, `qemu-run.sh` - and the
	// media they write, so it belongs to the harness and every change selects it.
	("boot-manifest", "harness.tools"),
	// The boot harness tested against fakes - the scenario oracles, the broker's
	// reply framing, the instance identity records and the preflight producers. Its subject is the
	// harness itself, so a harness change selects it, and it needs no guest and no QEMU.
	//
	// REGISTERED LATE, which is the drift the entries above keep describing: it went into `check.sh`
	// first and `verify-model check` would have reported it as a gate nothing selects.
	("boot-harness", "harness.tools"),
	// TWO SUITES OF ONE ARCHITECTURE AT THE SAME TIME, each proving it ran its own selection - the
	// standing proof that the per-run staging of the kernel, the medium and the loader actually
	// isolates concurrent runs. Its subject is the harness, because the staging it exercises is the
	// harness's, and a change there is exactly what could break it.
	//
	// REGISTERED LATE, LIKE `boot-harness` ABOVE - and this time the drift was CAUGHT rather than
	// described (2026-09-01). The gate went into `check.sh` and not into this list, and
	// `verify-model check` failed with the message the entries above predict: "check.sh runs gate
	// 'concurrent-selection', which the catalog does not know about - nothing would ever select it".
	// The two lists exist to disagree loudly, and they did their job.
	("concurrent-selection", "harness.tools"),
	// A hand-written `extern` declaration and the generated function it is
	// forwarded to are joined by a bare jump, so a signature that disagrees is a silent
	// argument-register mismatch rather than a link error. One such pair made every transactional
	// write in the system return "no answer" and compiled without a warning. Its subject is the
	// generated protocol code and every client crate that declares into it, which is a set no single
	// crate label names - so it takes the always-selected one, for the reason `milestone-index`
	// does: it reads source, costs milliseconds, and a pair that drifts apart is not something to
	// find only when the change that broke it is far behind.
	("forwarded-abi", "harness.tools"),
	// What the supervisor fills roles with is written by the roles' names, and the manifest must have
	// them. Its subject is the manifest and the supervisor, and it reads source rather than building
	// anything.
	("bootstrap-plan", "harness.tools"),
	// The supervisor whole, on the host, against a kernel and services that fail on command. Its
	// subject is the crate that holds it.
	("service-supervision", "services"),
	// The same promises on a booted machine, by its own clock.
	("service-restarts", "services"),
	("service-restarts-aarch64", "services"),
	("service-restarts-riscv64", "services"),
	// ProcessService as the supervisor asks it, and `restartctl` as PermissionManager launches it, on
	// the same kernel. Both are held by the same crate.
	("process-launches", "services"),
	("restartctl", "services"),
	// The dynamic-report checker's own exit contract, mode dispatch and refusal
	// behaviour, against a disposable fixture. The subject is that checker, which is harness tooling.
	("dynamic-report-regressions", "harness.tools"),
	// The same source compiles to the same bytes at two paths, against a fixture built with the tree's
	// rustc wrapper and config. Its subject is that wrapper, which is harness tooling every build runs.
	("reproducible-build", "harness.tools"),
	// A frame a page table ever pointed at goes back through `frame::retire`,
	// and every plain `deallocate` says why no core can still translate it. Its subject is the
	// kernel, so a kernel change selects it. Registered here in the same commit as `check.sh` this
	// time - the two gates before it both arrived on one side first and were reported as
	// unselectable on the next run, which is the drift these lists exist to catch.
	("frame-retirement", "kernel"),
	// Every staged driver carries a `.liberdrv.note` declaring the protocol version its own
	// source emits, and the count in the volume is floored from the manifest. Its subject is
	// `driver-protocol`, where the version the note declares lives: bump it and every staged
	// artifact has to be rebuilt to agree.
	//
	// A SINGLE SUBJECT UNDERSTATES IT, and that is worth saying rather than hiding. The gate also
	// fails when a linker script stops KEEP-ing the section - `userspace.link.*` - and the table
	// this list is written in holds one subject per gate. The protocol version is the failure worth
	// catching early; a dropped KEEP is caught by the same gate on the next change that selects it.
	("driver-protocol-note", "driver-protocol"),
	// No numbered per-provider local in DeviceManager. Four `blockN_client` variables were a count
	// of disks compiled into the manager, so a fifth had nowhere to go and which volume was which
	// depended on which driver finished first. Its subject is the crate that holds the manager, so a
	// change to it selects the gate - and it reads source, so it costs milliseconds.
	("no-fixed-provider-slots", "services"),
	("provider-routing", "services"),
	("provider-media-order", "services"),
	// One wait in DeviceManager, built rather than written at the call site. A second wait in front
	// of the one wait deadlocked the development configuration on the first catalogue connection,
	// and nothing boots that configuration to have noticed. Same subject and same cost as the gate
	// above: it reads the manager's source.
	("one-wait", "services"),
	("driver-event-dispatch", "services"),
	("guest-verdict", "harness.tools"),
	// EVERY RUN SAYS HOW IT ENDED, and this proves it by making runs FAIL. A refused flag, a refused
	// architecture, a successful listing and a SIGNALLED run each have to print a verdict line and
	// leave a status file that agrees with it - which is what a waiter reads instead of grepping a
	// log for words the failure may not use. Its subject is the harness, because the verdict is
	// `lib.sh`'s and every script in the tree inherits it.
	//
	// REGISTERED ON THE NEXT RUN RATHER THAN THE SAME ONE, and the check caught it exactly as the
	// entries above describe: "check.sh runs gate 'run-verdict', which the catalog does not know
	// about - nothing would ever select it". The two lists disagreed loudly and this is the answer.
	("run-verdict", "harness.tools"),
	// Every capability the security IDL declares is one PermissionManager's grant loop walks. Two
	// were missing and both were silent: the manager reported success having sent nothing, and the
	// launched program read the NEXT capability under the missing one's tag. Its subject is the
	// crate that holds the manager; it reads source and the generated model, so it costs
	// milliseconds.
	("grant-vocabulary", "services"),
	// Two gates over one subject: generated or compiled artifacts below `src`, in the working tree and anywhere
	// in reachable history. They were Justfile recipes that nothing called and nothing selected;
	// moving them into `check.sh` is what makes a change to the tree able to select them, and this
	// is the other half of that - registered in the same change, not on the next run.
	//
	// Their subject is the SOURCE TREE rather than any built thing, so they belong to the harness,
	// which every run depends on. The history half reads reachable Git history and does not vary by
	// target either.
	("source-hygiene", "harness.tools"),
	("source-history-hygiene", "harness.tools"),
	// The dependency and licensing policy, and the foreign-substrate lockfile that the policy
	// governs. Both read the SOURCE TREE and a checked-in record rather than any built artifact, so
	// they belong to the harness for the same reason the two above do, and they cost milliseconds.
	//
	// ALWAYS SELECTED IS THE POINT FOR THESE TWO. A licence question and a frozen ABI are exactly
	// the things a targeted selection would skip - the change that introduces an unreviewed import
	// or edits a cross file need touch no crate the selector knows about.
	("dependency-policy", "harness.tools"),
	("foreign-pin", "harness.tools"),
	("foreign-facilities", "harness.tools"),
	("profile-sysroot", "harness.tools"),
	("foreign-identity", "harness.tools"),
	("foreign-audit-link", "harness.tools"),
	("foreign-cxx-abi", "harness.tools"),
	("foreign-audit-artifact", "harness.tools"),
	// Every LSIDL interface a manifest role names must be one LSIDL
	// defines. Its subject is the manifest and the IDL, neither of which is a crate, and it reads
	// declarations rather than generated bindings - so it takes the always-selected label for the
	// same reason `milestone-index` and `forwarded-abi` do, and costs milliseconds.
	("declared-interfaces", "harness.tools"),
	// The two graphics profiles, and what claims to implement or test them. It reads the profile
	// enumerations, the generated documents beside them and every `@handles:` and `@covers:` marker
	// in the tree - so a change ANYWHERE can make it fail, by claiming a feature the profile does not
	// have, and a selection narrowed to one crate would skip exactly that change. Always selected for
	// the same reason `dependency-policy` is, and it costs seconds on the host.
	("graphics-profile", "harness.tools"),
	("soft2d-performance", "soft2d"),
	// The OpenType profile: the closed list of what a font may contain and this system will read.
	// It reads the profile crate and the generated document beside it and nothing else, so it costs
	// seconds; always selected for the same reason the graphics one is - the thing it guards against
	// is a list growing somewhere a narrowed selection would not look.
	("opentype-profile", "harness.tools"),
	("text-limits", "harness.tools"),
	("font-declarations", "harness.tools"),
	// The text conformance corpus: authored faces pinned by digest, shaped and compared against
	// expected glyph indices and positions, with four deliberate defects in the shaper each watched
	// to fail on a private copy. It reads the corpus beside it and never the network, so it costs
	// well under a minute and belongs to the harness like every other source-reading gate.
	("text-corpus", "harness.tools"),
	// Unicode segmentation and the bidirectional algorithm against the normative conformance files. It reads the generated tables,
	// the algorithms over them and the pinned UCD in the cache - never the network - so it costs
	// seconds and belongs to the harness like every other source-reading gate.
	("unicode-segmentation", "harness.tools"),
];

// check.sh's gate names, read from the script. Parsing a shell array is crude and correct here:
// the alternative is a second hand-maintained list, which is the thing being prevented.
pub fn gates_declared_in_check_sh(repo_root: &std::path::Path) -> Result<BTreeSet<String>, String> {
	let path = repo_root.join("check.sh");
	let text = std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
	let start = text.find("declare -A GATES=(").ok_or_else(|| format!("{}: no GATES array", path.display()))?;
	let end = text[start..].find("\n)").ok_or_else(|| format!("{}: unterminated GATES array", path.display()))? + start;
	let mut names = BTreeSet::new();
	for line in text[start..end].lines().skip(1) {
		let line = line.trim();
		let Some(rest) = line.strip_prefix("[\"") else { continue };
		let Some(name) = rest.split('"').next() else { continue };
		names.insert(name.to_string());
	}
	if names.is_empty() {
		return Err(format!("{}: parsed no gate names, so the comparison would pass vacuously", path.display()));
	}
	Ok(names)
}

// The universes that can judge `component`: the environments its own checks run in.
//
// Trust was asked of a fixed pair, Host and TestGuest, for every component - which is wrong in both
// directions. A development-only binary is judged by the dev guest and by nothing else; a host tool
// that never enters an image is judged on the host. Asking a universe that cannot reach a component
// for evidence about it produces a certificate that can never be earned, and not asking one that
// can produces a certificate that means less than it says.
// Every universe that judges ANY component, which is what the model self-check asks against the
// producers: a universe nothing can answer for makes every component it judges permanently
// untrustable.
pub fn all_judging_universes(catalog: &Catalog) -> BTreeSet<crate::shadow::Universe> {
	let mut seen: BTreeSet<crate::shadow::Universe> = BTreeSet::new();
	for check in &catalog.checks {
		if check.covers.is_empty() {
			continue;
		}
		for variant in &check.variants {
			seen.insert(match variant.environment {
				Environment::Host if check.kind == CheckKind::Build => crate::shadow::Universe::HostBuild,
				Environment::Host => crate::shadow::Universe::Host,
				Environment::TestGuest => crate::shadow::Universe::TestGuest,
				Environment::DevGuest => crate::shadow::Universe::DevGuest,
			});
		}
	}
	seen
}

pub fn judging_universes(catalog: &Catalog, component: &str) -> Vec<crate::shadow::Universe> {
	let mut seen: BTreeSet<crate::shadow::Universe> = BTreeSet::new();
	for check in &catalog.checks {
		if !check.covers.iter().any(|covered| covered == component) {
			continue;
		}
		for variant in &check.variants {
			seen.insert(match variant.environment {
				// A BUILD IS ITS OWN UNIVERSE. Both run on the host, and only one of them has a
				// shadow producer - so grouping them let a certificate earned over gates, suites and
				// conformance stand for builds nothing had compared.
				Environment::Host if check.kind == CheckKind::Build => crate::shadow::Universe::HostBuild,
				Environment::Host => crate::shadow::Universe::Host,
				Environment::TestGuest => crate::shadow::Universe::TestGuest,
				Environment::DevGuest => crate::shadow::Universe::DevGuest,
			});
		}
	}
	seen.into_iter().collect()
}

// GATES THAT ARE EXACTLY THE UNION OF OTHER GATES, and must therefore never be SELECTED.
//
// `check.sh` runs `qemu-arch-profiles` (every interrupt profile, one command) and also runs the
// `arch-profile-*` entries individually, because a person typing one name wants all of them and
// the scheduler needs separately measured costs. Both were in the catalog and both cover
// `kernel`, so any kernel change selected all of them - and `commands::steps` merges pre-guest gates into
// one `./check.sh --gate a,b,...`, so the expensive emulated profiles ran ONCE EACH under their
// own keys and then a SECOND time inside the umbrella. Measured in a full sweep: the gate step carried
// the umbrella key and every profile key.
//
// The entry stays in `GATES` so the two lists still agree - check.sh really does run it - and it gets
// no catalog check, so nothing can select it. Running the union by hand stays a command a person can
// type; paying for it twice in a sweep does not.
const UMBRELLA_GATES: [&str; 10] = [
	"hibernate-ports",
	"qemu-arch-profiles",
	"qemu-numa",
	"dma-mode-ports",
	"iommu-ports",
	"iommu-aarch64-direct-gicv2",
	"iommu-aarch64-direct-gicv3-its",
	"iommu-aarch64-uefi-gicv2",
	"iommu-riscv64-direct-aia",
	"iommu-riscv64-uefi-aia",
];

// THE ROWS OF THOSE UMBRELLAS, WHICH MUST EACH BE A STEP OF THEIR OWN.
//
// M3.6 and the definition of done both say each profile of a profile gate is its own step with its
// own key, "and no cost derived from a merged step survives into the first cheapest-first run".
// Splitting them in the CATALOG achieved neither on its own: `commands::steps` folds every ordinary
// pre-guest gate into one `Step` with one id, one comma-separated `check.sh --gate a,b,...` and all
// the keys, so twelve emulated profiles came out as part of one step - no independent id, no
// independent measured cost, and nothing the outer `--jobs` could schedule (fixed 2026-09-02).
//
// They are named here rather than matched on a prefix: a rule that reads a name is a rule that breaks
// the first time somebody calls a gate `arch-profile-something-else`, and this list is checked
// against `GATES` by a test.
//
// NOT one step per profile with a `--jobs` of its own - that is the second scheduler M3.6 refuses.
// Each is an ordinary serial step that boots its guests one at a time; what it gains is an identity
// and a duration of its own.
pub const PROFILE_ROW_GATES: [&str; 32] = [
	"iommu-aarch64-direct-gicv2-hostile",
	"iommu-aarch64-direct-gicv2-ordinary",
	"iommu-aarch64-direct-gicv3-its-transition",
	"iommu-aarch64-direct-gicv3-its-ordinary",
	"iommu-aarch64-uefi-gicv2-transition",
	"iommu-aarch64-uefi-gicv2-ordinary",
	"iommu-aarch64-uefi-gicv2-display",
	"iommu-riscv64-direct-aia-hostile",
	"iommu-riscv64-direct-aia-ordinary",
	"iommu-riscv64-uefi-aia-transition",
	"iommu-riscv64-uefi-aia-ordinary",
	"iommu-riscv64-uefi-aia-display",
	"arch-profile-aarch64-gicv2-1",
	"arch-profile-aarch64-gicv2-4",
	"arch-profile-aarch64-gicv3-1",
	"arch-profile-aarch64-gicv3-4",
	"arch-profile-aarch64-gicv3-its-1",
	"arch-profile-aarch64-gicv3-its-4",
	"arch-profile-aarch64-gicv3-its-device-4",
	"arch-profile-aarch64-uefi-1",
	"arch-profile-riscv64-aia-1",
	"arch-profile-riscv64-aia-4",
	"arch-profile-riscv64-uefi-1",
	"arch-profile-aarch64-no-dt-1",
	"arch-profile-riscv64-no-dt-1",
	"arch-profile-aarch64-no-dt-absent-1",
	"arch-profile-riscv64-no-dt-absent-1",
	"dma-mode-aarch64",
	"dma-mode-riscv64",
	"numa-profile-x86_64",
	"numa-profile-aarch64",
	"numa-profile-riscv64",
];

// GATES THAT START A GUEST, declared for the same reason `PROFILE_ROW_GATES` is: the scheduler has
// to price and account for them, and nothing in a gate's name says whether it boots.
//
// A guest-booting gate merged into the batch of cheap host gates is TWO defects at once. It is
// emitted under `STEPGUESTS 0`, so the one `--jobs` bound - the only answer on this machine to how
// many guests may run at once - does not count it, and a machine at its slot limit starts one more;
// and it has no cost of its own, so a step announcing a few seconds of host checks can spend an hour
// booting QEMU, and no member of the batch is ever separately timed. Both are the exact cases M4
// asks for: cheapest-first over truthful costs, and one authority for guest concurrency.
//
// `capability-trace` is NOT here: it reads a log a guest run produced and boots nothing itself,
// which is why it has a rule of its own in `GATES_AFTER_A_GUEST`. `concurrent-selection` is not
// here either - it starts TWO and says so through `gate_concurrent_guests`, which already gives it
// its own step. The profile rows are covered by `PROFILE_ROW_GATES`.
pub const GATES_THAT_BOOT_A_GUEST: [&str; 104] = [
	"dma-mode-x86_64",
	// FIVE THAT BOOTED A GUEST AS HOST GATES: the selection slot, the static lifecycle, the ported loader and the
	// foreign facilities each type a probe at a development image through `guest_gate_run`, and `ipv6-peer` boots
	// its rows against a peer through `run.sh`. Scheduled with no slot, each was one more QEMU than `--jobs` counted -
	// found when every gate's declaration was held to its scripts (`resources`).
	"icd-selection",
	"lifecycle",
	"foreign-loader-guest",
	"foreign-facilities-guest",
	"ipv6-peer",
	// The lab machine the audio device model is driven on, with a card hot-plugged under a playing stream.
	"audio-routing",
	// THE IN-GUEST FIXTURE GATES: each boots the development image with its fixture's QEMU test
	// device and types a scenario at its probes, so each needs a guest slot and leaves a guest log.
	"bluetooth-service",
	"bluetooth-independent",
	"bluetooth-classic",
	"bluetooth-input",
	"bluetooth-le",
	"bluetooth-audio",
	"bluetooth-transfer",
	"bluetooth-le-audio",
	"power-service",
	"power-ups",
	"brightness-usb",
	"brightness-acpi",
	"brightness-acpi-no-dos",
	"ipmi",
	"smartcard-service",
	"host-share",
	"balloon",
	"memory-hotplug",
	"usb-legacy",
	"usb-release",
	"qemu-modem-service",
	"qemu-camera-service",
	"qemu-midi-service",
	"qemu-gamepad-tool",
	// And the spool gate, which boots the test kernel with its sink scenario rather than a development image.
	"spool-service",
	// And the bus gate, which boots the test kernel on the translated machine with the vhost-user controllers.
	"i2c-bus",
	"media-import-service",
	// And the administrative path, which runs its cold development scenario through the emulated keyboard.
	"qemu-admin-path",
	// And the firmware requester's, which runs its own against the runtime DFU target.
	"qemu-dfu-tool",
	// And the TPM's, over swtpm.
	"qemu-tpm-tool",
	// And the large-output scenario's.
	"shell-large-output",
	// And the BMC's administrative actions, one cold scenario a case.
	"qemu-ipmi-admin",
	// And UCSI's, four PPM profiles a boot each.
	"typec-ucsi",
	// And the port controller's, one development instance.
	"typec-tcpci",
	"typec-tcpci-aarch64",
	"typec-tcpci-riscv64",
	// And the COM1 handoff's, on a development instance of its own.
	"serial-handoff",
	// And the system volume's controllers, two boots each, a decoy and a refusal.
	"boot-volume-controllers",
	"boot-volume-controllers-aarch64",
	"boot-volume-controllers-riscv64",
	"virtio-gpu-edid",
	"camera-usb",
	"camera-usb-aarch64",
	"camera-usb-riscv64",
	"virtio-gpu-edid-aarch64",
	"virtio-gpu-edid-riscv64",
	// And the hardware watchdog's, which boots four in turn.
	"watchdog",
	// And the restart policies', which boots one for each way of failing.
	"service-restarts",
	"service-restarts-aarch64",
	"service-restarts-riscv64",
	// And the firmware namespace's, which boots two.
	"acpi",
	"firmware-tree-aarch64",
	"firmware-tree-riscv64",
	// And the sleep's and hibernation's, which boot several in turn.
	"sleep",
	"hibernate",
	"hibernate-ports",
	"hibernate-ports-aarch64",
	"hibernate-ports-riscv64",
	"system-suspend-riscv64",
	// And processor power's, which boots two.
	"processor-power",
	// And HID over I2C's.
	"i2c-hid",
	"virtio-multiport",
	"qemu-2d-demo",
	"qemu-2d-account",
	"qemu-3d-demo",
	"qemu-3d-extended",
	"qemu-pcie-hotplug",
	"qemu-pcie-aer",
	"tickless-idle",
	"iommu-ports",
	"iommu-aarch64-direct-gicv2",
	"iommu-aarch64-direct-gicv2-hostile",
	"iommu-aarch64-direct-gicv2-ordinary",
	"iommu-aarch64-direct-gicv3-its",
	"iommu-aarch64-direct-gicv3-its-transition",
	"iommu-aarch64-direct-gicv3-its-ordinary",
	"iommu-aarch64-uefi-gicv2",
	"iommu-aarch64-uefi-gicv2-transition",
	"iommu-aarch64-uefi-gicv2-ordinary",
	"iommu-riscv64-direct-aia",
	"iommu-riscv64-direct-aia-hostile",
	"iommu-riscv64-direct-aia-ordinary",
	"iommu-riscv64-uefi-aia",
	"iommu-riscv64-uefi-aia-transition",
	"iommu-riscv64-uefi-aia-ordinary",
	"verify-evidence",
	"dma-mode-ports",
	"provider-media-order",
	"implementation-mutations",
	"perf-anchor",
	"qemu-arch-profiles",
	"qemu-numa",
	"qemu-virtio-iommu-x86_64",
	"secure-boot",
	"rollback-floor-x86_64",
	"signed-boot",
	"smp-core-cap",
];

// THE GATES THAT RUN ALONE: nothing else on the machine beside them, guest or host work. Guest slots are a capacity
// bound, and what two steps share is in their declarations (`resources`), so every other gate overlaps whatever its
// declaration does not conflict with. These are the ones for which LOAD is the conflict - what they measure is the
// machine's own time, or its whole process table - so another step beside them changes what they measure.
//
// THE WIDTH GROWS BY MEASUREMENT. The runner starts at four guest slots (`verify.sh`), and the width is raised only
// after five L2 runs in which the flake ledger (`docs/verification/FLAKES.md`) attributes no failure to load; a gate
// that fails under load and passes alone is listed here until its bound holds on an emulated target. Keep this list
// explicit: adding a gate here changes none of its keys, its command, its cost, its prerequisites or its slots.
pub const ALONE_GATES: &[&str] = &[
	// Measurements of the machine's time: frame accounts, frame rates and render medians.
	"qemu-2d-account",
	"qemu-3d-demo",
	"qemu-3d-extended",
	"soft2d-performance",
	// Timing steps that failed under load on 2026-10-20/21 (the ledger): the Bluetooth fixture's OPP model, and the
	// riscv64 TCPCI partner's timing.
	"bluetooth-transfer",
	"typec-tcpci-riscv64",
	// Development instances that failed under load on 2026-10-26/27 and passed alone (the ledger).
	"ipmi",
	"sleep",
	// Oracles of the machine's processes: the two-guest overlap is observed against the process baseline, and the
	// multiport capture chosen is the newest on the machine.
	"concurrent-selection",
	"virtio-multiport",
	// A gate that switches the x86_64 bootable volume while it runs - a cold run signed `enforcing-required`, then a
	// development instance whose image build signs it `harness` - changes it under every step beside it.
	"serial-handoff",
];

// Whether this gate boots a guest of its own and therefore needs one of the runner's slots.
pub fn gate_boots_a_guest(gate: &str) -> bool {
	GATES_THAT_BOOT_A_GUEST.contains(&gate)
}

// Whether this gate is one profile row of a multi-profile gate. See `PROFILE_ROW_GATES`.
pub fn gate_is_profile_row(name: &str) -> bool {
	PROFILE_ROW_GATES.contains(&name)
}

// Whether the scheduler gives this gate a guest slot, by any of the catalog's routes: a gate that boots a guest of its
// own, a profile row, a gate that starts several at once, or the development lifecycle. What the gate's declaration
// says it boots (`resources`) is held to this.
pub fn gate_schedules_a_guest(gate: &str) -> bool {
	gate_boots_a_guest(gate) || gate_is_profile_row(gate) || gate_concurrent_guests(gate) > 1 || gate == DEV_LIFECYCLE_GATE
}

// HOW MANY GUESTS A GATE STARTS AT THE SAME TIME.
//
// One for a gate that boots nothing or boots serially - which is every other gate in this tree,
// including the eight-profile ones: a barrier and a slot is the whole of what they need, and the
// runner already gives them that.
//
// `concurrent-selection` is the exception and the reason this exists. Its subject IS overlap - two
// same-architecture suites running at once, which is the collision P02M0167 measured - so it cannot
// be made serial without deleting what it proves. Declaring the count is what lets the ONE scheduler
// account for it: `verify.sh` takes that many of its slots and refuses to start the gate inside a
// `--jobs` that cannot hold them, rather than the gate quietly making its own answer to "how many
// QEMUs may run on this machine".
pub fn gate_concurrent_guests(gate: &str) -> usize {
	match gate {
		"concurrent-selection" => 2,
		_ => 1,
	}
}

// The gate name check.sh runs the development lifecycle under. It is a `check.sh` gate so that
// `./check.sh` alone brings the guest up and runs the development checks, and it is NOT a `gate.*`
// row: the lifecycle producer row owns it, with its own key, its own class and the development
// checks as its dependents.
pub const DEV_LIFECYCLE_GATE: &str = "development-lifecycle";

pub fn catalog_gate_names() -> BTreeSet<String> {
	let mut names: BTreeSet<String> = GATES.iter().map(|(name, _)| (*name).to_string()).collect();
	names.insert(String::from(DEV_LIFECYCLE_GATE));
	names
}

impl Catalog {
	pub fn build(crates: &[Crate], registry: &Registry, graph: &Graph, staged: &BTreeSet<String>, kernel_tests: &[KernelTest]) -> Self {
		let mut catalog = Catalog::default();

		// Builds. Every part on every target, in the configuration that ships.
		for part in BUILD_PARTS {
			catalog.checks.push(Check::classified(format!("build.{part}"), CheckKind::Build, build_covers(part, crates, staged), ARCHITECTURES.iter().map(|architecture| Variant { architecture: (*architecture).to_string(), environment: Environment::Host, configuration: String::from("shared-image") }).collect(), format!("./build.sh --arch {{arch}} --part {part}"), CheckClass::Build));
		}

		// Host suites. One per crate that has a `#[test]`, in every configuration that crate can
		// be built in - which for the sixteen crates declaring `shared-image` is two, because for
		// those the default configuration is the one that never ships.
		for entry in crates {
			if !entry.has_host_tests {
				continue;
			}
			// A crate whose suite cannot be executed on the host gets no key rather than a key that
			// always fails. The debt is recorded in the registry with its cause, and `check` reports
			// it every run, so this is a stated exception rather than a quiet omission.
			if !registry.host_tests_runnable(&entry.name) {
				continue;
			}
			let mut variants = vec![Variant { architecture: String::from("host"), environment: Environment::Host, configuration: String::from("default") }];
			if entry.features.contains("shared-image") && registry.configuration("shared-image").is_some() && configuration_runnable(registry, graph, &entry.name, "shared-image") {
				variants.push(Variant { architecture: String::from("host"), environment: Environment::Host, configuration: String::from("shared-image") });
			}
			catalog.checks.push(Check::classified(format!("host.{}", entry.name), CheckKind::HostSuite, vec![entry.name.clone()], variants, format!("cargo test --manifest-path {}/Cargo.toml", entry.dir), CheckClass::HostSuite));
		}

		// THE PRODUCERS FIRST, so a gate's prerequisite names a row the catalog has. They carry NO
		// `covers` on purpose, like the fallbacks: a producer is an obligation of the release run and a
		// prerequisite of the rows that consume its artifact, not a check a change selects - the
		// gate that reads the image is what a change selects, and the release run builds the image
		// before it.
		for (id, command, artifact, volume) in IMAGE_PRODUCERS {
			let mut check = Check::classified(id.to_string(), CheckKind::Gate, Vec::new(), vec![Variant { architecture: String::from("x86_64"), environment: Environment::Host, configuration: String::from("shared-image") }], command.to_string(), CheckClass::Producer);
			check.produces = vec![artifact.to_string(), volume.to_string()];
			check.prerequisites = BUILD_PARTS.iter().map(|part| format!("build.{part}")).collect();
			check.evidence.push(String::from("artifact-digest"));
			catalog.checks.push(check);
		}
		{
			let (id, command, artifact) = DEV_LIFECYCLE_PRODUCER;
			let mut check = Check::classified(id.to_string(), CheckKind::Gate, Vec::new(), vec![Variant { architecture: String::from("x86_64"), environment: Environment::DevGuest, configuration: String::from("development") }], command.to_string(), CheckClass::Producer);
			check.produces = vec![artifact.to_string()];
			check.prerequisites = vec![String::from("image.libersystem-dev-iso")];
			check.inputs = vec![String::from("artifact:libersystem-dev.iso")];
			check.evidence.extend([String::from("artifact-digest"), String::from("guest-log")]);
			catalog.checks.push(check);
		}

		for (gate, subject) in GATES {
			let mut covers = vec![subject.to_string()];
			if gate == "soft2d-performance" {
				for component in ["graphics-core", "graphics-profile", "render2d", "font-contract"] {
					covers.push(component.to_string());
				}
			}
			// This gate requires a DHCP lease through the real translated NIC: both transmit and
			// receive must work, beyond the provider connection exercised by the boot-chain test.
			if gate == "qemu-virtio-iommu-x86_64" {
				covers.push("bin.virtio_net".to_string());
			}
			// THE KERNEL CODE IT COMPILES ON A HOST: beside the DMA crate it names, its fixture copies the IOMMU's attach,
			// queue and teardown and the DMA buffer's create and drop out of the kernel's sources and builds them against
			// stubs (`check-iommu-completions.py`), so a kernel change - one the stubs no longer match among them - is a
			// change this gate can catch.
			if gate == "virtio-iommu-protocol" {
				covers.push("kernel".to_string());
			}
			// THE DEMO IS THE SUBJECT AND THE STACK UNDER IT IS COVERED TOO: what the frames prove is
			// the RASTERISER's antialiasing, the drawing API's blending and filtering and the frame
			// loop's pacing, so a change to any of them is a change this gate can catch.
			if gate == "qemu-2d-demo" {
				for component in ["render2d", "soft2d", "surface", "graphics-app"] {
					covers.push(component.to_string());
				}
			}
			// THE FRAME ACCOUNT COVERS EVERY LAYER IT NAMES A TERM FOR: the drawing stack the demo's frames
			// cover, and DisplayService, the driver and the kernel whose sites and scheduler records the
			// account is made of - a change to any of them moves a number this gate refuses on.
			if gate == "qemu-2d-account" {
				for component in ["render2d", "soft2d", "surface", "graphics-app", "bin.display_service", "bin.virtio_gpu", "kernel"] {
					covers.push(component.to_string());
				}
			}
			// AND THE 3D STACK UNDER THE 3D DEMO, including the 2D half it composites its overlay
			// with: one frame travels `render3d -> soft3d -> OwnedImage -> render2d -> soft2d`, so a
			// change to any of them is a change these frames can catch.
			// AND THE MANAGER THAT BINDS WHAT ARRIVES, which is the userspace half of the same path:
			// the kernel says a device came, and what decides there is a driver for it is
			// DeviceManager.
			if gate == "qemu-pcie-hotplug" || gate == "qemu-pcie-aer" {
				covers.push("bin.device_manager".to_string());
				covers.push("driver-binding".to_string());
			}
			if gate == "qemu-3d-demo" || gate == "qemu-3d-extended" {
				for component in ["scene3d", "render3d", "soft3d", "render-shader", "render-math", "render2d", "soft2d", "surface", "graphics-app"] {
					covers.push(component.to_string());
				}
			}
			// THE UNION ENTRIES ARE IN THE CATALOG WITH THEIR CLASS, and never selected or required:
			// a person may run `--gate arch-profiles`, but the obligation is the profiles.
			let class = if UMBRELLA_GATES.contains(&gate) { CheckClass::Umbrella } else { CheckClass::Profile };
			let mut check = Check::classified(format!("gate.{gate}"), CheckKind::Gate, covers, vec![Variant { architecture: String::from("host"), environment: Environment::Host, configuration: String::from("default") }], format!("./check.sh --gate {gate}"), class);
			if let Some((_, inputs)) = GATE_IMAGE_INPUTS.iter().find(|(name, _)| *name == gate) {
				check.inputs = inputs.iter().map(|i| i.to_string()).collect();
				check.prerequisites = IMAGE_PRODUCERS.iter().filter(|(_, _, artifact, volume)| inputs.contains(artifact) || inputs.contains(volume)).map(|(id, _, _, _)| id.to_string()).collect();
			}
			if GATES_THAT_BOOT_A_GUEST.contains(&gate) {
				check.evidence.push(String::from("guest-log"));
			}
			catalog.checks.push(check);
		}

		for format in CONFORMANCE_FORMATS {
			catalog.checks.push(Check::classified(format!("conformance.{format}"), CheckKind::Conformance, vec![format.to_string()], vec![Variant { architecture: String::from("host"), environment: Environment::Host, configuration: String::from("default") }], format!("./check.sh --conformance {format}"), CheckClass::Conformance));
		}

		// Kernel tests: derived per target from the compiled test binaries, so the variant list is
		// the truth about where each test exists rather than a guess from its path.
		for test in kernel_tests {
			catalog.checks.push(Check::classified(test.id.clone(), CheckKind::KernelTest, test.covers.clone(), test.architectures.iter().map(|architecture| Variant { architecture: architecture.clone(), environment: Environment::TestGuest, configuration: String::from("test") }).collect(), String::from("./test.sh --arch {arch}"), CheckClass::KernelTest));
		}

		// THE TWO GUEST STEPS THAT ARE NOT A TEST LIST, in the catalog so that each has an id, a
		// variant per target and somewhere for its measured cost to live.
		//
		// `guest.boot-smoke` is for a target that WAS enumerated and selected nothing: the
		// architecture policy has already decided this target boots, so it boots something named
		// rather than everything or nothing. `guest.whole-suite` is for a target the model could not
		// enumerate at all, where booting blind is the safe answer to a model that cannot see.
		//
		// Both carry no `covers` on purpose and are skipped by `select`; the planner adds the one the
		// target's state calls for. Giving them a real `covers` would run them BESIDE the tests they
		// stand in for, which is the opposite of what they are.
		catalog.checks.push(Check::classified(String::from("guest.boot-smoke"), CheckKind::GuestFallback, Vec::new(), ARCHITECTURES.iter().map(|architecture| Variant { architecture: (*architecture).to_string(), environment: Environment::TestGuest, configuration: String::from("test") }).collect(), String::from("./test.sh --arch {arch} --tags smoke"), CheckClass::Fallback));
		catalog.checks.push(Check::classified(String::from("guest.whole-suite"), CheckKind::GuestFallback, Vec::new(), ARCHITECTURES.iter().map(|architecture| Variant { architecture: (*architecture).to_string(), environment: Environment::TestGuest, configuration: String::from("test") }).collect(), String::from("./test.sh --arch {arch}"), CheckClass::Fallback));
		// THE RELEASE'S OWN GUEST STEP, one per target: the whole kernel suite, which discharges every
		// kernel test key of that target. Distinct from the fallback of the same command, because a
		// fallback is chosen by a target's state and this is an obligation.
		{
			let mut check = Check::classified(String::from("suite.kernel"), CheckKind::GuestFallback, Vec::new(), ARCHITECTURES.iter().map(|architecture| Variant { architecture: (*architecture).to_string(), environment: Environment::TestGuest, configuration: String::from("test") }).collect(), String::from("./test.sh --arch {arch}"), CheckClass::WholeSuite);
			check.prerequisites = BUILD_PARTS.iter().map(|part| format!("build.{part}")).collect();
			check.evidence.extend([String::from("result-log"), String::from("guest-log"), String::from("staged-kernel-digest"), String::from("medium-digest")]);
			catalog.checks.push(check);
		}

		// The development guest. qemu-run.sh refuses DEV_PROFILE together with TEST, so these can
		// never share a boot with the kernel suite - which is why the environment is part of the
		// key rather than a detail of the runner.
		// What exists ONLY in the development configuration: a `[[bin]]` behind
		// `required-features = ["development"]`, which the shipping build does not enable. Derived
		// rather than listed, because the manifest already states it and `crates.rs` now reads it.
		//
		// `dev_agent` is the reason the dev guest exists, and the design's own worked example -
		// change `dev_agent.rs`, plan a dev-guest run - did not hold, because no dev check claimed
		// to cover it. It does now: `dev-selftest.py` drives publication, refusal and rollback
		// through that agent, so it is exactly the check a regression in it would fail.
		let development_only: Vec<String> = crates.iter().flat_map(|entry| entry.binaries.iter()).filter(|binary| binary.required_features.iter().any(|feature| feature == "development")).map(|binary| crate::graph::binary_component(&binary.name)).collect();
		//
		// `dev.gpu-restart` is the fourth, and it is here rather than in `check.sh` for the reason
		// this whole list exists: it needs a guest that can be TOLD to do something after it has
		// booted. P02M0159's M4 asks the enforcing profile to show the display driver surviving a
		// restart, and the gate that watches that profile requires the driver to come up EXACTLY
		// ONCE - correctly, since on a cold boot a second bind is a restart loop. Asking for the
		// restart is a different check from refusing one, and the persistent instance is the machine
		// that can be asked: it boots through `run.sh`, whose default x86_64 machine puts every
		// virtio endpoint behind a virtio-iommu, and `lsdev --disable`/`--enable` drive the
		// operator's own policy path from inside it.
		for (id, script, subject) in [
			("dev.selftest", "harness/dev-selftest.py", "harness.boot"),
			("dev.proto-test", "harness/proto-test.py", "proto"),
			("dev.perf-gate", "harness/perf-gate.py", "harness.boot"),
			("dev.gpu-restart", "harness/dev-gpu-restart.py", "harness.boot"),
		] {
			let mut covers = vec![subject.to_string()];
			if id == "dev.selftest" {
				covers.extend(development_only.iter().cloned());
				covers.sort();
				covers.dedup();
			}
			// WHOSE RESTART IT IS. The check drives the display driver through DeviceManager's
			// policy verbs, so a change to either is exactly what could break it - and a check that
			// covered only the harness would not be selected by the change it exists to catch.
			if id == "dev.gpu-restart" {
				covers.extend(["bin.virtio_gpu".to_string(), "bin.device_manager".to_string()]);
				covers.sort();
				covers.dedup();
			}
			let mut check = Check::classified(id.to_string(), CheckKind::DevCheck, covers, vec![Variant { architecture: String::from("x86_64"), environment: Environment::DevGuest, configuration: String::from("development") }], format!("(cd src && {script})"), CheckClass::DevCheck);
			// The development guest is BUILT WORK: the lifecycle row brings it up, and these run
			// against that instance rather than one somebody left running.
			check.prerequisites = vec![DEV_LIFECYCLE_PRODUCER.0.to_string()];
			check.inputs = vec![DEV_LIFECYCLE_PRODUCER.2.to_string()];
			check.evidence.push(String::from("guest-log"));
			catalog.checks.push(check);
		}

		catalog.checks.sort();
		catalog
	}

	pub fn get(&self, id: &str) -> Option<&Check> {
		self.checks.iter().find(|check| check.id == id)
	}

	// Every variant names a configuration the catalog defines, every architecture is real, and no
	// two checks share an ID. The ID rule is the load-bearing one: an ID is what age, shadow, cost
	// and regression history are all keyed on, so two checks sharing one silently merge four
	// separate records.
	pub fn validate(&self, registry: &Registry) -> Result<(), String> {
		let mut errors = Vec::new();
		let mut seen: BTreeSet<&str> = BTreeSet::new();
		for check in &self.checks {
			if !seen.insert(check.id.as_str()) {
				errors.push(format!("duplicate check id '{}'", check.id));
			}
			if check.variants.is_empty() {
				errors.push(format!("check '{}' has no variants, so it can never run", check.id));
			}
			for variant in &check.variants {
				if registry.configuration(&variant.configuration).is_none() {
					errors.push(format!("check '{}' names configuration '{}', which configurations.toml does not define", check.id, variant.configuration));
				}
				if variant.architecture != "host" && !ARCHITECTURES.contains(&variant.architecture.as_str()) {
					errors.push(format!("check '{}' names architecture '{}'", check.id, variant.architecture));
				}
			}
		}
		errors.sort();
		errors.dedup();
		if errors.is_empty() { Ok(()) } else { Err(errors.join("\n")) }
	}
}

// Whether a crate's suite can be executed on the host in this configuration.
//
// Measured, not assumed: turning on `shared-image` makes fifteen protocol crates reach `ipc-client`
// and therefore `rt`, which defines the `panic_impl` lang item that `std` - which the test harness
// needs - defines too. The build fails with E0152 before a test runs. Declaring the variant anyway
// would put fifteen permanently red keys in the catalog, which is a worse lie than omitting them.
pub fn configuration_runnable(registry: &Registry, graph: &Graph, crate_name: &str, configuration: &str) -> bool {
	for rule in &registry.host_configuration_unrunnable {
		if rule.configuration != configuration {
			continue;
		}
		if graph.reaches(crate_name, &["link.static"]).contains(&rule.when_static_reach) {
			return false;
		}
	}
	true
}

// What a build compiles, and therefore what a compile failure in it would be about.
fn build_covers(part: &str, crates: &[Crate], staged: &BTreeSet<String>) -> Vec<String> {
	let prefix = match part {
		"sdk" => "src/sdk",
		"libs" => "src/user/libs",
		"user" => "src/user",
		"kernel" => "src/kernel",
		"loader" => "src/boot/loader",
		// Packaging and volume assembly compile nothing; they ASSEMBLE, and their inputs are every
		// artifact the manifest stages. Declaring only the manifest and the packager was the defect:
		// `build.sh` deliberately does not chain `user` into `packages`, so a change that rebuilt
		// CoreServices need not have re-packaged it, and the guest booted the previous userspace.
		// The closure of everything staged is the honest input set, and it is deliberately wide -
		// packaging is cheap and a stale volume is not.
		"packages" | "volume" => {
			let mut covers: Vec<String> = staged.iter().cloned().collect();
			covers.push(String::from("manifest"));
			covers.push(String::from("harness.tools"));
			covers.push(String::from("volume.factory"));
			covers.sort();
			covers.dedup();
			return covers;
		}
		_ => return Vec::new(),
	};
	// The crates under this part AND the programs they build.
	//
	// Crate names alone was a false-green path, and annotation is what exposed it: while every
	// kernel test was selected regardless, a build was always in the plan for some other reason.
	// Once `covers` narrowed the suite, a change to `src/user/apps/tools/src/audioconv.rs` - which
	// resolves to `bin.audioconv`, a longer prefix than its crate - selected the audioconv scenario
	// and NO build, so the guest would have booted the previous tool and passed. A change to
	// `bin.xhci` selected nothing at all and only the empty-selection escalation caught it.
	crates.iter().filter(|entry| entry.dir == prefix || entry.dir.starts_with(&format!("{prefix}/"))).flat_map(|entry| std::iter::once(entry.name.clone()).chain(entry.binaries.iter().map(|binary| crate::graph::binary_component(&binary.name)))).collect()
}

// One kernel test, as the compiled binaries report it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct KernelTest {
	// The files that declare this test. PLURAL: an arch-gated test is declared once per target under
	// one id, and keeping one path would keep whichever file was read last.
	//
	// This is what makes "a test file reaches the tests in it" answerable. Without it the model knows
	// only that a file under `src/kernel` changed, which is the whole kernel.
	pub source_paths: Vec<String>,
	// The Rust function name, which is what the compiled binary's symbols carry. Used to join the
	// binary's per-architecture presence to the source declaration, and to say WHERE something is
	// in a diagnostic - never as the test's identity.
	pub name: String,
	// The identity: the `id = ".."` literal the declaration is required to carry. This is the
	// string the guest runner matches an exact selection against, so it is also the check id.
	//
	// It used to be `format!("kernel.{name}")`, which was the same string as the runner's identity
	// only for as long as `id` defaulted to `stringify!($name)`. Making ids mandatory and
	// namespacing them changed one side of that equality and nothing owned the other, so every
	// scoped kernel selection handed the guest names it could not match - and an unmatched id is
	// deliberately a hard failure. Taking the id from the declaration makes the two sides one
	// string by construction rather than by coincidence.
	pub id: String,
	pub architectures: Vec<String>,
	pub covers: Vec<String>,
}
