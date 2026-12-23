// DeviceManager - the userspace device supervisor.
//
// ServiceManager starts this program from the init package, hands it a bootstrap
// channel, and over it a view of the init package (so it can spawn drivers from
// it). DeviceManager enumerates the devices the kernel discovered on the PCI bus
// (over the device syscalls) and launches the matching userspace driver for each,
// handing that driver only its own device's MMIO capability. It then reports in
// and stands; ServiceManager exercises the stop path on it (sending "STOP", to
// which it replies "DeviceManager: stopped" and exits). Device-state tracking and
// reacting to a driver crash grow here in later steps.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use ipc_client::ChannelTransport;
use proto::system::{OpenOpts, volume};
use rt::*;
use service_logic::catalogue_scope::Scope;

include!(concat!(env!("OUT_DIR"), "/program_path.rs"));

mod device_reply;

#[cfg(feature = "development")]
#[path = "device_manager/tests.rs"]
mod tests;

#[cfg(feature = "development")]
#[path = "device_manager/faults.rs"]
mod faults;
#[path = "device_manager/policy.rs"]
mod policy;

use policy::{PolicyView, StoredPolicy};

// How often a device is bound again and how soon, and by whose rules.
#[path = "device_manager/restarts.rs"]
mod restarts;
use restarts::{Further, Retries, Rules};

#[path = "device_manager/sleep.rs"]
mod sleep;
use sleep::{SleepAnswer, SleepAsked};

// The state DeviceManager tracks per discovered device.
// PRESENCE IS NOT ACTIVATION, and the states say which is which.
//
// It was three values and two of them answered different questions with the same silence: a device
// no driver binds and a device whose driver could not be loaded were both simply absent from the
// summary, so "this system does not support that card" and "the image is missing a file" looked
// identical to anyone reading it. The milestone's second item is that distinction, and these are
// the names it asks for.
const STATE_UNKNOWN: u8 = 0;
const STATE_ONLINE: u8 = 1;
const STATE_FAILED: u8 = 2;
// Present, and no registry entry matches it. The system does not support this device; nothing is
// missing and nothing is wrong. It costs no process, no mapped ELF and no capability.
const STATE_UNBOUND: u8 = 3;
// Present, matched, and the artifact the registry names could not be read off the volume. The image
// is inconsistent with its own registry - a different fault from an unsupported device, and the one
// an operator can act on.
const STATE_DRIVER_MISSING: u8 = 4;

// Say which budget this launch is working to.
//
// WITH THE NUMBERS IN IT. This said `boot window and this boot's deadline` - a line that names two
// quantities and prints neither, so the one thing it exists to answer, what the budget IS, was left
// for the reader to go and find. Ticks, because that is the unit every deadline in this file is in.
fn report_boot_window() {
	let window: u64 = BOOT_WINDOW.load(core::sync::atomic::Ordering::Relaxed);
	if window == 0 {
		print(b"DeviceManager: no boot window was published; a bind is bounded by its own deadline alone\n");
		return;
	}
	let mut number = [0u8; 20];
	let deadline: u64 = BOOT_DEADLINE.load(core::sync::atomic::Ordering::Relaxed);
	print(b"DeviceManager: boot window ");
	let n = decimal(window, &mut number);
	print(&number[..n]);
	if deadline == 0 {
		print(b" tick(s), carried over without the boot's deadline\n");
	} else {
		print(b" tick(s), this boot's deadline at tick ");
		let n = decimal(deadline, &mut number);
		print(&number[..n]);
		print(b"\n");
	}
}

// HOW MANY BLOCK PROVIDERS THE BOOT HAND-OFF CARRIES IS THE MACHINE'S NUMBER, NOT THIS PROGRAM'S
// (2026-09-02).
//
// It was `BOOT_BLOCK_TAGS: [&[u8]; 4]` - `BLOCK`, `BLOCK2`, `BLOCK3`, `BLOCK4` - with a four-entry
// array behind each of two of them, and that four was a count of disks compiled into the manager: a
// fifth had nowhere to go however many the registry allowed a driver to publish, and the extra ones
// were reported and left unmounted by arithmetic rather than by policy. The Definition of Done says
// no fixed provider slot remains here and that the number of providers of a kind is bounded by what
// the registry allows and by nothing compiled in.
//
// So the count TRAVELS. The report carries the first provider as it always did, a `BLOCKS` message
// says how many follow, and then that many providers and that many probe connections. Each binding
// is bounded by its manifest declarations; the catalogue and hand-off grow with the bindings on
// this machine instead of imposing a global program count.

// EVERY NUMBER THAT BOUNDS A BIND, IN ONE PLACE.
//
// They were three constants and a `recv_blocking`, which is to say two of them did not exist. A
// budget spread across the call sites that spend it is one nobody can add up, and the addition is
// the whole question here: the kernel's recovery ladder reboots the machine when the chain does not
// settle, so what matters is not what one device may cost but what every device may cost together.
//
// A tick is a hundredth of a second, which is what `clock()` counts and what `wait` takes.
// THE ABI'S OWN NUMBER, because a deadline's unit is the ABI's and not a service's: this was a
// private `100` here, and the next caller that needed the conversion wrote its own.
const TICKS_PER_SECOND: u64 = rt::TICKS_PER_SECOND;

// How long one attempt may wait for `READY` after its `BIND`. Two seconds, for the reason the
// development agent's deadline is two seconds: ServiceManager is blocked on this program's phase-2
// answer, and around all of it the kernel reboots the machine when its window runs out. A deadline
// longer than that window never fires.
//
const READY_DEADLINE_TICKS: u64 = 2 * TICKS_PER_SECOND;

// THE BOOT WINDOW THE FASTEST PORT DECLARES, which is what every other port's window is read
// against. x86_64 passes three thousand ticks; the two emulated ones pass forty thousand.
const BASELINE_BOOT_WINDOW: u64 = 3 * TICKS_PER_SECOND * 10;

// HOW MANY TIMES SLOWER THIS MACHINE IS THAN THE ONE THE DEADLINES WERE WRITTEN FOR.
//
// A TICK IS NOT A UNIT OF WORK, and every deadline in this file is written in ticks. Two seconds of
// WALL CLOCK is a generous allowance for a driver to report READY on hardware and a fraction of one
// on a port that emulates every instruction - so a driver that is not slow at all misses it, is torn
// down, and takes the services behind it with it. Measured on both emulated ports: six drivers on
// riscv64 and seven on aarch64 ended their first attempt late while EACH PRINTED ITS OWN `online`
// LINE in the same log.
//
// AND THE PORT ALREADY SAYS HOW SLOW IT IS. The kernel hands this program a boot window that each
// port sets for itself - three thousand ticks on x86_64 against forty thousand on the two emulated
// ones - which is exactly a statement of how much wall clock that machine needs to do a boot's worth
// of work. Reading the deadlines against it costs no new number, no probe and no calibration pass.
//
// ONE, NOT ZERO, FOR A SUPERVISOR THAT WAS HANDED NO WINDOW: an old kernel publishes none, and this
// program then behaves exactly as it did before a window existed.
fn machine_scale() -> u64 {
	let window: u64 = BOOT_WINDOW.load(core::sync::atomic::Ordering::Relaxed);
	if window == 0 {
		return 1;
	}
	(window / BASELINE_BOOT_WINDOW).max(1)
}

// How long until a device somebody else is still giving back is looked at again: a tenth of a second. How often a device
// is bound again and how long after a failure is not in this file - see `restarts`.
const CLAIM_RECHECK_TICKS: u64 = TICKS_PER_SECOND / 10;

// The share of the boot window ONE device's bring-up may spend, and the share of THAT reserved for
// giving the device back.
//
// A third, and a third of a third. Both are choices and neither is a measurement; what makes them
// defensible is the shape. Two thirds of the boot are left for everything that is not one device's
// bind - and a bind that exhausts its own budget still has a positive slice to release the claim
// with. "Whatever is left" was the first rule and it hands the rollback ZERO in exactly the case a
// rollback exists for: a bind that failed BY running out of time.
const BIND_SHARE_OF_WINDOW: u64 = 3;
const TEARDOWN_SHARE_OF_BIND: u64 = 3;

// The boot window this program was handed, in monotonic ticks. See ServiceManager, which keeps the
// length across restarts of this program and spends the deadline on the first launch only.
//
// Zero for either means "not published", and each is answered separately: no deadline means only
// the length bounds an incident, and no length at all means this program falls back to its own
// per-attempt deadline with no absolute bound - which is what it did before the window existed.
static BOOT_DEADLINE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static BOOT_WINDOW: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// When THIS bring-up incident must be finished, and how much of it is kept back for the teardown.
//
// AN INCIDENT, NOT A NODE AND NOT A BOOT. Measuring from a node's first ever `BIND` would mean a
// driver that ran happily for an hour and then crashed has no budget left to be rebound with; its
// recovery would be `Failed` on arithmetic about a boot that finished long ago. Each bind-or-recover
// attempt-chain starts its own window, and the boot's own deadline clamps the first one because
// that is the only one competing with the boot.
// The teardown slice a machine that published no boot window gets. A teardown is a kill and a
// device release, both of which are fast when they work at all; this is how long a manager waits
// before deciding one did not.
const TEARDOWN_FALLBACK_TICKS: u64 = 200;

struct Incident {
	opened: bool,
	// Absolute tick by which everything - every attempt, every backoff, and the final teardown -
	// must be over. Zero when no window was published, meaning only the per-attempt deadline binds.
	deadline: u64,
	// Ticks kept back from `deadline` so a rollback has something to spend.
	teardown_reserve: u64,
}

impl Incident {
	// Open a window from now - a bring-up's clamped by the boot's own deadline while that is still in hand, a
	// recovery's never (see `driver_binding::Chain`).
	fn open(chain: driver_binding::Chain) -> Incident {
		let window: u64 = BOOT_WINDOW.load(core::sync::atomic::Ordering::Relaxed);
		if window == 0 {
			return Incident { opened: true, deadline: 0, teardown_reserve: 0 };
		}
		// THE ARITHMETIC IS `driver_binding`'s, where it can be DRIVEN. Two clamps and an
		// off-by-one between them decide whether a machine recovers, and that is not something
		// to reason about inside a binary nobody can run on a host - which is how the clamp
		// came to be unconditional and every recovery an hour after boot born already expired.
		let now = clock();
		let deadline: u64 = driver_binding::IncidentWindow::opened(chain, window, BIND_SHARE_OF_WINDOW, BOOT_DEADLINE.load(core::sync::atomic::Ordering::Relaxed), now);
		Incident { opened: true, deadline, teardown_reserve: driver_binding::IncidentWindow::teardown_reserve(deadline, now, TEARDOWN_SHARE_OF_BIND) }
	}

	// The deadline ONE attempt's `READY` wait gets: the shorter of the per-attempt allowance and
	// what is left of the incident once the teardown's share is set aside.
	//
	// AND A RETRY IS GIVEN MORE WALL CLOCK THAN THE FIRST ATTEMPT, which is a retry policy and not a
	// relaxation of the first one. The deadline is WALL CLOCK on every target, and what a driver can
	// get done inside two seconds depends on how many other drivers are doing the same thing beside
	// it: on an emulated machine carrying twelve devices, the heaviest bring-up here - `virtio-gpu`,
	// four megabytes of framebuffer - reported READY 330 ms past the deadline on its first attempt
	// and 50 ms past it on its second, while eleven others were binding. Three attempts, each with
	// the same two seconds, is three failures for a driver that was never hanging; DisplayService
	// then starts with no provider and the five services behind it never start at all.
	//
	// THE FIRST ATTEMPT IS UNCHANGED, so a driver that genuinely hangs is still caught in two
	// seconds and still reported as an incident. What doubles is the patience of the retries, and only
	// that: how many there are and the delay between them are the policy's (see `restarts`), and no
	// setting reaches this one. The incident's own budget still bounds the whole of it, so a widened
	// attempt can never outlive the window a boot has.
	fn attempt_deadline(&self, attempt: u32) -> u64 {
		let now: u64 = clock();
		// SCALED BY THE MACHINE AND THEN DOUBLED BY THE ATTEMPT, in that order and for two different
		// reasons: the scale is about how long this hardware takes to do the same work, and the
		// doubling is about a retry deserving more patience than a first try. The incident's own
		// budget still bounds the product, so neither can outlive the window a boot has.
		let by_attempt: u64 = now.saturating_add(READY_DEADLINE_TICKS.saturating_mul(machine_scale()) << attempt.min(2));
		if self.deadline == 0 {
			return by_attempt;
		}
		let spendable: u64 = self.deadline.saturating_sub(self.teardown_reserve);
		// PAST IT ALREADY IS NOT "NO DEADLINE". Returning zero here would mean "wait forever",
		// which is the opposite of what an exhausted budget asks for, so it returns an instant
		// that has already passed and the receive reports a timeout on its first look.
		if spendable <= now {
			return now.max(1);
		}
		by_attempt.min(spendable)
	}

	// THE TICK A TEARDOWN'S TWO CONFIRMATIONS MUST BOTH BE IN BY.
	//
	// The reserve M5 sets aside, applied - which is what it was for and what nothing did with it: the
	// rollback answered synchronously, so a child that ignored `SIG_KILL` and a claim that never
	// reached `Free` were indistinguishable from a clean teardown and the reserve was a number the
	// window arithmetic subtracted and nobody spent. A window that was never published leaves this a
	// fixed slice rather than "forever", because "wait forever for a dead child" is the failure.
	fn teardown_deadline(&self) -> u64 {
		clock().saturating_add(if self.teardown_reserve == 0 { TEARDOWN_FALLBACK_TICKS } else { self.teardown_reserve })
	}

	// Whether there is time for a backoff of `delay` and an attempt after it. Only the TIME: a bind this
	// chain cannot fit is not refused for it, it waits for a chain of its own - see `restarts`.
	fn allows_backoff(&self, delay: u64) -> bool {
		self.deadline == 0 || clock().saturating_add(delay) < self.deadline.saturating_sub(self.teardown_reserve)
	}
}

// WHERE A BINDING IS AND WHY, from the crate that owns the answer. Not a `u8` per device with a
// meaning each reader remembers: `state[idx]` is a small integer set at a few points, and the
// transitions between its values are wherever somebody happened to write them.
use driver_binding::{BindingEvent, BindingId, BindingQueue, BindingRecord, BindingState, FailureCause, ProviderId};

// How long the development agent has to report in before DeviceManager stops waiting for it, in
// clock ticks (a hundred to the second, so this is two seconds).
//
// THE WAIT IS ON THE BOOT'S CRITICAL PATH, AND THAT PATH IS ALREADY BEING TIMED. ServiceManager is
// blocked on DeviceManager's phase-2 answer, which is blocked on this; around all of it the
// kernel's recovery ladder gives the chain a bounded number of settle rounds and REBOOTS THE
// MACHINE when they run out. A deadline longer than that window can never fire - the guest is
// already restarting - so this one has to be much shorter than it, not merely finite. Ten seconds
// was tried and the reboot beat it every time.
//
// Two seconds is the other side of the same measurement: a working agent reports in before the
// first service does, so this is orders of magnitude more time than a spawn and three receives
// need, and it still leaves most of the settle window for the rest of the chain to come up in.
#[cfg(feature = "development")]
const DEV_AGENT_REPORT_TICKS: u64 = 200;

// Everything this program holds on behalf of the development agent, so supervising it is one
// value rather than five more out-parameters threaded through driver launching.
//
// DeviceManager supervises the agent because DeviceManager started it: it exists exactly when
// the development channel device does, and nothing else in the system knows that. The agent
// dying is survivable, and this is what makes it so - without a supervisor its death would
// take the port with it, since the driver has nobody to hand bytes to and no way to acquire
// another.
//
// In a shipping build none of this is reachable: the device is not bound, no agent is
// started, and the capabilities below are never delivered.
#[cfg(feature = "development")]
#[derive(Default)]
struct DevAgent {
	// The agent's bootstrap. It is both how capabilities reach the agent and how this program
	// learns the agent is gone: it closes when the process ends, however it ended.
	bootstrap: u64,
	// A volume client of this program's own, kept past driver bring-up. The connection the
	// drivers were read through belongs to ServiceManager's message and is closed with it,
	// and a replacement has to be read off the volume long after that.
	storage: u64,
	// The capabilities delivered once, after the first agent was already running. They are
	// retained rather than forwarded and forgotten, because a replacement that could neither
	// launch a program nor answer a resolution query would be an agent in name only - and
	// nothing would deliver them a second time.
	launcher: u64,
	registry: u64,
	// The console this program hands every keyboard driver, kept so a REPLACEMENT agent gets one
	// too. Retained rather than re-derived: `restart` runs long after phase 2, where the value came
	// from, and an agent that could not type would be a quietly reduced agent rather than a failed
	// one - which is the harder kind of fault to notice.
	console_input: u64,
	// The value every handshake reports so a tool can tell which boot answered it. It is drawn
	// here, once, and handed to each agent: it identifies the boot, and this program is what
	// lives as long as the boot does. An agent drawing its own would announce a reboot that did
	// not happen every time it was replaced.
	nonce: [u8; 8],
}

#[cfg(feature = "development")]
impl DevAgent {
	// Retain a capability and pass the live agent a copy of it. A copy rather than the handle
	// itself: this program has to be able to give the same capability to the next agent, and
	// only one agent is ever alive to use it.
	fn deliver(&self, tag: &[u8], held: u64) {
		if self.bootstrap == 0 || held == 0 {
			return;
		}
		let Some(info) = object_info(held) else { return };
		let copy: i64 = duplicate(held, info.rights);
		if copy < 0 || !send_blocking(self.bootstrap, tag, copy as u64) {
			if copy >= 0 {
				close(copy as u64);
			}
			print(b"DeviceManager: the development agent did not take ");
			print(tag);
			print(b"\n");
		}
	}

	fn hold_launcher(&mut self, handle: u64) {
		if handle == 0 {
			return;
		}
		if self.bootstrap == 0 {
			close(handle);
			return;
		}
		self.launcher = handle;
		self.deliver(b"PERM", handle);
	}

	fn hold_registry(&mut self, handle: u64) {
		if handle == 0 {
			return;
		}
		if self.bootstrap == 0 {
			close(handle);
			return;
		}
		self.registry = handle;
		self.deliver(b"REG", handle);
	}

	// The agent's bootstrap became readable. Anything it says is passed through to the console;
	// its closing means the process ended, and a fresh one takes its place.
	#[cfg(feature = "development")]
	/// **TAKEN, NOT WAITED FOR, AND THAT IS THE WHOLE OF A DEFECT THAT STOPPED THIS PROGRAM DEAD.**
	///
	/// This was `recv_blocking`, which is a SECOND WAIT in front of the one wait: on
	/// `ERR_WOULD_BLOCK` it calls `wait(channel, 0)` - one handle, no deadline - and stays there
	/// until the development agent speaks again. The agent speaks during bring-up and then goes
	/// quiet, so from that moment DeviceManager answered NOTHING: not the provider catalogue, not
	/// the device-policy clients, not the kernel's bus events, not a driver's teardown, and not the
	/// platform-event channel a chassis power button arrives on.
	///
	/// MEASURED (2026-09-20). The drain on that channel is called before every park; counting the
	/// calls, this loop made ONE pass in a whole run and none at all after the press, while the
	/// kernel had enqueued the event on the right object and said so. It is the third instance of
	/// the same shape in this one loop, and the note above the loop already forbids it in its own
	/// words: "One wait, so a catalogue query cannot delay a supervisor message and a supervisor
	/// message cannot delay a query."
	///
	/// AN EMPTY READ IS A PASS. The agent's handle is in `waiting` like every other, so returning to
	/// the top is what puts it back under the ONE wait.
	fn supervise(&mut self, buf: &mut [u8], clients: &mut CatalogueClients) {
		match try_recv(self.bootstrap, buf) {
			Polled::Message { len, .. } => {
				print(&buf[..len]);
				print(b"\n");
			}
			Polled::Empty => {}
			Polled::Closed => self.restart(clients),
		}
	}

	// Start a replacement and give it everything the one before it had, except what it held:
	// the registry was in the dead process's memory and is gone, which is the whole meaning of
	// a restart. A failure at any step leaves the port transport-only rather than half-wired,
	// and says so.
	#[cfg(feature = "development")]
	fn restart(&mut self, clients: &mut CatalogueClients) {
		unsafe {
			close(self.bootstrap);
			self.bootstrap = 0;
			if self.storage == 0 {
				return;
			}
			// A CONNECTION OF ITS OWN, AND NOTHING SAID TO THE DRIVER. The replacement used to be
			// re-wired from here: this program made a channel pair, started the agent on one end
			// and sent the other down to the transport driver under a `BYTES` tag, so a restart was
			// a three-party hand-off that only worked because this program knew which driver the
			// wire belonged to. The agent now subscribes to the catalogue and opens the provider
			// itself, so a restart owes it exactly what a first start owes it, and the driver is
			// told nothing at all: the connection it lost closed with the process that held it, and
			// the one the replacement opens arrives as an ordinary `CONNECT`.
			let Some(catalogue) = channel_pair_for_catalogue(clients, dev_agent_scope()) else {
				print(b"DeviceManager: no catalogue connection for the replacement development agent; it is not restarted\n");
				return;
			};
			self.bootstrap = start_dev_agent(self.storage, catalogue, self.console_input, &self.nonce);
			if self.bootstrap == 0 {
				print(b"DeviceManager: the development agent did not restart; the control channel is transport-only\n");
				return;
			}
			self.deliver(b"PERM", self.launcher);
			self.deliver(b"REG", self.registry);
		}
	}
}

#[unsafe(no_mangle)]
pub extern "C" fn __user_main(bootstrap: u64) -> ! {
	let mut buf: [u8; 256] = [0u8; 256];
	unsafe {
		// 1. receive the init package shared buffer (to spawn drivers from) and map it.
		let (_pkg_handle, archive): (u64, &[u8]) = recv_package(bootstrap, &mut buf).unwrap_or_else(|(class, why)| fail_bootstrap(bootstrap, class, b"package", why));
		let package: Package = Package::parse(archive).unwrap_or_else(|| fail_bootstrap(bootstrap, FailureClass::Permanent, b"package", b"init package malformed"));
		// 1b. receive the SystemPower connection - the narrow door to stopping the machine, which
		//     this service holds only to mint one per keyboard driver. It used to be the
		//     root-Domain handle itself. `SYS_SYSTEM_POWER`
		//     checks it, and the Power key is the one path to stopping the machine that must
		//     survive a wedged supervisor, so it cannot be routed through ServiceManager.
		let power: u64 = require_tagged(bootstrap, &mut buf, b"SYSPOWER");
		// 1b2. and the ConsoleInputSource capability, held only to delegate to the same two
		//      keyboard drivers. `SYS_CONSOLE_FEED` requires it: a keyboard without one types
		//      nothing rather than typing on an authority it does not hold. Optional, like the
		//      drivers' own handling of it, so a boot that granted none still starts.
		let console_input: u64 = recv_tagged(bootstrap, &mut buf, b"CONSOLE").unwrap_or(0);
		// 1b3. and the DeviceManager privilege, which is what `device_claim`,
		//      `device_msix_acquire` and `interrupt_bind` now require. Without it this program takes
		//      no device out of the kernel and no driver is launched - which is the right failure:
		//      ungated, those syscalls handed any process the BAR of any PCI device, and on a
		//      machine with no IOMMU a DMA-capable one reaches memory the page tables were meant to
		//      isolate.
		let device_privilege: u64 = recv_tagged(bootstrap, &mut buf, b"DEVPRIV").unwrap_or(0);
		// 1b3a. AND THE CHANNEL THE KERNEL REPORTS BUS CHANGES ON, registered here because it needs
		//       the privilege that just arrived and because a device plugged in before this program
		//       is watching is a device nothing binds. The kernel holds the sending end; this
		//       program waits on the other with everything else it waits on.
		let bus_events: u64 = match channel() {
			Some((kernel_side, ours)) if device_privilege != 0 => {
				if sys_is_err(syscall(abi::SYS_DEVICE_EVENTS, kernel_side, device_privilege, 0, 0)) {
					print(b"DeviceManager: the kernel refused to report bus changes - a device plugged in later will not be bound\n");
					close(kernel_side);
					close(ours);
					0
				} else {
					ours
				}
			}
			Some((kernel_side, ours)) => {
				close(kernel_side);
				close(ours);
				0
			}
			None => 0,
		};
		// 1b3b. AND THE CHANNEL THE KERNEL REPORTS FIXED-HARDWARE PLATFORM EVENTS ON - the power and
		//       sleep buttons on the chassis, decoded from the ACPI PM1 event block. The same
		//       registration as the bus events above, under the same privilege, for the reason
		//       `abi`'s note on that number gives: a holder that already receives every arrival on
		//       the bus is not made more powerful by also learning that somebody pressed a button.
		//
		//       THE PRESS IS NOT LOST IF IT HAPPENS FIRST. A button pressed while this program is
		//       still starting is held by the kernel and delivered when this registration lands, so
		//       the window between the machine being able to raise the event and something being
		//       able to receive it is not a window in which the power button does nothing.
		//
		//       AND EVERY WAY THIS CAN FAIL SAYS SO. The bus-event registration above is silent in
		//       two of its three failure arms, and a power button that does nothing with nothing in
		//       the log about it is indistinguishable from one that was never wired up - which is
		//       exactly what a boot was spent distinguishing.
		let mut platform_events: u64 = match channel() {
			Some((kernel_side, ours)) if device_privilege != 0 => {
				if sys_is_err(syscall(abi::SYS_PLATFORM_EVENTS, kernel_side, device_privilege, 0, 0)) {
					print(b"DeviceManager: the kernel refused to report platform events - the power button will do nothing\n");
					close(kernel_side);
					close(ours);
					0
				} else {
					print(b"DeviceManager: platform events registered - a press on the chassis power button reaches this program\n");
					ours
				}
			}
			Some((kernel_side, ours)) => {
				print(b"DeviceManager: no DeviceManager privilege, so platform events are not registered - the power button will do nothing\n");
				close(kernel_side);
				close(ours);
				0
			}
			None => {
				print(b"DeviceManager: no channel could be created for platform events - the power button will do nothing\n");
				0
			}
		};
		// 1b4. and the boot window: how long this boot is allowed to take, and when THIS boot's
		//      window closes. Carries no capability. Zero for either is "not published", and this
		//      program then bounds a bind by its per-attempt deadline alone - which is what it did
		//      before a window existed, so an old supervisor still starts a new DeviceManager.
		match recv_blocking(bootstrap, &mut buf) {
			Received::Message { len, .. } if len >= 7 + 16 && &buf[..7] == b"BOOTWIN" => {
				BOOT_DEADLINE.store(u64::from_le_bytes(buf[7..15].try_into().unwrap_or([0; 8])), core::sync::atomic::Ordering::Relaxed);
				BOOT_WINDOW.store(u64::from_le_bytes(buf[15..23].try_into().unwrap_or([0; 8])), core::sync::atomic::Ordering::Relaxed);
			}
			_ => {}
		}
		// WHAT THIS LAUNCH WAS GIVEN, SAID OUT LOUD, because it is the only way to tell a first
		// launch from a restart from outside. The first DeviceManager of a boot is handed the
		// boot's own deadline; every one after it is handed the LENGTH and no deadline, since a
		// deadline in the past is not a budget. Two lines that differ is what makes "ServiceManager
		// kept the length" an observation rather than a claim about a variable nobody can see.
		report_boot_window();
		// 1b5. and the channel clients reach the provider catalogue on. Optional: a boot that
		//      granted none simply has nobody asking, and refusing to start over it would trade a
		//      missing query interface for a machine with no drivers.
		let catalogue_service: u64 = recv_tagged(bootstrap, &mut buf, b"SERVE").unwrap_or(0);
		// 1b6. and the ADMIN root beside it, where the supervisor mints a consumer connection with a
		//      kind subset on it. Optional for the same reason the one above is: a boot that grants
		//      none has services that reach no provider, which is a smaller machine rather than a
		//      broken one - and refusing to start would trade that for a machine with no drivers.
		let catalogue_admin: u64 = recv_tagged(bootstrap, &mut buf, b"CATADMIN").unwrap_or(0);
		// 1b7. AND THE SLEEP BUTTONS' DOOR, last: a `system-sleep` connection ServiceManager serves - asked on for the
		//      fixed sleep button, and minted from for each control-method sleep button's driver. Optional: a boot that
		//      grants none has sleep buttons that do nothing, and says so when one is pressed.
		let sleep_door: u64 = recv_tagged(bootstrap, &mut buf, b"SLEEP").unwrap_or(0);
		SLEEP_DOOR.store(sleep_door, core::sync::atomic::Ordering::Relaxed);
		// 1b8. and the clock source's privilege, last: duplicated for a Time and Alarm Device's driver at bind.
		CLOCK_SOURCE.store(recv_tagged(bootstrap, &mut buf, b"CLOCKSRC").unwrap_or(0), core::sync::atomic::Ordering::Relaxed);
		// 1b9. and the buttons' sleep connections, minted ahead, last of all: taken at bind before the door is asked.
		SLEEP_POOL.store(recv_tagged(bootstrap, &mut buf, b"SLEEPPOOL").unwrap_or(0), core::sync::atomic::Ordering::Relaxed);

		// 2. phase 1: launch the bootstrap block driver (virtio_blk) for each disk it backs.
		//    It hands back a block-read service channel, which we route up to ServiceManager
		//    (it forwards it to StorageService). The non-bootstrap drivers cannot load yet -
		//    they live on the system volume, which is only mountable once virtio_blk and
		//    StorageService are up - so they wait for phase 2 below.
		// ONE CATALOGUE FOR THE LIFE OF THIS PROCESS. It was a local inside each bring-up phase,
		// which meant it died with the function that filled it - so what a machine has published
		// could be reported at the end of a phase and asked about never again. It outlives both
		// phases now, because it is what the provider-catalogue interface is served from.
		let mut catalogue = Catalogue::new();
		#[cfg(feature = "development")]
		{
			tests::unopened_provider_withdrawal();
			tests::scoped_bus_publication();
			tests::catalogue_scope_denial();
			tests::catalogue_cap_refusal();
			tests::pending_shutdown_outcomes();
			tests::boot_attempt_budget();
			tests::sleep_rebinds();
			tests::restart_settings();
			tests::full_binding_snapshot();
		}
		// One node per device, for the life of this program - see `launch_boot_drivers`. Both
		// bring-up phases append to this, and what supervises a driver afterwards reads it.
		let mut nodes: Vec<Node> = Vec::new();
		// The connections minted from the catalogue's root. Bounded: a server that mints a channel
		// per request without a bound is a server a client can exhaust.
		let mut catalogue_clients = CatalogueClients::new();
		// The operator endpoint, and what is stored behind it - read once for the boot, and through this program's
		// ConfigService connection from when that arrives. The endpoint and the connection come after bring-up, and a
		// boot that grants neither simply has no operator path rather than a half-built one.
		let mut policy_service: u64 = 0;
		let mut stored_policy = StoredPolicy::new();
		// The connections minted from the policy endpoint's root. One table per endpoint, because a
		// request arriving on one must not be answered by the other's view.
		let mut policy_clients = CatalogueClients::new();
		// THE BOOT WIRE'S SHAPE, NOT THIS PROGRAM'S LIMIT, and the difference is the whole of M7.
		//
		// These were four named locals - `block_client`, `block2_client`, `block3_client`,
		// `block4_client` - each routed by hand, so a second disk had somewhere to go and a fifth
		// did not, and which volume was which depended on which driver finished first. What is left
		// is a counted hand-off carrying every block provider and an independent probe connection.
		// StorageService selects roles from the paired UUID and probed formats. Both lists grow with
		// the catalogue, so a fifth disk is published and considered just like the first.
		let mut boot_blocks: Vec<u64> = Vec::new();
		// A connection to each block provider for whoever has to CHOOSE among them - see
		// `mint_connection` and the `PROBE` tags below.
		let mut probe_blocks: Vec<u64> = Vec::new();
		// The device behind each of those positions, and where the system volume is once the supervisor
		// has named one of them - see `driver_binding::SystemRoot`.
		let mut probe_devices: Vec<driver_binding::BindingId> = Vec::new();
		let mut raw_keys: u64 = 0;
		// What a post-`Online` restart needs: the rules from the start, and the rest filled in by phase two. See `Recovery`.
		#[cfg(feature = "development")]
		machine_log(b"DeviceManager: PROBE this is a development build\n");
		let mut recovery: Recovery = Recovery::none();
		// What this program holds on behalf of the development agent: its bootstrap, so the
		// launcher can be handed to it once PermissionManager exists - which is after this
		// program has finished starting drivers - and so its death is noticed and answered.
		#[cfg(feature = "development")]
		let mut dev: DevAgent = DevAgent::default();
		launch_boot_drivers(&package, &mut catalogue, &mut nodes, power, console_input, device_privilege, &mut buf, &mut boot_blocks, &mut probe_blocks, &mut probe_devices);
		recovery.rules.govern(&mut nodes);

		// 3. report in once the disks are bound, transferring the block service channel up
		//    the boot chain, then the second/third/fourth block disks' service channels (the
		//    report itself carries one handle; each `BLOCK2`/`BLOCK3`/`BLOCK4` handle is 0
		//    when that disk is absent). The net / gpu / snd / input driver channels follow in
		//    phase 2, once the volume they load from is mounted.
		// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
		// answers - the peer that could stall this send is the peer that asked for it.
		send_blocking(bootstrap, b"DeviceManager: online", boot_blocks.first().copied().unwrap_or(0));
		// AND HOW MANY THERE ARE, BEFORE THEY ARRIVE. A reader that knows the count reads exactly
		// that many and never one more, whatever this machine turns out to have - which is what
		// replaced the four tags. See `BOOT_BLOCK_TAGS`'s note above, which is where the four was.
		let mut published = [b'B', b'L', b'O', b'C', b'K', b'S', 0, 0, 0, 0];
		published[6..].copy_from_slice(&(boot_blocks.len() as u32).to_le_bytes());
		// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
		// answers - the peer that could stall this send is the peer that asked for it.
		send_blocking(bootstrap, &published, 0);
		for &block in boot_blocks.iter().skip(1) {
			// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
			// answers - the peer that could stall this send is the peer that asked for it.
			send_blocking(bootstrap, b"BLOCK", block);
		}
		// AND THE PROBE CONNECTIONS, in the same order and under their own tags. A zero handle is a
		// disk this machine does not have, and the tag travels anyway so the reader's positions do
		// not shift - the same rule every other hand-off in this chain follows.
		for &probe in probe_blocks.iter() {
			// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
			// answers - the peer that could stall this send is the peer that asked for it.
			send_blocking(bootstrap, b"PROBE", probe);
		}

		// WHAT THE SUPERVISOR SAYS IS READ INTO A BUFFER OF ITS OWN, as long as the longest thing it says: the scratch one is
		// for tags and frames, and a set of restart settings would be cut by it.
		let mut control: Vec<u8> = alloc::vec![0; restarts::CONTROL_BYTES];
		// Rotate the node portion when all live bindings do not fit beside the service handles.
		let mut wait_node_cursor: usize = 0;
		// THE SLEEP'S DRIVER STEP, while one runs or holds the drivers suspended - see `sleep`. While it is here nothing
		// is bound, and neither a policy verb nor a bus arrival is served: each would start a driver, and a bind reads a
		// volume whose own driver may be suspended.
		let mut sleep_run: Option<sleep::SleepRun> = None;
		// 4. stand until ServiceManager drives phase 2 (a "DRIVERS" message carrying a
		//    StorageService client, once the volume is up: we load the non-bootstrap drivers
		//    from vol://system/drivers/ and hand their channels up) or asks us to stop (which
		//    also drops the driver channels, so the drivers shut down with us).
		loop {
			// THE WATCHDOG RUNS ON EVERY PASS OF THIS LOOP, and the wait comes back for it.
			//
			// A driver that stopped answering is torn down through the same machinery a crashed one
			// is: `advance` reads the event and the transaction rolls back. Anything it leaves
			// terminal stays terminal - there is no volume to reload a driver from at this point,
			// so a rebind is P02M0165 M6's subject and not this loop's.
			let mut soonest: u64 = tick_heartbeats(&mut nodes, &mut buf);
			soonest = tick_handshakes(&nodes, soonest);
			for node in nodes.iter() {
				// A PLANNED STOP RUNNING OUT OF ITS SLICE - see `Node::stop_deadline`. Without
				// this the loop had nothing to wake for: the node is not supervised while it is
				// `Stopping` and its channel is not in the central wait, so a driver that never
				// answered was never noticed.
				if node.stop_deadline != 0 && (soonest == 0 || node.stop_deadline < soonest) {
					soonest = node.stop_deadline;
				}
				// AND A TEARDOWN RUNNING OUT OF ITS SLICE. The confirmations arrive on the handles
				// added to the wait below; this is what wakes the loop when they do NOT.
				if let Some(teardown) = &node.teardown {
					if soonest == 0 || teardown.deadline < soonest {
						soonest = teardown.deadline;
					}
				}
			}
			// WHAT IS STORED, AS FAR AS THE OWNER'S ANSWERS ALREADY IN ALLOW - ahead of the nodes, so a bind one of them
			// permits starts on this pass. NOT WHILE A SLEEP'S STEP RUNS: the volume's writes are held from before the
			// drivers suspend until after they resume, and a verb's effect would start or stop a driver under the step.
			if sleep_run.is_none() {
				stored_policy.drive(&mut nodes, &mut catalogue, recovery.rules.root(), &mut policy_clients);
			}
			// A NODE WAITING FOR A PROVIDER THAT HAS ARRIVED, AND ONE WHOSE PROVIDER HAS GONE. The
			// standing loop is where a driver bound in phase two publishes what a later one waits
			// for, and where a withdrawal reaches an online node.
			settle_dependencies(&mut nodes, &mut catalogue);
			for at in 0..nodes.len() {
				let name: &[u8] = nodes[at].driver_name();
				// WHETHER A BIND MAY START ON THIS TURN. Not before phase two has handed over what one needs, not while a
				// sleep holds the drivers - and NOT WHILE THE SUPERVISOR HAS SOMETHING TO SAY, asked before each of them
				// because the one before may have taken seconds: a new limit already waiting to be read is what decides
				// whether this attempt is still allowed. The wait below ends on that message at once.
				let may_bind: bool = recovery.armed() && sleep_run.is_none() && !poll_ready(bootstrap);
				// A NODE WHOSE BACKOFF HAS COME DUE. `advance` is event-driven and a node parked in
				// `Backoff` raises none, so without this a deferred attempt - a retryable failure, or
				// a device that was still being released when this manager looked - would wait for
				// some unrelated message to arrive before anything tried again.
				if nodes[at].retry_due() != 0 && clock() >= nodes[at].retry_due() && may_bind {
					nodes[at].retry_at = 0;
					nodes[at].open_for_a_retry();
					start_candidate_at(&mut nodes, at, recovery.storage, recovery.package(), recovery.key_producer, power, console_input, device_privilege, &mut catalogue, &mut recovery.state);
				}
				// AN OPERATOR'S RETRY, PERFORMED. One attempt, from wherever the node was left -
				// but never on a node that still HAS a binding.
				//
				// `Retry` legitimately asks for one from `Failed` and from `Backoff`, so the seam
				// cannot require `Unbound`; what it must refuse is a node whose driver is still
				// running. `Online -> Binding` is not an edge, so every attempt failed and
				// `start_candidate` advanced the cursor for it, walking the list to exhaustion on a
				// device that was working the whole time.
				//
				// NOR ONE WHOSE STORED POLICY IS STILL BEING ASKED FOR: the request stays until that is known.
				if nodes[at].restart_requested && !nodes[at].policy_pending && may_bind {
					nodes[at].restart_requested = false;
					if nodes[at].binding.is_none() && nodes[at].teardown.is_none() {
						nodes[at].open_for_a_retry();
						start_candidate_at(&mut nodes, at, recovery.storage, recovery.package(), recovery.key_producer, power, console_input, device_privilege, &mut catalogue, &mut recovery.state);
					}
				}
				// THE ANSWER IS ACTED ON. This discarded the `Step`, so a driver that crashed after
				// coming online was moved to `Backoff` and left there for the rest of the boot -
				// the bring-up loops that handle `Again` had returned long before. Recovery is only
				// possible once phase two has handed over what a rebind needs.
				match advance(&mut nodes[at], name, &mut catalogue) {
					// `Step::Again` IS NOT ACTED ON HERE: the node waits in `Backoff` and is started when it is due, by the
					// one place above - which is also where the supervisor's word comes first.
					Step::NextCandidate if recovery.armed() => {
						spend_candidate(&mut nodes[at]);
						// AN OPERATOR'S ONE ATTEMPT IS SPENT HERE - see `Node::retry_once`. The
						// cursor still advances, so a later request tries the entry after this one
						// rather than the same one again; what does not happen is this program
						// starting it unasked.
						if nodes[at].finish_operator_attempt() {
							print(b"DeviceManager: the attempt an operator asked for is spent; the next candidate is not started automatically\n");
						} else if nodes[at].candidate < nodes[at].candidates.len() {
							if sleep_run.is_some() || poll_ready(bootstrap) {
								// Started once the sleep's step has ended or the supervisor has been heard, by the request
								// the loop already honours.
								nodes[at].restart_requested = true;
							} else {
								nodes[at].open_for_a_retry();
								start_candidate_at(&mut nodes, at, recovery.storage, recovery.package(), recovery.key_producer, power, console_input, device_privilege, &mut catalogue, &mut recovery.state);
							}
						}
					}
					_ => {}
				}
			}
			// THE SLEEP'S STEP, AS FAR AS THE ANSWERS ALREADY IN ALLOW - after `advance`, so every answer's state move is
			// applied before the step reads it.
			if let Some(run) = sleep_run.as_mut() {
				let (answer, done) = sleep::step(run, &mut nodes);
				if let Some(answer) = answer
					&& !send_with_room(bootstrap, &answer, 0)
				{
					print(b"DeviceManager: the sleep step's answer could not reach ServiceManager\n");
				}
				if done {
					sleep_run = None;
					stored_policy.resume();
				}
			}
			// ONE WAIT, AND ONLY A READY BOOTSTRAP FALLS THROUGH TO THE RECEIVE.
			//
			// Anything else goes round: a catalogue query is answered and a DEADLINE means the
			// watchdog has something to do. Falling through on the deadline was the first version
			// and it disarmed the whole mechanism - `recv_blocking` parks until the supervisor
			// speaks, so a driver could go quiet and nothing would look again until something
			// unrelated happened to arrive.
			// The wait set: the supervisor's channel, the catalogue's root, and every connection
			// minted from it. One wait, so a catalogue query cannot delay a supervisor message and
			// a supervisor message cannot delay a query.
			// PLUS TWO PER OUTSTANDING TEARDOWN. A node stopped after it came online waits for its
			// child's exit and its claim's settling exactly as one stopped during bring-up does, and
			// this is the loop those nodes live in - so the handles go into the same one wait rather
			// than being polled beside it.
			// The three roots are the supervisor's channel, the catalogue's and the policy
			// endpoint's; the fourth slot is the development agent's bootstrap, which a shipping
			// build never fills and which costs one `u64` to leave room for.
			const WAITING_MAX: usize = abi::MAX_WAIT_HANDLES;
			let mut waiting: [u64; WAITING_MAX] = [0; WAITING_MAX];
			let mut waiting_count: usize = 1;
			waiting[0] = bootstrap;
			if catalogue_service != 0 {
				waiting[waiting_count] = catalogue_service;
				waiting_count += 1;
			}
			// THE ADMIN ROOT, IN THE SAME ONE WAIT. It is a root like the one above it - a service
			// registration rather than a per-client connection - so it is never retired, and it goes
			// AFTER the catalogue root so `at == 1` still names that one. Every index below is
			// computed from `waiting_count` rather than written down, which is what makes an
			// insertion here safe.
			let catalogue_admin_at: usize = waiting_count;
			if catalogue_admin != 0 {
				waiting[waiting_count] = catalogue_admin;
				waiting_count += 1;
			}
			// THE DEVELOPMENT AGENT'S BOOTSTRAP GOES IN THE ONE WAIT, AND THAT IS THE WHOLE FIX
			// (corrected 2026-09-02).
			//
			// It used to be watched by a SECOND, NARROWER wait at the top of this loop -
			// `wait_any(&[bootstrap, dev.bootstrap], 0)` - which every pass parked in before it
			// reached the wait below. That set does not contain the catalogue root, so from the
			// moment the agent existed this program answered the supervisor and the agent and
			// NOTHING ELSE: a consumer asking the catalogue for a connection waited for a reply that
			// could only be sent after a message the supervisor was itself blocked from sending. The
			// development configuration deadlocked on the first service to ask - AudioService, whose
			// `CATALOGUE` role is minted by the supervisor before the service reports online - and
			// with it every service behind that one. Measured: the loop ran twice and stopped.
			//
			// The rule this file already states is the fix: "One wait, so a catalogue query cannot
			// delay a supervisor message and a supervisor message cannot delay a query." A second
			// wait in front of the one wait is not one wait. The agent's handle is a handle like any
			// other and belongs in the set with them.
			//
			// It goes here, before the policy root, so `at == 1` still names the catalogue root and
			// every index after it is computed from `waiting_count` rather than written down.
			#[cfg(feature = "development")]
			let dev_at: usize = waiting_count;
			#[cfg(feature = "development")]
			if dev.bootstrap != 0 {
				waiting[waiting_count] = dev.bootstrap;
				waiting_count += 1;
			}
			// NOT WHILE THE SLEEP HOLDS THE DRIVERS: a verb would bind or stop one. The request waits for the resume.
			let policy_waited: bool = policy_service != 0 && sleep_run.is_none();
			let mut policy_at: usize = usize::MAX;
			if policy_waited && !stored_policy.owes(policy_service) {
				policy_at = waiting_count;
				waiting[waiting_count] = policy_service;
				waiting_count += 1;
			}
			// AND NOT A CLIENT THAT IS OWED AN ANSWER: it is listened to again once it has it. Which slot each waited entry
			// is in is kept beside it, because the ones left out leave no gap here.
			let policy_clients_at: usize = waiting_count;
			let mut policy_slots: [usize; MAX_CATALOGUE_CLIENTS] = [0; MAX_CATALOGUE_CLIENTS];
			let mut policy_slot_count: usize = 0;
			if policy_waited {
				for (slot, &client) in policy_clients.live().iter().enumerate().filter(|(_, client)| !stored_policy.owes(**client)) {
					waiting[waiting_count] = client;
					waiting_count += 1;
					policy_slots[policy_slot_count] = slot;
					policy_slot_count += 1;
				}
			}
			// AND THE OWNER'S OWN CONNECTION, whose answers `stored_policy` reads at the top of the next pass.
			let policy_owner: u64 = if sleep_run.is_none() { stored_policy.connection() } else { 0 };
			let policy_owner_at: usize = waiting_count;
			if policy_owner != 0 {
				waiting[waiting_count] = policy_owner;
				waiting_count += 1;
			}
			let catalogue_clients_at: usize = waiting_count;
			for &client in catalogue_clients.live() {
				waiting[waiting_count] = client;
				waiting_count += 1;
			}
			// THE KERNEL'S BUS NEWS, IN THE ONE WAIT. A second wait in front of this one is what the
			// note above already refuses; an arrival is a message like any other and belongs here.
			// AND NOT A BUS ARRIVAL WHILE THE SLEEP HOLDS THE DRIVERS: it stays queued until the resume.
			let bus_waited: bool = bus_events != 0 && sleep_run.is_none();
			let bus_events_at: usize = waiting_count;
			if bus_waited {
				waiting[waiting_count] = bus_events;
				waiting_count += 1;
			}
			let platform_events_at: usize = waiting_count;
			if platform_events != 0 {
				waiting[waiting_count] = platform_events;
				waiting_count += 1;
			}
			// The teardown handles go LAST, so everything before them keeps the index arithmetic the
			// serving branches below rely on.
			let teardowns_at: usize = waiting_count;
			let mut teardown_owner: [usize; MAX_NODES_IN_FLIGHT * 2] = [0; MAX_NODES_IN_FLIGHT * 2];
			let mut teardown_kind: [u8; MAX_NODES_IN_FLIGHT * 2] = [WAIT_CHANNEL; MAX_NODES_IN_FLIGHT * 2];
			let mut teardown_count: usize = 0;
			let mut omitted_node_handle: bool = false;
			let start: usize = wait_node_cursor % nodes.len().max(1);
			for offset in 0..nodes.len() {
				let at: usize = (start + offset) % nodes.len();
				let node = &nodes[at];
				let events = if let Some(teardown) = &node.teardown {
					[
						(if teardown.pending.exited { 0 } else { teardown.pending.process }, WAIT_EXIT),
						(if teardown.pending.state.is_some() { 0 } else { teardown.pending.claim }, WAIT_CLAIM),
					]
				} else if let Some(binding) = &node.binding {
					[(binding.channel, WAIT_CHANNEL), (node.awaited_process(), WAIT_EXIT)]
				} else {
					continue;
				};
				for (handle, event_kind) in events {
					if handle == 0 {
						continue;
					}
					if waiting_count >= WAITING_MAX {
						omitted_node_handle = true;
						continue;
					}
					waiting[waiting_count] = handle;
					teardown_owner[teardown_count] = at;
					teardown_kind[teardown_count] = event_kind;
					teardown_count += 1;
					waiting_count += 1;
				}
			}
			wait_node_cursor = (start + 1) % nodes.len().max(1);
			// The ABI limit includes the service handles. If nodes overflow it, rotate on the
			// next tick even when the admitted handles stay quiet, so no node is excluded forever.
			if omitted_node_handle {
				let rotate_at: u64 = clock().saturating_add(1);
				if soonest == 0 || rotate_at < soonest {
					soonest = rotate_at;
				}
			}
			// THE ACPI SERVICE'S NEWS: a "namespace loaded" report, the node requests it lets this program answer, and the
			// connections it grants the service. See `acpi_pass`.
			acpi_pass(&mut nodes, &mut catalogue);
			// Transitions above can start a new bind/backoff/teardown on this very pass.
			// Include its deadline before sleeping, even if no existing driver will wake us.
			soonest = tick_handshakes(&nodes, soonest);
			// A NODE WAITING OUT ITS BACKOFF IS SOMETHING TO WAKE FOR, AND ONLY WHERE SOMETHING WILL ACT ON IT (corrected
			// 2026-09-04): `retry_due` answers for a node in `Backoff` alone, and no bind starts before phase two or under a
			// sleep's step. A wake whose action is not taken is a loop that spins until something else changes the state.
			let binds: bool = recovery.armed() && sleep_run.is_none();
			for node in nodes.iter() {
				let asked: u64 = if node.restart_requested && !node.policy_pending { clock().max(1) } else { 0 };
				for due in [if binds { node.retry_due() } else { 0 }, if binds { asked } else { 0 }, node.stop_deadline, node.teardown.as_ref().map_or(0, |teardown| teardown.deadline)] {
					if due != 0 && (soonest == 0 || due < soonest) {
						soonest = due;
					}
				}
				// AND A CHANNEL WHOSE LAST PASS STOPPED SHORT, whatever stopped it: what it still holds may be the answer
				// its deadline is about, and every other node has had its turn since.
				if !node.queue.is_empty() || node.exchange.unfinished {
					soonest = clock().max(1);
				}
			}
			// **DRAINED BEFORE PARKING, AND THE PARK IS BOUNDED WHILE THIS CHANNEL IS HELD.**
			//
			// MEASURED, NOT ASSUMED (2026-09-20). A message the kernel sends on this channel is
			// enqueued - the kernel says `handed to its listener` and reports no error - and this
			// loop does not come back for it: it is parked in `wait_any` with no deadline, and the
			// wake the send issues does not bring it out. The proof is a probe sent at bootstrap,
			// which was not drained when it was sent but seventy lines later, on the first pass that
			// some OTHER handle woke. During bring-up there is always other traffic, so nothing had
			// ever noticed; after the boot settles there is none, and a press sits in the queue for
			// ever.
			//
			// WHOSE DEFECT THAT IS, IS NOT THIS PROGRAM'S, and it is written down where it was
			// found rather than fixed in passing. What this program can do is refuse to sleep
			// unboundedly while it holds a channel somebody may push to: one wake a second, which is
			// the same trade the hot-plug slot poll already makes beside its interrupt, and which
			// bounds the latency of a button press to something a person cannot notice.
			// **AND A HOUSEKEEPING WAKE IS NOT PENDING PROGRESS, WHICH THE KERNEL HAS TO BE TOLD.**
			//
			// A plain `wait_any` deadline counts as work in flight: `sched::min_deadline` skips PERIODIC
			// waiters and nothing else, and `run_until_idle` sleeps to the nearest deadline it returns.
			// A supervisor that re-arms a one-second deadline for ever therefore keeps that loop going for
			// ever - which is the same trap the console loop's note describes, and why ConsoleService polls
			// its framebuffer with `wait_any_periodic`.
			//
			// ONLY WHEN THE POLL IS THE ONLY REASON TO WAKE, though. A retry, a stop deadline or a teardown
			// IS work in flight and has to stay visible as such; when one of those is pending this wait is
			// an ordinary one whose deadline the poll may only shorten.
			let due: u64 = match &sleep_run {
				Some(run) => run.wake_at(),
				None => stored_policy.wake_at(&nodes),
			};
			if due != 0 && (soonest == 0 || due < soonest) {
				soonest = due;
			}
			let mut housekeeping: bool = false;
			if platform_events != 0 {
				if !serve_platform_events(platform_events, &nodes, power, sleep_door, &mut buf) {
					machine_log(b"DeviceManager: the platform-event channel is closed - the power button will do nothing\n");
					close(platform_events);
					platform_events = 0;
				} else {
					let bound: u64 = clock().saturating_add(PLATFORM_POLL_TICKS);
					housekeeping = soonest == 0;
					if soonest == 0 || bound < soonest {
						soonest = bound;
					}
				}
			}
			let ready: i64 = if housekeeping { wait_any_periodic(&waiting[..waiting_count], soonest) } else { wait_any(&waiting[..waiting_count], soonest) };
			if ready != 0 {
				if ready > 0 {
					let at: usize = ready as usize;
					if at >= teardowns_at {
						// A NODE'S OWN HANDLE: a teardown confirmation, a frame, or a driver that ended. Queued on its
						// node like every other event, and `advance` above is what reads it on the next pass.
						let which: usize = teardown_owner[at - teardowns_at];
						node_woke(&mut nodes[which], teardown_kind[at - teardowns_at], waiting[at], &mut buf);
						continue;
					}
					// AND A CONNECTION WHOSE PEER HAS GONE IS GIVEN BACK RATHER THAN WAITED ON AGAIN.
					//
					// A closed channel is readable for ever - that is how `recv` gets to report the
					// closure instead of blocking - so a consumer that exited woke this wait on every
					// pass and the loop spun answering nothing, with the teardown handles behind it
					// starved by a dead handle in front. The serve functions answer whether the peer
					// is still there, and a `false` from a MINTED connection retires it. The two
					// roots are not retired: they are this program's service registrations, not
					// per-client connections, and there is no next client without them.
					// THE AGENT'S OWN HANDLE, ANSWERED WHERE IT IS WAITED ON. Its closing is how this
					// program learns the agent died, and answering that is this program's job because
					// this program is what started it.
					#[cfg(feature = "development")]
					if dev.bootstrap != 0 && at == dev_at {
						dev.supervise(&mut buf, &mut catalogue_clients);
						continue;
					}
					if bus_waited && at == bus_events_at {
						serve_bus_events(bus_events, &mut nodes, &mut catalogue, power, console_input, device_privilege, &mut recovery, &mut stored_policy, &mut buf);
						continue;
					}
					if platform_events != 0 && at == platform_events_at {
						if !serve_platform_events(platform_events, &nodes, power, sleep_door, &mut buf) {
							machine_log(b"DeviceManager: the platform-event channel is closed - the power button will do nothing\n");
							close(platform_events);
							platform_events = 0;
						}
						continue;
					}
					if policy_owner != 0 && at == policy_owner_at {
						continue;
					}
					if policy_waited && (at == policy_at || (at >= policy_clients_at && at < policy_clients_at + policy_slot_count)) {
						let is_root: bool = at == policy_at;
						if !serve_policy_once(waiting[at], is_root, &mut policy_clients, &nodes, &mut stored_policy, &mut buf) && !is_root {
							print(b"DeviceManager: a device-policy client closed its connection; the slot is given back\n");
							policy_clients.retire(policy_slots[at - policy_clients_at]);
						}
					} else if catalogue_admin != 0 && at == catalogue_admin_at {
						if !serve_catalogue_admin_once(waiting[at], &mut catalogue_clients, &mut buf) {
							machine_log(b"DeviceManager: the catalogue's admin root is closed - no further consumer connection can be minted\n");
						}
					} else {
						let is_root: bool = catalogue_service != 0 && at == 1;
						// WHAT THIS CONNECTION WAS MINTED FOR, read from the slot it lives in. The
						// root is not a minted connection and reaches no provider: a request that
						// arrives on it is the supervisor's, and the supervisor asks the ADMIN root
						// for authority rather than using this one.
						let scope: Scope = if is_root { Scope::inventory() } else { catalogue_clients.scope_at(at - catalogue_clients_at) };
						if !serve_catalogue_once(waiting[at], is_root, scope, &mut catalogue_clients, &mut catalogue, &nodes, &mut buf) && !is_root {
							print(b"DeviceManager: a provider-catalogue client closed its connection; the slot is given back\n");
							catalogue_clients.retire(at - catalogue_clients_at);
						}
					}
				}
				continue;
			}
			// **THE SUPERVISOR MESSAGE IS TAKEN, NOT WAITED FOR.** This was `recv_blocking`, and
			// `recv_blocking` is a SECOND WAIT in front of the one wait: on `ERR_WOULD_BLOCK` it
			// calls `wait(channel, 0)` - one handle, no deadline - and stays there until the
			// supervisor speaks. The note forty lines above this loop already states the rule it
			// broke: "One wait, so a catalogue query cannot delay a supervisor message and a
			// supervisor message cannot delay a query", and the same paragraph records what the
			// last second wait cost.
			//
			// MEASURED (2026-09-20), AND IT IS NOT A HYPOTHETICAL. The kernel enqueues a
			// platform event on a channel this program holds and polls, says so, and this loop does
			// not come back for it - not on the wake the send issues and not on the one-second
			// ceiling this pass puts on its own wait, because it is not in that wait at all. A press
			// on the chassis power button sat in a queue for sixty seconds with everything about the
			// delivery working.
			//
			// AN EMPTY READ IS A PASS AND NOT A PARK. The bootstrap handle is in `waiting` like every
			// other; returning to the top means the ONE wait covers it, which is what that rule says.
			let taken: Received = match try_recv(bootstrap, &mut control) {
				Polled::Message { len, handle } => Received::Message { len, handle },
				Polled::Closed => Received::Closed,
				Polled::Empty => continue,
			};
			match taken {
				// WHERE THE SYSTEM VOLUME IS, once it is mounted and before the drivers on it are asked
				// for. A boot that never says leaves every bootstrap device protected.
				Received::Message { len, handle } if control[..len].starts_with(driver_binding::SystemRoot::TAG) => {
					if handle != 0 {
						close(handle);
					}
					recovery.rules.resolve_root(&control[driver_binding::SystemRoot::TAG.len()..len], &probe_devices, &mut nodes);
					report_system_root(recovery.rules.root());
				}
				// HOW OFTEN A DEVICE IS BOUND AGAIN, as an operator set it. The answer goes on the channel that came with it,
				// without waiting: nobody there to take it is somebody who will ask again.
				Received::Message { len, handle } if control[..len].starts_with(service_logic::driver_settings::TAG) => {
					let applied: Option<Vec<u8>> = recovery.rules.install(&control[..len], &mut nodes);
					if handle != 0 {
						if let Some(applied) = applied {
							let _ = try_send(handle, &applied, 0);
						}
						close(handle);
					}
				}
				// WHERE THE STORED POLICY IS READ FROM, ahead of the drivers it decides.
				Received::Message { len, handle } if len == 10 && &control[..10] == b"POLICYTREE" => stored_policy.hold_directory(handle),
				Received::Message { len, handle } if len >= 7 && &control[..7] == b"DRIVERS" => {
					// WHAT THE BUS HAS SAID SO FAR IS TAKEN IN FIRST, so the table phase two goes over is the one it says: a
					// departure ends its node here, and an arrival waits for that pass over the table.
					if bus_events != 0 {
						serve_bus_events(bus_events, &mut nodes, &mut catalogue, power, console_input, device_privilege, &mut recovery, &mut stored_policy, &mut buf);
					}
					// THEN WHAT AN OPERATOR STORED IS READ, AND DECIDED for the disks, which are bound already. Which of them were
					// turned off is answered at once: the supervisor holds a connection to each and gives none of those to a
					// media volume, however far the stop has got.
					stored_policy.read();
					stored_policy.decide_bound(&mut nodes, &mut catalogue, recovery.rules.root());
					// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
					// answers - the peer that could stall this send is the peer that asked for it.
					send_blocking(bootstrap, &policy::exclusions(&nodes, &probe_devices), 0);
					launch_volume_drivers(handle, Some(archive), &mut catalogue, &mut nodes, power, console_input, device_privilege, &mut buf, &mut raw_keys, &mut recovery, &mut stored_policy);
					// AND WHAT THE BUS HAD SAID ABOUT THE ROWS THAT HAD NO NODE YET, now that they have one.
					for index in stored_policy.take_faults() {
						begin_quarantine(index, &mut nodes);
					}
					for index in stored_policy.take_arrivals() {
						admit_arrival(index, &mut nodes, &mut catalogue, power, console_input, device_privilege, &mut recovery, &mut stored_policy);
					}
					// THE DEVELOPMENT AGENT IS STARTED HERE, ONCE, AND NOT BY A DRIVER'S NAME.
					//
					// It used to be started from `route_offers`, the moment a binding whose artifact
					// was called `dev_channel` reported - so the one consumer of the one provider
					// this machine publishes existed only if that exact driver bound, and only for
					// as long as the pass that bound it. It is started now because this is a
					// development image, which is the only thing that is actually true of it, and it
					// finds its provider through the catalogue like everything else. A machine with
					// no development device gets an agent with no wire, which is what an idle
					// subscription is for.
					#[cfg(feature = "development")]
					if dev.bootstrap == 0 {
						dev.storage = service_connect(recovery.storage).unwrap_or(0);
						// INSECURE by name, because that is what this is: an identifier that tells
						// one boot from another, not a secret. Asking for the secure one would
						// refuse on every machine with no hardware random source - which is two of
						// the three architectures - for a number that never needed to be
						// unguessable.
						random_insecure(&mut dev.nonce);
						dev.console_input = console_input;
						match channel_pair_for_catalogue(&mut catalogue_clients, dev_agent_scope()) {
							// SAFETY: `start_dev_agent` maps the agent's ELF and reads it as a
							// slice, which is the one genuinely unsafe thing on this path.
							Some(connection) => dev.bootstrap = start_dev_agent(dev.storage, connection, console_input, &dev.nonce),
							None => print(b"DeviceManager: no catalogue connection for the development agent; it is not started\n"),
						}
						if dev.bootstrap == 0 {
							print(b"DeviceManager: the development agent did not start; the control channel is transport-only\n");
						}
					}
					// NOT CLOSED: `Recovery` holds it, because rebinding a crashed driver means
					// reading its artifact off the volume again. See `Recovery`.
					// THE TAG CARRIES A FACT, NOT A CHANNEL - the network half, the same shape as the
					// display and audio ones below. NetworkService subscribes to the catalogue for
					// its NIC now, so this program routes no frame channel and holds no slot for
					// one; what travels behind the tag is whether this machine has a network driver
					// bound, which the supervisor's driver status view reports.
					let net: [u8; 4] = [b'N', b'E', b'T', u8::from(catalogue.count_of(driver_protocol::provider::NET) > 0)];
					// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
					// answers - the peer that could stall this send is the peer that asked for it.
					send_blocking(bootstrap, &net, 0);
					// THE TAG CARRIES A FACT, NOT A CHANNEL - the display half, for the same reason
					// as the audio one below and with the same shape (2026-09-02). DisplayService
					// subscribes to the catalogue for its device now, so this program routes no
					// display channel and holds no `gpu_client` slot. What travels behind the tag is
					// whether this machine has a display driver bound, which the supervisor's driver
					// status view reports and which only this program knows.
					let display: [u8; 4] = [b'G', b'P', b'U', u8::from(catalogue.count_of(driver_protocol::provider::DISPLAY) > 0)];
					// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
					// answers - the peer that could stall this send is the peer that asked for it.
					send_blocking(bootstrap, &display, 0);
					// AudioService subscribes for its provider too - and the boot hand-off is read
					// POSITIONALLY at every hop, so dropping the message would shift every read
					// after it. What travels behind the tag is the one thing the supervisor did with
					// that handle: whether this machine has a sound driver bound at all, which its
					// driver status view reports and which only this program knows.
					let audio: [u8; 4] = [b'S', b'N', b'D', u8::from(catalogue.count_of(driver_protocol::provider::AUDIO) > 0)];
					// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
					// answers - the peer that could stall this send is the peer that asked for it.
					send_blocking(bootstrap, &audio, 0);
					// THE TAG CARRIES A FACT, NOT A CHANNEL - the pointer half. InputService subscribes
					// to the catalogue for its pointing devices now, so this program routes neither
					// of the two it used to hold and keeps no count of them.
					let pointers: [u8; 6] = [b'I', b'N', b'P', b'U', b'T', u8::from(catalogue.count_of(driver_protocol::provider::INPUT) > 0)];
					// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
					// answers - the peer that could stall this send is the peer that asked for it.
					send_blocking(bootstrap, &pointers, 0);
					// USB consumers subscribe themselves; only the driver-status fact crosses this wire.
					let usb: [u8; 4] = [b'U', b'S', b'B', u8::from(catalogue.count_of(driver_protocol::provider::USB_BUS) != 0)];
					// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
					// answers - the peer that could stall this send is the peer that asked for it.
					send_blocking(bootstrap, &usb, 0);
					// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
					// answers - the peer that could stall this send is the peer that asked for it.
					send_blocking(bootstrap, b"USBBUS", 0);

					// the xhci driver's pointer-event channel (a USB pointing device;
					// InputService folds it alongside the virtio pointer's).
					let usb_pointers: [u8; 7] = [b'I', b'N', b'P', b'U', b'T', b'2', u8::from(catalogue.count_of(driver_protocol::provider::POINTER) > 0)];
					// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
					// answers - the peer that could stall this send is the peer that asked for it.
					send_blocking(bootstrap, &usb_pointers, 0);
					// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
					// answers - the peer that could stall this send is the peer that asked for it.
					send_blocking(bootstrap, b"KEYS", raw_keys);
					// SUPERVISOR-WAIT-OK: the same handshake. The trusted sink's consumer, once and to the supervisor
					// alone, which hands it to InputService's protected path.
					send_blocking(bootstrap, b"TRUSTEDKEYS", TRUSTED_KEY_CONSUMER.swap(0, core::sync::atomic::Ordering::Relaxed));
				}
				// The development agent's launcher, delivered once PermissionManager is up.
				// Forwarded rather than held: this program has no use for it, and the agent
				// could not have been given one when it started.
				#[cfg(feature = "development")]
				Received::Message { len, handle } if len >= 7 && &control[..7] == b"DEVPERM" => dev.hold_launcher(handle),
				// A SHIPPING BOOT STILL RECEIVES BOTH. ServiceManager sends them whenever
				// PermissionManager comes up and its own comment says a boot with no agent ignores
				// them - so they are consumed and closed here. Without this arm they fall through
				// to the catch-all below, which reads any other message as "stop" and takes
				// DeviceManager down with the first one.
				#[cfg(not(feature = "development"))]
				Received::Message { len, handle } if (len >= 7 && &control[..7] == b"DEVPERM") || (len >= 6 && &control[..6] == b"DEVREG") => {
					if handle != 0 {
						close(handle);
					}
				}
				// The other end of the channel ProcessService already holds, so a launch can
				// ask the registry whether it has a generation of the artifact it is about to
				// read off the volume.
				#[cfg(feature = "development")]
				Received::Message { len, handle } if len >= 6 && &control[..6] == b"DEVREG" => dev.hold_registry(handle),
				// The operator endpoint and this program's own ConfigService connection, both
				// arriving after ConfigService exists - which cannot be at this program's own
				// bootstrap, because ConfigService depends on the block driver this program binds.
				// THE ACPI SERVICE'S ADMIN CONNECTION, after each of its starts: the one before it served an instance that ended.
				Received::Message { len, handle } if len == 4 && &control[..4] == b"ACPI" => {
					let old: u64 = ACPI_ADMIN.swap(handle, core::sync::atomic::Ordering::AcqRel);
					if old != 0 {
						close(old);
					}
					print(b"DeviceManager: the ACPI service's admin connection arrived\n");
				}
				Received::Message { len, handle } if len >= 6 && &control[..6] == b"POLICY" && len < 9 => {
					policy_service = handle;
				}
				Received::Message { len, handle } if len >= 9 && &control[..9] == b"POLICYCFG" => {
					// AND IT IS THE LIVE OWNER FROM HERE ON. What this boot started was decided before it started, so nothing
					// is decided again: see `StoredPolicy::take_owner`.
					if handle != 0 {
						stored_policy.take_owner(handle, &mut nodes, &mut catalogue, recovery.rules.root(), &mut policy_clients);
					}
				}
				// A RESTORE'S LAST STEP BEFORE MEMORY IS REPLACED: every binding stopped as a shutdown stops them - and this
				// program goes on, to be replaced with the rest.
				Received::Message { len, handle } if sleep::is_stop_all(&control[..len]).is_some() => {
					if handle != 0 {
						close(handle);
					}
					let correlation = sleep::is_stop_all(&control[..len]).unwrap_or(0);
					print(b"DeviceManager: a restore stops every binding before memory is replaced\n");
					stop_all(&mut nodes, &mut catalogue, driver_binding::StopIntent::Shutdown, &mut buf);
					if let Some(answer) = sleep::answer_stopped(correlation, &nodes)
						&& !send_with_room(bootstrap, &answer, 0)
					{
						print(b"DeviceManager: the restore's stop answer could not reach ServiceManager\n");
					}
				}
				// THE SLEEP'S DRIVER STEP, asked by ServiceManager: answered at once for a check and for a resume with nothing
				// suspended, and by the step itself, once it is over, for the rest.
				Received::Message { len, handle } if sleep::is_request(&control[..len]) => {
					if handle != 0 {
						close(handle);
					}
					if let Some(answer) = sleep::request(&mut sleep_run, &mut nodes, &control[..len])
						&& !send_with_room(bootstrap, &answer, 0)
					{
						print(b"DeviceManager: a sleep answer could not reach ServiceManager\n");
					}
				}
				Received::Message { .. } => {
					// THE DRIVERS GO DOWN BEFORE THIS PROGRAM DOES, and in reverse dependency
					// order. Answering the supervisor first and exiting would drop every driver
					// channel at once, which is a forced revocation dressed up as a shutdown.
					stop_all(&mut nodes, &mut catalogue, driver_binding::StopIntent::Shutdown, &mut buf);
					// SUPERVISOR-WAIT-OK: the supervisor drove this handshake and is waiting for exactly these
					// answers - the peer that could stall this send is the peer that asked for it.
					send_blocking(bootstrap, b"DeviceManager: stopped", 0);
					break;
				}
				Received::Closed => {
					// The supervisor is gone and there is nobody left to answer, but the devices are
					// still live and still this program's to quieten.
					stop_all(&mut nodes, &mut catalogue, driver_binding::StopIntent::Shutdown, &mut buf);
					break;
				}
			}
		}
	}
	exit();
}

// Phase 1: enumerate the kernel device table and spawn the bootstrap block
// driver (virtio_blk) for each disk it backs, from the init package, handing it only that
// device's MMIO capability and info. Each disk's block-read service channel is routed up
// (system / media / iso / udf, in discovery order). The non-bootstrap drivers are skipped
// here - they load from the volume in phase 2, once it is mounted.
fn launch_boot_drivers(package: &Package, catalogue: &mut Catalogue, nodes: &mut Vec<Node>, power: u64, console_input: u64, device_privilege: u64, buf: &mut [u8], boot_blocks: &mut Vec<u64>, probe_blocks: &mut Vec<u64>, probe_devices: &mut Vec<driver_binding::BindingId>) {
	let count: u64 = device_count();
	// ONE NODE PER BOOTSTRAP DEVICE, and they come up TOGETHER. Four disks used to be bound
	// one after another, each waiting out its own handshake before the next was started; they
	// are independent devices and there was never a reason for the fourth to wait on the first.
	// NODES OUTLIVE BRING-UP. They were locals in each phase, so a device could be supervised
	// only while the function that bound it was still running - which is until the boot chain
	// moves on. A node is per-DEVICE and lives for the life of this program, which is what M2 of
	// the transactional-bind milestone says it is and what a heartbeat needs it to be.
	let first_node: usize = nodes.len();
	let mut i: u64 = 0;
	while i < count {
		let mut info: DeviceInfo = DeviceInfo::default();
		if !device_info(i, &mut info) {
			i += 1;
			continue;
		}
		// PHASE ONE IS WHAT THE MANIFEST PINS INTO `init.pkg`, rather than the name `virtio_blk`
		// written here. That is the milestone's bootstrap exception stated as a rule: only a
		// driver that provides a disk may be pinned, and `system-manifest` refuses any other.
		let Some(entry) = registry_entry(&info) else {
			i += 1;
			continue;
		};
		if !entry.bootstrap || nodes.len() >= MAX_NODES_IN_FLIGHT {
			i += 1;
			continue;
		}
		let mut node = Node::new(i, &info, alloc::vec![entry]);
		// Their dependencies are checked against the catalogue like later bindings.
		// Keep pending nodes so another boot driver's publication can satisfy them.
		// A NODE WHOSE BIND FAILED AND WHOSE TEARDOWN HAS NOT CONFIRMED IS STILL KEPT.
		//
		// The node owns the Process and Claim handles of a teardown in flight, so dropping it
		// here would drop them: the child would never be reaped, the claim would be released by
		// the last close instead of by a confirmation nobody read, and the device would go back
		// into circulation with no record of whether it was quiet. Kept, pumped, and resolved
		// like any other node in `Stopping`.
		if gate_on_requirements(&mut node, entry, catalogue) {
			if let Some(elf) = package.lookup(entry.artifact) {
				begin_bind(&mut node, &info, elf, entry.name, 0, power, console_input, device_privilege, None);
			} else {
				node.record.record_failure(FailureCause::DriverMissing);
			}
		}
		nodes.push(node);
		i += 1;
	}
	// THE CENTRAL WAIT, and every disk answers into it. A driver that never reports in costs
	// its own share of the boot window and nothing else's.
	while pump(nodes, first_node, catalogue, buf) {
		// WHAT ARRIVED AND WHAT WENT AWAY, once per pass - see `settle_dependencies`.
		settle_dependencies(nodes, catalogue);
		// AND A NODE PARKED ON SOMEBODY ELSE'S RELEASE LOOKS AT THE CLAIM AGAIN.
		//
		// This is the re-read `BindStart::WaitingForTheClaim` promises, and nothing performed it
		// on this phase: the node has no binding and no teardown, so it produces no event and no
		// `Step`, and the only retry arm below consumes a `Step::Again` a passive node cannot
		// answer with. A boot device briefly held by somebody else's teardown was therefore
		// kept, waited for, and never bound. Bounded by the kernel's latched release deadline -
		// `observe_claim` answers `Terminal` once it passes, which ends the node rather than
		// parking it again.
		for at in first_node..nodes.len() {
			let due: u64 = nodes[at].retry_due_in_this_pass();
			if !(nodes[at].restart_requested && !nodes[at].retries.carried) && !(due != 0 && clock() >= due) {
				continue;
			}
			nodes[at].restart_requested = false;
			let Some(entry) = nodes[at].candidates.get(nodes[at].candidate).copied() else { continue };
			if !gate_on_requirements(&mut nodes[at], entry, catalogue) {
				continue;
			}
			let Some(elf) = package.lookup(entry.artifact) else {
				nodes[at].retry_at = 0;
				nodes[at].waiting_for_claim = false;
				nodes[at].record.record_failure(FailureCause::DriverMissing);
				continue;
			};
			let info = nodes[at].info;
			begin_bind(&mut nodes[at], &info, elf, entry.name, 0, power, console_input, device_privilege, None);
		}
		for at in first_node..nodes.len() {
			let name: &[u8] = nodes[at].driver_name();
			match advance(&mut nodes[at], name, catalogue) {
				Step::Waiting => {}
				Step::Online => {
					// PUBLISHED, NOT ROUTED. Everything a committed binding offered goes into
					// the catalogue with an identity this service minted; who gets which is a
					// question asked once below, over everything that came up, rather than at
					// the moment each driver happened to answer.
					nodes[at].offers.close_all();
				}
				// A BOOT DRIVER HAS ONE CANDIDATE, so the two rollback answers differ only in
				// whether another attempt follows. `Again` waits out its backoff and the loop above
				// re-opens the same entry; the rest is terminal for this device and the boot goes on
				// without that disk.
				Step::Again => {}
				// RESTING IS NOT A VERDICT THIS PHASE ACTS ON either: a boot driver an operator
				// disabled, or one parked on a provider that went away, keeps its cursor and is
				// revived by whatever asked for the stop. See `Step::Resting`.
				Step::NextCandidate | Step::Done | Step::Resting => {}
			}
		}
	}
	// WHO GETS WHICH DISK, asked once over everything that came up rather than as each driver
	// answered. The first virtio-blk disk is the writable system volume; a second is routed up
	// as the read-only FAT media volume, a third as the ISO9660 volume, a fourth as the UDF
	// volume.
	//
	// STILL BY ARRIVAL ORDER, AND THAT IS THE NEXT ITEM'S SUBJECT, not this one's. What has
	// changed is that the order is now a decision made in one place over a catalogue, instead
	// of four named variables filled by whichever driver finished first - which is what has to
	// be true before a ROLE can replace it.
	report_catalogue(catalogue, b"after the boot devices");
	// ONE LOOP OVER THE TAGS THE WIRE HAS, taking by lowest bus address. The count comes from
	// the wire's own list; nothing here decides how many disks a machine may have.
	// ONE PROBE CONNECTION PER BLOCK PROVIDER, MINTED BEFORE THE ROLES TAKE THEIRS.
	//
	// The system volume was whichever block provider came first by bus address: a paired volume
	// at a later address was never considered, and a machine whose first disk is not the system
	// one had no system volume at all. The PROBE belongs to StorageService - it is what parses a
	// LiberFS superblock - and what it was missing is anything to probe.
	//
	// MINTED, NOT DUPLICATED. A duplicate of a role's channel shares that role's reply queue,
	// which is the failure the whole per-consumer factory exists to prevent; these are fresh
	// connections through `CONNECT`, so the instance that probes them competes with nobody.
	// Taken first because `take` moves the offered channel and this asks the same binding.
	// ONE PER PROVIDER THIS MACHINE HAS, not one per slot this program declared. The list grows
	// to whatever the catalogue holds under each binding's declared provider bounds.
	// IN THE SAME ORDER THE HAND-OFF BELOW USES, WHICH WAS NOT TRUE (fixed 2026-09-04).
	//
	// This walked `entries` in SLOT order, which is publication order - slots are filled as
	// drivers report `READY` - while the `take` loop below picks the lowest bus address each
	// time. A disk at a higher address whose driver finished first therefore held a lower slot,
	// and the two lists disagreed about which provider index `i` names. Nothing was wrong while
	// the probes were matched by uuid and the roles by position, because neither read the other;
	// M2's format routing indexes ONE by the other, so the alignment has to be real before it
	// can be relied on.
	let mut block_entries: Vec<usize> = catalogue.entries.iter().enumerate().filter(|(_, entry)| entry.as_ref().is_some_and(|held| held.kind == driver_protocol::provider::BLOCK)).map(|(index, _)| index).collect();
	driver_binding::sort_probe_slots(&mut block_entries, &catalogue.entries, |provider| provider.id);
	for found in block_entries {
		// AND WHOSE DISK EACH POSITION IS, a position whose connection could not be minted included: the
		// supervisor names the disk the system volume is on by its position here, and publications and
		// slots change after this while the device behind a position does not.
		let Some(device) = catalogue.entries[found].as_ref().map(|provider| provider.id.binding) else { continue };
		let minted = mint_connection(catalogue, nodes, found);
		// ALLOC-OK: one per block provider, and the catalogue that holds them is bounded.
		if probe_blocks.try_reserve(1).is_err() || probe_devices.try_reserve(1).is_err() {
			print(b"DeviceManager: no room to record a probe connection for a block provider; it is published and unprobed\n");
			close(minted);
			break;
		}
		probe_blocks.push(minted);
		probe_devices.push(device);
	}
	// GLOBAL ON PURPOSE: this caller is choosing AMONG every block provider the boot found, by bus
	// address, which is what `take` is for. It is the last take in this program - the origin-scoped
	// one it used to be contrasted with is gone, along with the consumer that needed it.
	loop {
		let taken = catalogue.take(driver_protocol::provider::BLOCK);
		if taken == 0 {
			break;
		}
		// ALLOC-OK: one per block provider, bounded by the catalogue that holds them.
		if boot_blocks.try_reserve(1).is_err() {
			print(b"DeviceManager: no room to record a block provider for the hand-off; it stays published and unmounted\n");
			close(taken);
			break;
		}
		boot_blocks.push(taken);
	}
}

// Phase 2: now that the system volume is mounted, load each non-bootstrap
// driver from vol://system/drivers/ through the StorageService client `storage` and spawn
// it with its device's MMIO capability. Their control / event channels are handed back for
// NetworkService, ConsoleService, AudioService, InputService and the USB StorageService
// instance, plus the xHCI driver's USB bus query channel (for the `lsusb` inventory) and
// its pointer-event channel (a USB pointing device, folded by InputService), and the
// merged raw-key consumer fed by every keyboard driver.
// Tracks each device's state and prints a summary.
#[allow(clippy::too_many_arguments)]
// THE TRUSTED KEY SINK'S PRODUCER, which only the physical keyboard drivers are handed - see `begin_bind`.
// Its consumer goes to InputService's protected path alone, under `TRUSTEDKEYS`.
static TRUSTED_KEY_PRODUCER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
// THE SLEEP BUTTONS' DOOR and THE CLOCK SOURCE'S PRIVILEGE, as ServiceManager handed them: a control-method sleep
// button's driver is minted a `system-sleep` connection from the first, a Time and Alarm Device's driver a duplicate of
// the second - see `begin_bind`. Zero when the boot granted none.
static SLEEP_DOOR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
// THE BUTTONS' SLEEP CONNECTIONS MINTED AHEAD by ServiceManager - see the manifest's `SLEEPPOOL`: one taken per button
// bound, never waiting on ServiceManager, which may be waiting on this program.
static SLEEP_POOL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// A `system-sleep` CONNECTION FOR A BUTTON'S DRIVER: one minted ahead while any is left, and from the door after - by then
// ServiceManager's bring-up is long over and it answers the door from its standing loop.
fn button_sleep_connection() -> Option<u64> {
	let pool: u64 = SLEEP_POOL.load(core::sync::atomic::Ordering::Relaxed);
	if pool != 0 {
		let mut buf = [0u8; 8];
		match try_recv_caps(pool, &mut buf) {
			PolledCaps::Message { handles, .. } => {
				let mut taken = handles.as_slice().iter().copied();
				let first = taken.next();
				for leftover in taken {
					close(leftover);
				}
				if let Some(connection) = first.filter(|&handle| handle != 0) {
					return Some(connection);
				}
			}
			PolledCaps::Empty | PolledCaps::Closed => {
				close(pool);
				SLEEP_POOL.store(0, core::sync::atomic::Ordering::Relaxed);
			}
		}
	}
	let door: u64 = SLEEP_DOOR.load(core::sync::atomic::Ordering::Relaxed);
	if door == 0 { None } else { service_connect(door) }
}
static CLOCK_SOURCE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
// THE ACPI SERVICE, as ServiceManager handed it over after the service's start: a connection of its `acpi-admin` root,
// through which this program asks for node channels and hands over the connections the service holds. Replaced at every
// relaunch; 0 when there is none.
static ACPI_ADMIN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
// AN INSTANCE'S "NAMESPACE LOADED" REPORT not yet acted on - it may arrive before that instance's connection does, and
// is acted on once both have - and the instance acted on last.
static ACPI_REPORT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static ACPI_LOADED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static TRUSTED_KEY_CONSUMER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn launch_volume_drivers(storage: u64, boot_package: Option<&[u8]>, catalogue: &mut Catalogue, nodes: &mut Vec<Node>, power: u64, console_input: u64, device_privilege: u64, buf: &mut [u8], raw_keys: &mut u64, recovery: &mut Recovery, stored_policy: &mut StoredPolicy) {
	unsafe {
		let (key_producer, key_consumer): (u64, u64) = match channel() {
			Some(pair) => pair,
			None => return,
		};
		*raw_keys = key_consumer;
		if let Some((trusted_producer, trusted_consumer)) = channel() {
			TRUSTED_KEY_PRODUCER.store(trusted_producer, core::sync::atomic::Ordering::Relaxed);
			TRUSTED_KEY_CONSUMER.store(trusted_consumer, core::sync::atomic::Ordering::Relaxed);
		}
		let count: u64 = device_count();
		// per-device state, sized by what the kernel actually discovered - the bus is
		// the only bound, never an artificial cap that would silently skip devices.
		let mut state: Vec<u8> = alloc::vec![STATE_UNKNOWN; count as usize];
		// ONE NODE PER DEVICE WITH SOMETHING TO TRY, all in flight together.
		//
		// This used to be a loop that bound one device at a time, each waiting out its own
		// handshake. The devices are independent - a sound card has nothing to say about a network
		// card - and the only thing that made them sequential was where the wait was written.
		let first_node: usize = nodes.len();
		let mut i: u64 = 0;
		while i < count {
			let idx: usize = i as usize;
			let mut info: DeviceInfo = DeviceInfo::default();
			// A ROW WHOSE DEVICE HAS LEFT is still a row, and there is nothing in it to start a driver for.
			if !device_info(i, &mut info) || info.on_bus == 0 {
				i += 1;
				continue;
			}
			let candidates = registry_candidates(&info);
			if candidates.is_empty() {
				// Present and unsupported. Recorded rather than skipped: an unbound device is a
				// fact about this system, and leaving it out of the summary is what made it
				// indistinguishable from a driver that failed to load.
				state[idx] = STATE_UNBOUND;
				i += 1;
				continue;
			}
			if candidates[0].bootstrap {
				// Opened in phase 1, before there was a volume to load from. What became of it is read
				// off its node once this phase is over.
				state[idx] = STATE_FAILED;
				i += 1;
				continue;
			}
			// NOR A ROW THAT HAS A NODE ALREADY: a disk's, which left before this and whose place something else has taken.
			// That arrival is on its way here, and it is what replaces the node - see `admit_arrival`.
			if nodes.len() >= MAX_NODES_IN_FLIGHT || nodes[..first_node].iter().any(|node| node.index == i) {
				i += 1;
				continue;
			}
			state[idx] = STATE_FAILED;
			nodes.push(Node::new(i, &info, candidates));
			i += 1;
		}
		// EVERY NODE IS DECIDED BEFORE THE FIRST IS STARTED: what an operator stored about each device, and how often it is
		// bound again.
		stored_policy.decide_unbound(&mut nodes[first_node..]);
		recovery.rules.govern(&mut nodes[first_node..]);
		// Open the first candidate on every node. A device whose first candidate cannot even be
		// opened falls through to the next one in the loop below, exactly as it did when this was
		// sequential.
		for at in first_node..nodes.len() {
			if nodes[at].record.state == BindingState::Unbound {
				start_candidate_at(nodes, at, storage, boot_package, key_producer, power, console_input, device_privilege, catalogue, &mut state);
			}
		}
		while pump(nodes, first_node, catalogue, buf) {
			// WHAT ARRIVED AND WHAT WENT AWAY - see `settle_dependencies`. A node it wakes asks for
			// one attempt the same way an operator's retry does, and this is where that is spent:
			// the node is `Unbound` and the bind that starts it is this phase's.
			settle_dependencies(nodes, catalogue);
			for at in first_node..nodes.len() {
				if nodes[at].restart_requested && !nodes[at].retries.carried && nodes[at].binding.is_none() && nodes[at].teardown.is_none() {
					nodes[at].restart_requested = false;
					start_candidate_at(nodes, at, storage, boot_package, key_producer, power, console_input, device_privilege, catalogue, &mut state);
				}
				// AND THE OTHER REASON A NODE IS WAITING TO BE LOOKED AT AGAIN - see
				// `Node::waiting_for_claim`. The same re-read phase one performs, reached through
				// the ordinary candidate path because this phase has the volume to read from.
				let due: u64 = nodes[at].retry_due_in_this_pass();
				if due != 0 && clock() >= due {
					start_candidate_at(nodes, at, storage, boot_package, key_producer, power, console_input, device_privilege, catalogue, &mut state);
				}
			}
			for at in first_node..nodes.len() {
				let name: &[u8] = nodes[at].driver_name();
				match advance(&mut nodes[at], name, catalogue) {
					Step::Waiting => {}
					Step::Online => {
						state[nodes[at].index as usize] = STATE_ONLINE;
						route_offers(&mut nodes[at], name);
					}
					// The same candidate, once more, when the loop above finds it due.
					Step::Again => {}
					// EACH CANDIDATE IN TURN, most specific first, and the next one only after the
					// last is gone - which the rollback has just guaranteed. Every rejection is
					// said: which driver, and why. A fallback that quietly succeeds hides the fact
					// that the preferred driver did not, which is how a machine comes to run on its
					// second choice for months with nobody aware of it.
					Step::NextCandidate => {
						print(b"DeviceManager: ");
						print(name);
						print(b" did not bind; its resources are released and the next candidate follows\n");
						spend_candidate(&mut nodes[at]);
						// THE SAME RULE IN THE OTHER HANDLER - see `Node::retry_once`. Both advance
						// the cursor and both start the next entry, so a one-shot honoured in only
						// one of them is a one-shot that depends on which loop the node was in.
						if nodes[at].finish_operator_attempt() {
							print(b"DeviceManager: the attempt an operator asked for is spent; the next candidate is not started automatically\n");
						} else if nodes[at].candidate < nodes[at].candidates.len() {
							start_candidate_at(nodes, at, storage, boot_package, key_producer, power, console_input, device_privilege, catalogue, &mut state);
						}
					}
					Step::Done | Step::Resting => {}
				}
			}
		}
		// A BOOTSTRAP DEVICE IS ONLINE WHEN ITS NODE IS, by the kernel's device index: one that never
		// bound, or stopped since, is a device with a driver that is not running.
		for node in nodes[..first_node].iter().filter(|node| node.record.state == BindingState::Online) {
			state[node.index as usize] = STATE_ONLINE;
		}
		report_state(&state);
		// KEPT, NOT CLOSED - see `Recovery`. A driver that crashes after coming online is rebound by
		// the standing loop, and an input driver's key sink is minted from this end.
		recovery.storage = storage;
		recovery.key_producer = key_producer;
		// KEPT FOR THE REBIND THAT CANNOT READ THE VOLUME - see `Recovery`.
		recovery.package_bytes = boot_package.map_or(0, |bytes| bytes.as_ptr() as u64);
		recovery.package_len = boot_package.map_or(0, <[u8]>::len);
		recovery.state = state;
		report_catalogue(catalogue, b"after every device");
	}
}

// A DRIVER'S NAME AS THE REPORT NAMES IT, not as the manifest keys it.
//
// The registry identifier is `virtio_blk`; every driver's own line, the kernel's device inventory and
// `lsdev` all say `virtio-blk`. DeviceManager printed the raw identifier in its failure, restart and
// give-up lines, so one boot could name one driver two ways - a driver that fails once and later
// binds appeared under both spellings, and a reader matching them up has to know that the two are one
// thing. One report, one name.
fn print_driver_name(name: &[u8]) {
	let mut out = [0u8; 64];
	let n = name.len().min(out.len());
	for (at, byte) in name[..n].iter().enumerate() {
		out[at] = if *byte == b'_' { b'-' } else { *byte };
	}
	print(&out[..n]);
}

// Read this node's current candidate off the volume and open a bind with it.
//
// THE ELF IS UNMAPPED THE MOMENT THE SPAWN IS DONE WITH IT. `sys_process_load` copies the whole
// image into a kernel buffer before the loader touches it, so the mapping is needed for the
// duration of one syscall - not, as it was, for the whole handshake. That is what makes a dozen
// devices coming up at once cost one mapping at a time rather than a dozen.
#[allow(clippy::too_many_arguments)]
// `start_candidate` for `nodes[at]`, with the live controllers its connections are on.
#[allow(clippy::too_many_arguments)]
unsafe fn start_candidate_at(nodes: &mut [Node], at: usize, storage: u64, package: Option<&[u8]>, key_producer: u64, power: u64, console_input: u64, device_privilege: u64, catalogue: &mut Catalogue, state: &mut [u8]) {
	let publishers = publishers_for(nodes, &nodes[at]);
	unsafe { start_candidate(&mut nodes[at], storage, package, key_producer, power, console_input, device_privilege, catalogue, &publishers, state) }
}

#[allow(clippy::too_many_arguments)]
unsafe fn start_candidate(node: &mut Node, storage: u64, package: Option<&[u8]>, key_producer: u64, power: u64, console_input: u64, device_privilege: u64, catalogue: &mut Catalogue, publishers: &[Publisher], state: &mut [u8]) {
	unsafe {
		// A STORED DISABLE PARKS THE NODE; IT DOES NOT SPEND A CANDIDATE.
		//
		// The refusal used to be made inside `begin_bind`, which answers `false` for it - the same
		// answer a claim that was refused and a spawn that failed give. The caller reads that as
		// "this candidate did not work" and moves to the next one, so one policy-disabled recovery
		// walked the whole candidate list and left `node.candidate` past its end. A later enable then
		// reached `Unbound` with nothing left to launch: the persistence fix would have made the
		// device unrecoverable.
		//
		// A policy disable is a property of the NODE, not of any one candidate, so it is answered
		// here - before the list is consulted at all - and the cursor is untouched.
		if node.disabled_by_policy {
			node.record.move_to(BindingState::Disabled, None);
			return;
		}
		// AND ONE THAT IS NOT KNOWN YET LEAVES IT EXACTLY WHERE IT IS, for the same reason: not knowing is not permission,
		// and it is not an attempt either. Whatever asked for this start is answered when the records are - see
		// `Node::policy_pending`.
		if node.policy_pending {
			return;
		}
		// WHETHER THE LAST THING THAT WENT WRONG WAS A MISSING ARTIFACT, so exhaustion can say which
		// of the two failures it was. See the block at the top of the loop.
		let mut missing = false;
		loop {
			if node.candidate >= node.candidates.len() {
				// CANDIDATES EXHAUSTED IS A TERMINAL STATE, AND IT WAS NOT BEING RECORDED.
				//
				// A `read_driver` failure updated only the old byte-state array and moved on, so a
				// node whose every candidate was absent from the volume stayed `Unbound` with no
				// cause on the externally served record - and `driver-missing` is a cause M1 names
				// precisely so an operator can tell a packaging fault from a driver that ran and
				// failed. Recorded here rather than at each miss, because "this one is not there" is
				// only a failure of the NODE once there is nothing else to try.
				// AND THE MOVE'S ANSWER IS READ. It was discarded, and the transition it attempts -
				// `Unbound -> Failed` - was not in the table at all, so the record stayed `Unbound`
				// with no cause: the one state that says a packaging fault happened here was the one
				// that could not be reached. The edge exists now; reading the answer is what stops
				// the next reader from having to find that out again.
				// FROM WHEREVER THE ATTEMPT STARTED, not only from the two states a fresh node is in
				// (corrected 2026-09-03). The standing loop starts a candidate from an expired
				// `Backoff` and from an operator retry out of `Failed`, and a `select` can move the
				// cursor to a candidate whose artifact is not on the volume - so the guard that
				// admitted only `Unbound` and `DependencyPending` left the `Backoff` node parked
				// with its `retry_at` already cleared, which is a node nothing will ever wake, and
				// the `Failed` node carrying the previous candidate's cause.
				if missing && !node.record.record_failure(FailureCause::DriverMissing) {
					print(b"DeviceManager: a device whose every candidate artifact is missing could not be recorded as failed\n");
				}
				node.call_off();
				return;
			}
			// THE COUNT ENDS IT AND THE TIME ONLY MOVES IT - see `restarts`. What the count refuses has failed; what the chain
			// has no time left for waits for one of its own.
			if node.allowance(clock()).is_none() {
				node.call_off();
				let cause = node.record.failure.unwrap_or(FailureCause::HandshakeTimeout);
				node.record.record_failure(cause);
				return;
			}
			if node.incident.opened && !node.incident.allows_backoff(0) {
				node.carry_over();
				return;
			}
			let entry = node.candidates[node.candidate];
			let driver_name: &[u8] = entry.name;
			// PARKED RATHER THAN LAUNCHED AND FAILED. Asked at every attempt, including a backoff
			// expiry, because a requirement can go away during a teardown and the event that said
			// so is spent by the time the delay ends.
			if !gate_on_requirements(node, entry, catalogue) {
				return;
			}
			// **AND THE INIT PACKAGE IS TRIED WHEN THE VOLUME CANNOT ANSWER.**
			//
			// A rebind reads the artifact off the system volume, which is right for every driver
			// except the one that SERVES it: that provider going down takes the volume with it, and
			// the bytes needed to bring it back are on the volume that is gone. Phase one started
			// exactly these drivers from the init package, for the same reason a rebind needs it -
			// no volume is mounted then either - so the fallback is not a second source of truth,
			// it is the FIRST one, used again.
			//
			// Measured on all three architectures (2026-09-21): one missed heartbeat ended with four
			// `restarting virtio-blk`, four `is named by the registry and not on the volume`, and
			// `0 of 0 device(s) online` on a disk the machine had been reading a second earlier.
			// KEYED BY ARTIFACT, WHICH IS WHAT A PACKAGE HOLDS. The volume is read by the entry's
			// NAME and the package by its ARTIFACT - phase one uses the second, and a fallback that
			// used the first looked the driver up under a key no archive has.
			let from_package: Option<&[u8]> = package.and_then(|archive| Package::parse(archive)).and_then(|parsed| parsed.lookup(entry.artifact));
			let Some((file, mapped, size)) = read_driver(storage, driver_name) else {
				if let Some(elf) = from_package {
					print(b"DeviceManager: ");
					print_driver_name(driver_name);
					print(b" is not readable on the volume; starting it from the init package this boot came up on\n");
					let info = node.info;
					let started = begin_bind(node, &info, elf, driver_name, key_producer, power, console_input, device_privilege, Some((&mut *catalogue, publishers)));
					if matches!(started, BindStart::Opened | BindStart::WaitingForTheClaim | BindStart::OutOfTime) || node.teardown.is_some() {
						return;
					}
					node.candidate += 1;
					continue;
				}
				// The registry names an artifact the volume does not have. That is the image
				// disagreeing with itself, not a driver that ran and failed, and the two are worth
				// telling apart: one is a packaging fault and the other is a bug.
				state[node.index as usize] = STATE_DRIVER_MISSING;
				missing = true;
				print(b"DeviceManager: ");
				print_driver_name(driver_name);
				print(b" is named by the registry and not on the volume; trying the next candidate\n");
				// NOTHING RAN, SO NOTHING IS SPENT AND NOTHING IS GIVEN BACK: the count stands, and so do an
				// operator's one attempt and a sleep's free one, for the candidate that does start.
				node.candidate += 1;
				continue;
			};
			let elf: &[u8] = core::slice::from_raw_parts(mapped as *const u8, size);
			let info = node.info;
			let started = begin_bind(node, &info, elf, driver_name, key_producer, power, console_input, device_privilege, Some((&mut *catalogue, publishers)));
			unmap_object(file);
			close(file);
			// A TEARDOWN IN FLIGHT IS NOT A CANDIDATE THAT FAILED YET. Moving to the next entry here
			// would start a second bind on a device whose first one has not been given back - the
			// claim not confirmed `Free`, the child not confirmed dead. The central wait resolves it
			// and answers `NextCandidate` when it has, which is where the candidate advances.
			//
			// AND NEITHER IS A CLAIM SOMEBODY ELSE IS STILL RELEASING (2026-09-01). That answer used
			// to be the same `false` as a refusal, so every pass over a `Releasing` device spent one
			// more candidate; once the cursor ran off the end the standing loop's retry started
			// nothing, because there was nothing left to start. A device briefly held by a teardown
			// could therefore exhaust its whole candidate list and never bind - a transient state
			// made permanent. The cursor stays where it is and the node waits in `Backoff`.
			// NOR IS ONE ITS CHAIN HAD NO TIME FOR: it is started in a later one.
			if matches!(started, BindStart::Opened | BindStart::WaitingForTheClaim | BindStart::OutOfTime) || node.teardown.is_some() {
				return;
			}
			// It could not even be opened - the claim refused, the spawn refused. `begin_bind` has
			// already put the node where the table says that belongs, so the only question left is
			// whether there is another candidate to try.
			//
			// AND THIS CANDIDATE'S CAUSE IS NOT A MISSING ARTIFACT, WHICH THE FLAG WAS NEVER CLEARED
			// TO SAY (2026-09-03). The flag's own comment reads "whether the LAST thing that went
			// wrong was a missing artifact"; it was only ever set, so any earlier absent candidate
			// made it true for the rest of the traversal. On the ordinary mixed list - one artifact
			// the volume does not have, then one it has whose protocol note this build does not
			// speak - `begin_bind` correctly recorded `protocol-mismatch`, and the exhaustion arm
			// below then overwrote it with `driver-missing` against a record whose `driver_name`
			// names the artifact that WAS read. An operator was told the file is absent about a file
			// this manager opened, which is the one question M3's cause exists to answer.
			missing = false;
			// The same rule as the missing-artifact advance above: a candidate that could not be
			// STARTED spends nothing. The operator's flag itself is consumed where an attempt actually
			// ends - the two `Step::NextCandidate` handlers - and when a bind comes online.
			node.candidate += 1;
		}
	}
}

// ROUTED BY WHAT THE PROVIDER IS, not by which driver sent it and in what order.
//
// Every one of these used to be "the handle that came with the report", with the xHCI driver's
// extra two told apart by the literal bytes `USBBUS` and `POINTER` in the messages that followed -
// so what a capability was for was decided by parsing a string the driver chose.
#[allow(clippy::too_many_arguments)]
fn route_offers(node: &mut Node, driver_name: &[u8]) {
	let _ = driver_name;
	// PUBLISHED FIRST, ROUTED SECOND. Everything this binding offered enters the catalogue with
	// an identity this service minted; what follows takes from the catalogue rather than from
	// the driver's own message, so a provider that nothing routes is still a provider the
	// machine has - and is withdrawn with its binding rather than leaked.
	// AND THE NIC IS NOT ROUTED ANY MORE EITHER (2026-09-02). NetworkService subscribes, so the
	// publication stays in the catalogue with its offered channel intact and `open` hands that
	// channel to the consumer that asks for it.
	// AND THE DISPLAY IS NOT ROUTED ANY MORE EITHER (2026-09-02). It was taken into a slot of
	// this program's and handed down the boot chain to DisplayService - the same per-kind
	// injection as the audio one below, and the reason a rebound GPU driver could not restore a
	// picture: the slot was filled once and the replacement provider had nowhere to go.
	// DisplayService now SUBSCRIBES, so the publication stays in the catalogue with its offered
	// channel intact and `open` hands that channel to whichever consumer asks - at boot and
	// after a rebind, down one path.
	//
	// AND AUDIO IS NOT ROUTED AT ALL ANY MORE, which is the point (2026-08-31).
	//
	// It was taken into a slot of this program's and handed down the boot chain to
	// AudioService - the per-kind injection this milestone exists to replace. AudioService now
	// SUBSCRIBES: it holds a `provider-catalogue` connection, asks for the audio kind, and opens
	// a connection to whichever provider that answers with or arrives later. So the publication
	// stays in the catalogue with its offered channel intact, and `open` hands that channel to
	// the first consumer - which is also what makes the late-publication case work, since a
	// sound card bound after the service started reaches it down the same subscription.
	//
	// AND THE DEVELOPMENT CHANNEL IS NOT ROUTED ANY MORE EITHER, WHICH WAS THE LAST ONE (2026-09-13).
	//
	// It was the only provider in this machine whose consumer was chosen by the DRIVER'S NAME: this
	// function took the `console-bytes` publication out of the catalogue, compared the binding's
	// artifact name against `dev_channel`, started the development agent on the channel it had
	// taken, and CLOSED the publication of any other driver that offered the same kind. So the
	// catalogue could show that provider to nobody, a second publisher of the kind was silently
	// discarded, and a provider that appeared after this pass - a rebind, or a driver bound later -
	// had no path to its consumer at all.
	//
	// The agent subscribes for itself now and is started once, after phase two, whether or not the
	// device is there; what it is given is a catalogue connection, and what it does with it is what
	// every other consumer in this tree does. So nothing of this kind is routed here: the
	// publication stays in the catalogue with its offered channel intact, and `open` hands that
	// channel to the consumer that asks for it.
	//
	// The other kinds still route; each is its own seam and moves on its own.
	// The pointer flavour of virtio_input offers an INPUT provider; the keyboard flavour offers
	// none, so an absent one is a state rather than a failure.
	// AND THE USB CONTROLLER'S PROVIDERS ARE NOT ROUTED HERE ANY MORE EITHER (2026-09-03).
	//
	// Its block service and its `usb-bus` query channel were taken into two singleton locals of
	// this program's the first time an xHCI binding reported, which is the last hand-written
	// route this milestone had left and the last pair of fixed slots. Both publications now stay
	// in the catalogue with their offered channels intact, and the phase-two hand-off mints a
	// connection for the consumer that needs one - so a second controller's providers, and the
	// replacements a rebound controller publishes, are reachable rather than closed.
	// ANYTHING STILL HELD IS A PROVIDER NOBODY ROUTES, and it is closed rather than leaked: a
	// handle this service keeps forever is a channel the driver waits on forever.
	node.offers.close_all();
}

// Start the development agent on the byte channel the development channel driver handed up.
// The channel becomes the agent's bootstrap: raw port bytes arrive on it and whole protocol
// frames go back, so the driver never learns what a frame is. The agent reports in once, and
// a failure to start is reported rather than retried - a development instance without its
// agent is still a usable guest, just one whose control channel carries nothing.
#[cfg(feature = "development")]
unsafe fn start_dev_agent(storage: u64, catalogue: u64, console_input: u64, nonce: &[u8; 8]) -> u64 {
	unsafe {
		let loaded: Option<(u64, u64, usize)> = read_driver(storage, b"dev_agent");
		let (file, mapped, size): (u64, u64, usize) = match loaded {
			Some(t) => t,
			// EVERY WAY THIS CAN FAIL SAYS WHICH WAY IT WAS. Six arms returned 0 in silence, and a
			// guest whose control channel is never served looks identical from the outside for all
			// six - which is a scenario runner waiting half an hour on a handshake with nothing in
			// the log about why it will never come.
			None => {
				print(b"DeviceManager: no dev_agent artifact on this volume; the control channel will carry nothing\n");
				return 0;
			}
		};
		let elf: &[u8] = core::slice::from_raw_parts(mapped as *const u8, size);
		// The agent gets a bootstrap of its own and a PROVIDER-CATALOGUE connection transferred
		// over it. What used to travel here was the wire itself - the byte channel this program had
		// taken out of the catalogue when a driver whose NAME it recognised reported - and that is
		// the whole of what this item changed: the agent is given the means to find its provider
		// rather than the provider, so a channel published late, or republished after a rebind, or
		// published by some other driver of the same kind, reaches it down the same path.
		let (dm_side, agent_side): (u64, u64) = match channel() {
			Some(pair) => pair,
			None => {
				print(b"DeviceManager: no channel for the development agent's bootstrap; it is not started\n");
				unmap_object(file);
				close(file);
				return 0;
			}
		};
		let started: bool = spawn(elf, agent_side) >= 0;
		unmap_object(file);
		close(file);
		// The catalogue and the boot's identity in one message: the identity is not the agent's to
		// draw, since it outlives any one agent, and one message leaves no order to get wrong.
		let mut opening: [u8; 11] = [0u8; 11];
		opening[..3].copy_from_slice(b"CAT");
		opening[3..].copy_from_slice(nonce);
		if !started {
			print(b"DeviceManager: the development agent did not spawn; the control channel will carry nothing\n");
			return 0;
		}
		if !send_with_room(dm_side, &opening, catalogue) {
			print(b"DeviceManager: the development agent took no catalogue connection inside the send bound; it is abandoned\n");
			return 0;
		}
		// A volume connection of its own, so the agent can read the installed artifact a
		// publication would shadow. A fresh connection rather than a duplicate of
		// DeviceManager's handle: a volume client is a request and reply channel, and two
		// readers on one endpoint would take each other's replies.
		let connection: u64 = match service_connect(storage) {
			Some(connection) => connection,
			None => {
				print(b"DeviceManager: the storage service minted no connection for the development agent; it is abandoned\n");
				return 0;
			}
		};
		if !send_with_room(dm_side, b"STORAGE", connection) {
			print(b"DeviceManager: the development agent took no volume connection inside the send bound; it is abandoned\n");
			return 0;
		}
		// THE CONSOLE, WHICH THE AGENT WAITS FOR AND NOBODY WAS SENDING. `dev_agent` reads three
		// things from its bootstrap - the wire, a volume client, and this - and `recv_tagged`
		// BLOCKS. Sending two of the three left the agent waiting for a message nobody would send,
		// which left this function waiting for a report the agent would never make, which left
		// ServiceManager waiting for a phase-2 answer: one missing handoff stopped the whole boot,
		// silently. It is the ordered-bootstrap hazard this tree has written down three times.
		//
		// SENT WHETHER OR NOT THERE IS ONE. A zero handle is how "there is none" is said, and the
		// agent already reads it that way - it works without a console and cannot type into it.
		// What must never vary is the NUMBER of messages, because their order is the protocol.
		let feed: u64 = if console_input != 0 {
			let copy: i64 = duplicate(console_input, RIGHT_TRANSFER);
			if copy < 0 { 0 } else { copy as u64 }
		} else {
			0
		};
		if !send_with_room(dm_side, b"CONSOLE", feed) {
			print(b"DeviceManager: the development agent took no console feed inside the send bound; it is abandoned\n");
			return 0;
		}
		// The agent reports in before it serves, so a start that loaded but never ran is not
		// mistaken for a working one. The bootstrap stays open afterwards: dropping it is how
		// the agent would learn to shut down.
		//
		// AND THE WAIT HAS AN END. It used to be `recv_blocking`, which is a wait with no end, on
		// the boot's critical path, for the one program in this tree that nothing builds. When that
		// program was missing a single bootstrap handoff, the machine did not boot and no service
		// reported a failure - because none had failed, they were all waiting here. A start that
		// does not finish now costs the agent and nothing else.
		//
		// Not a retry and not a watchdog: an agent that dies LATER is `DevAgent::restart`'s job and
		// is unchanged. This is one bounded wait with a number on it.
		let mut buf: [u8; 64] = [0u8; 64];
		let deadline: u64 = clock() + DEV_AGENT_REPORT_TICKS;
		loop {
			match try_recv(dm_side, &mut buf) {
				Polled::Message { len, .. } if len >= 5 && &buf[..5] == b"agent" => {
					print(&buf[..len]);
					print(b"\n");
					// Kept, not dropped: this is how the launcher reaches the agent later, and how
					// the agent would learn to shut down.
					return dm_side;
				}
				Polled::Empty if clock() < deadline => {
					// PERIODIC deliberately. A plain timed wait counts as pending progress, and the
					// kernel then halts until the deadline whenever the run queue empties - which
					// would park the very process this is waiting for. This wait is a guard, not
					// progress; the kernel still wakes it when due.
					let waited: i64 = wait_periodic(dm_side, deadline);
					// A wait that cannot be done at all must not become a spin until the deadline:
					// burning a boot CPU until it expires is worse than the failure being survived.
					if waited < 0 && waited != ERR_TIMED_OUT {
						break;
					}
				}
				// Out of time, or a first message that is not a report. Both say the agent did not
				// start, and abandoning it means CLOSING its bootstrap: an agent whose bootstrap is
				// gone stops, where one left holding a wire nobody reads would hold the port for as
				// long as the boot lasts.
				_ => break,
			}
		}
		// The caller says what the loss COSTS ("the control channel is transport-only") for every
		// way this can fail; this line says which way it was.
		print(b"DeviceManager: the development agent did not report in; it is abandoned\n");
		close(dm_side);
		0
	}
}

// Open a manifest-declared driver path through the StorageService client and map its bytes,
// returning (file handle, mapped address, size) so the caller can spawn from the image and
// then release the mapping. None if the driver cannot be read.
unsafe fn read_driver(storage: u64, name: &[u8]) -> Option<(u64, u64, usize)> {
	unsafe {
		let name = core::str::from_utf8(name).ok()?;
		let opts: OpenOpts = OpenOpts { path: alloc::string::String::from(program_path(name)?), write: false, create: false };
		let result = match volume::Client::new(ChannelTransport { chan: storage }).open(&opts) {
			Some(Ok(r)) => r,
			_ => return None,
		};
		if result.file == 0 || result.size == 0 {
			if result.file != 0 {
				close(result.file);
			}
			return None;
		}
		let mapped: u64 = match map_object(result.file) {
			Some(base) => base,
			None => {
				close(result.file);
				return None;
			}
		};
		Some((result.file, mapped, result.size as usize))
	}
}

// ------------------------------------------------- the node, and its ordered queue
//
// A BINDING IS NOT THE THING THAT OUTLIVES ITS OWN EVENTS.
//
// The exit of a driver arrives while its binding is being torn down, and the next binding's `READY`
// arrives on the same device afterwards - so a queue owned by a binding has nowhere to put the
// events on either side of it, and two consecutive bindings would each hold a queue with the
// interesting moment falling between them. The queue belongs to a DEVICE NODE, which exists from
// the boot scan onward and holds `Option<Binding>`.
//
// The record used to be a local inside the bring-up loop and died with the iteration that made it.
// Where a device's binding is, and why, is a fact about the device - so it lives here, for the life
// of this program.

// The event kinds and the queue itself are `driver_binding`'s: a ring buffer with a generation
// filter inside this binary is one nobody can drive on a host, and "an exit racing a restart" is
// exactly the case that has to be driven rather than reasoned about. Same argument as
// `BindingState`, same crate.

// What is bound to a node right now: everything the manager holds on the driver's behalf.
//
// THE BINDING OWNS THE PROCESS HANDLE. `spawn` used to return it and nothing kept it, so nothing
// could end a process a failed bind had started - which is what made "a failed bind leaves nothing
// behind" untrue in the one case it is written for.
struct Binding {
	// The child Domain this driver runs in, and everything it allocates is charged to. Zero only
	// where creating one failed - see `begin_bind`.
	domain: u64,
	process: u64,
	channel: u64,
	claim: u64,
	key: ClaimKey,
}

impl Binding {
	// The same holdings, as the ledger a rollback undoes.
	//
	// ONE ROLLBACK IMPLEMENTATION, NOT TWO. A bind that fails before the binding is installed and
	// one that fails after it hold exactly the same four things, and the order they are given back
	// in is the property that matters - so a second implementation would be a second order, and the
	// two would agree until the day somebody changed one of them.
	// An INSTALLED binding holds no untransferred resources: everything the bind assembled either
	// reached the driver or the attempt was rolled back before this existed. So the two fields
	// `Attempt` grew for the pre-commit paths are empty here, and that is a statement about when this
	// conversion happens rather than an omission.
	fn into_attempt(self) -> Attempt {
		Attempt { held: driver_binding::Holdings::installed(self.domain, self.process, self.channel, self.claim), key: self.key }
	}
}

// WHAT A RESTART AFTER `Online` NEEDS, kept for the life of this program.
//
// The standing loop calls `advance` and used to DISCARD its `Step`. So a driver that crashed after
// coming online had its binding removed, its record moved to `Backoff` - and nothing ever called
// `start_candidate` again, because the bring-up loops that handle `Step::Again` have long returned by
// then. The node sat in `Backoff` for the rest of the boot. Acting on that answer needs the same
// three things phase two had and then dropped.
//
// THE KEY PRODUCER IS DELIBERATELY NOT CLOSED any more. Phase two closed it after handing each input
// driver a duplicate; a restarted `virtio_input` or `xhci` needs another, and minting one requires an
// end this program still holds. The cost is that InputService's consumer no longer sees the channel
// close when every input driver has died - which was never the signal it acts on, because a dead
// driver reaches it through this manager rather than through an EOF on the raw stream.
struct Recovery {
	storage: u64,
	key_producer: u64,
	// **THE INIT PACKAGE, KEPT FOR THE ONE REBIND THAT CANNOT READ THE VOLUME.**
	//
	// A rebind reads the driver's artifact off the system volume, which is right for every driver
	// except the one that SERVES that volume: when its provider goes down the volume goes with it,
	// and the artifact needed to bring the provider back is on the volume that is gone. Measured on
	// all three architectures (2026-09-21): a single missed heartbeat ends with four
	// `restarting virtio-blk`, four `is named by the registry and not on the volume`, and
	// `0 of 0 device(s) online` on a disk the machine was reading a second earlier.
	//
	// Phase one launches those drivers from the init PACKAGE, for exactly the reason a rebind needs
	// it: no volume is mounted yet. The bytes are already in memory and already verified; what was
	// missing is that nothing held on to them.
	package_bytes: u64,
	package_len: usize,
	state: Vec<u8>,
	// HOW OFTEN AND HOW SOON, which holds from the first bind on: a device that arrives is given its policy with this.
	rules: Rules,
}

impl Recovery {
	fn none() -> Self {
		Self { storage: 0, key_producer: 0, package_bytes: 0, package_len: 0, state: Vec::new(), rules: Rules::new() }
	}

	/// The init package's archive, when this program still holds it.
	fn package(&self) -> Option<&'static [u8]> {
		if self.package_bytes == 0 || self.package_len == 0 {
			return None;
		}
		// SAFETY: the archive is the bootstrap's own mapping, made before phase one and never
		// unmapped - the same bytes `launch_boot_drivers` read every boot driver out of.
		Some(unsafe { core::slice::from_raw_parts(self.package_bytes as *const u8, self.package_len) })
	}

	fn armed(&self) -> bool {
		self.storage != 0
	}
}

// One device, for the life of this program.
struct Node {
	// THE FUNCTION THIS NODE IS, which is its BDF and nothing else. Its generation moves with each
	// binding; `id.generation` is 0 for a node that has never been claimed.
	id: BindingId,
	// The kernel's row number for the same function, which is a LOOKUP and not part of the
	// identity - `ClaimKey` addresses a binding by it, and one name that grows a field for every
	// table that wants to find it is not a name.
	index: u64,
	// What the kernel reported about this function. Held on the node because a rebind needs it and
	// a parallel array indexed the same way is one that can fall out of step.
	info: DeviceInfo,
	// Where this node's binding is and why it got there. Survives every binding on this node.
	record: BindingRecord,
	// What is bound now, if anything.
	binding: Option<Binding>,
	// The providers the current handshake has offered, held unpublished until it says `READY`.
	offers: Offers,
	// The window this bring-up incident may spend, opened when the first attempt begins.
	incident: Incident,
	// Latched when BIND is sent; unrelated wakes cannot extend this attempt.
	ready_deadline: u64,
	// What its automatic binds have cost and what the next one waits for; a new incident refunds none of it.
	retries: Retries,
	// The registry candidates left to try, most specific first, and which one is being tried.
	candidates: Vec<&'static Entry>,
	candidate: usize,
	// WHICH CANDIDATE THE LIVE BINDING IS ACTUALLY RUNNING - latched when the bind commits, cleared
	// when it ends (added 2026-08-31).
	//
	// `candidate` is a CURSOR: where the next bind starts. It was also being read as "which driver
	// this node is running", and those are the same value only until an operator moves the cursor.
	// `select` moves it deliberately - that is the whole verb - and its own comment promised it
	// "touches neither the record nor the live driver", which three readers made untrue: the served
	// binding record's `artifact`, the dependency rules `settle_dependencies` applies, and the
	// `provides` declaration a late `OFFER` from the RUNNING driver is published against. So
	// selecting a future driver renamed the running one, applied the wrong driver's `requires` to it
	// - which can STOP a driver whose own requirements are met - and published its providers against
	// a declaration it never made.
	//
	// Two facts, so two fields. Nothing reads this when there is no binding; `entry()` is where the
	// choice between them is made once.
	running: Option<usize>,
	// WHICH ENTRY THE BINDING THAT JUST ENDED WAS, latched when the binding is taken out of the node.
	//
	// `running` is cleared the moment the rollback starts, and the verdict that spends a candidate
	// arrives later - after the child's exit and the claim have both confirmed. So the advance had
	// only the cursor to work from, and the cursor is not a description of what ran: `select` moves
	// it to the entry the NEXT bind must start from, and can be asked while a different entry is
	// online. Advancing from there stepped over the operator's choice before anything had tried it.
	// See `spend_candidate`.
	spent: Option<usize>,
	// AN OPERATOR'S SELECTION HAS BEEN MADE AND NOT YET STARTED FROM. See `spend_candidate`, which
	// leaves the cursor alone while this is set, and `begin_bind`, which clears it when an attempt
	// starts. One bind, which is what "applies at the next bind" means.
	selection_pending: bool,
	// THE OPERATOR'S CHOICE, IF THERE IS ONE - an index into `candidates`.
	//
	// The cursor above is where the next bind STARTS; this is where it starts BY PREFERENCE. They are
	// the same value until something moves the cursor, and the difference only matters on the paths
	// that rewind it: a retry after exhaustion used to rewind to zero and hand an operator the
	// registry order instead of the driver they selected, because the preference existed only as a
	// stored string nothing reread until the next boot. Set by the live `select` verb and by what is
	// stored, which are the two places a preference can come from.
	preferred: Option<usize>,
	// One ordered queue. Two nodes are independent; one node never handles two events at once.
	queue: BindingQueue,
	// THE BINDING THAT ASKED FOR ITS FIRMWARE NODE and is not answered yet, by generation (0: none waiting).
	node_request: u64,
	// The ACPI instance and binding generation this node's controller connections were last granted for.
	acpi_granted: (u64, u64),
	// WHAT ITS CONNECTIONS REQUIRE, for a platform row whose firmware names any - see `Need`.
	needs: Vec<Need>,
	// The heartbeat, armed when this node comes `Online` and only for an entry that declared a
	// deadline.
	beat: Heartbeat,
	// The last frame this node's driver sent, and when. Two fields, kept because a capture taken
	// after the process is gone cannot ask the process anything.
	last_opcode: u16,
	last_frame_at: u64,
	// WHEN `BIND` WENT OUT, so the window this driver actually took to answer it is a number rather
	// than a budget nobody has measured.
	//
	// P02M0162 sets READY's maximum and says in as many words that the MEASUREMENT belongs to its
	// consumers - every driver item owes its own window on every target it claims acceptance on. It
	// was owed by all of them and produced by none, because nothing in the running system reported
	// it: the incident report carries a silence interval, and only when something has already gone
	// wrong. This is the ordinary case, on the ordinary path, for every driver at every boot.
	bind_at: u64,
	// WHEN THE LAST DRIVER'S END BEGAN, while a restart is on its way: the next READY says how long the node was
	// without one - the recovery time a driver item records - and clears it.
	ended_at: u64,
	// WHICH of the chosen entry's rules matched this device. See `BindingRecord.rule`.
	matched_rule: u32,
	// How many resources the current bind granted: the MMIO window, an interrupt where the entry
	// takes one, and whatever else it asked for.
	granted_resources: u32,
	// Why this node was asked to stop, if it was. `Fault` for everything that was not asked.
	stop_intent: driver_binding::StopIntent,
	// What the last teardown found, if there has been one. Rendered by P02M0166; kept here because
	// the node outlives the binding it is about, which is the whole reason the node exists.
	// The operator chain stays marked after its one claim, so failure cannot start an automatic
	// fallback. Its unspent allowance is separate from this boot's automatic attempt counter.
	retry_once: bool,
	// The operator allowance has not yet acquired a claim. Missing/refused candidates retain it.
	retry_pending: bool,
	incident_report: Option<Diagnostic>,
	// WHETHER THAT REPORT HAS BEEN WRITTEN SOMEWHERE THAT OUTLIVES THIS PROGRAM, and which report of this node's it is:
	// held only here, the snapshot died with the manager that took it - see `StoredPolicy`.
	incident_stored: bool,
	incident_serial: u64,
	// AN OPERATOR ASKED FOR ONE MORE ATTEMPT. Consumed by the standing loop - see `PolicyVerb::Retry`.
	restart_requested: bool,
	// THE TICK THIS NODE MAY TRY AGAIN AT, 0 for "now". Set by `back_off_until` instead of sleeping,
	// so one node's delay is not every node's - see the comment there.
	retry_at: u64,
	// THIS NODE IS PARKED ON SOMEBODY ELSE'S RELEASE, and `retry_at` is when to look again.
	//
	// Different from every other reason a node sits in `Backoff`, and the difference is who ends it.
	// An ordinary backoff ends with an attempt this node makes; this one ends when the device's
	// claim reaches `Free` - or when the kernel's own latched release deadline passes and
	// `observe_claim` answers `Terminal` instead, which is what bounds the wait. Nothing else marks
	// it, so the bring-up loops had no way to tell a node that is waiting for a claim from one that
	// has nothing left to do, and `pump` reported "no work in flight" and returned for the last time
	// with the node still parked. See `BindStart::WaitingForTheClaim`.
	waiting_for_claim: bool,
	// WHEN A PLANNED STOP THIS MANAGER ASKED FOR MUST BE ANSWERED BY, or 0 for a node with no stop
	// outstanding (added 2026-09-04).
	//
	// M3 requires a planned stop to be forced at its deadline and to SAY it was forced. The shutdown
	// path had that and the operator's disable and the dependency stop did not: both withdrew the
	// providers, entered `Stopping`, sent `STOP` and then waited on nothing at all. Their node is
	// excluded from heartbeat supervision - correctly, a node being stopped is not one to ping - and
	// an ordinary binding channel is not in the central wait, so the only thing that could ever end
	// the wait was the driver choosing to answer. One that stays alive and silent kept its claim,
	// its Domain and its charged resources in `Stopping` for the rest of the boot, and the device
	// could not be enabled again.
	stop_deadline: u64,
	// How far this binding's side of the conversation has been read and settled - see `Exchange`.
	exchange: Exchange,
	// THE SLEEP'S QUESTION OUTSTANDING ON THIS BINDING, and its answer once it came - see `sleep`. An answer nobody
	// asked for is refused, as an unasked `STOPPED` is.
	sleep_asked: SleepAsked,
	sleep_answer: Option<SleepAnswer>,
	// A TEARDOWN WAITING FOR ITS CONFIRMATIONS. See `Teardown`.
	teardown: Option<Teardown>,
	// AN OPERATOR DISABLED THIS DEVICE, AND THAT IS A DESIRE RATHER THAN A STATE.
	//
	// The stored record used to be applied by attempting `move_to(Disabled)` and ignoring the
	// refusal - and the table deliberately has no `Online -> Disabled` edge, so for every eligible
	// driver already bound by the time ConfigService became available the record was read and
	// silently forgotten. The device stayed online and a later crash bound it again, against a
	// policy that was still on disk.
	//
	// Kept apart from `record.state` because the two answer different questions: the state is where
	// this binding IS, and this is what the operator asked for. Every bind is refused while it is set,
	// whatever the state was when it was.
	disabled_by_policy: bool,
	// WHICH ARRIVAL IN ITS ROW THIS NODE IS FOR: zero for a device the boot found, and counted from there. A row is
	// refilled by whatever is plugged in next, and an answer about the device that was there is not about this one.
	arrival: u64,
	// The bus said this node's device has gone.
	departed: bool,
	// WHAT IS STORED ABOUT ITS DEVICE HAS BEEN ASKED FOR AND NOT ANSWERED. Nothing is started while it is set and nothing
	// is spent: the device may be one an operator turned off - see `StoredPolicy::admits_bind`.
	policy_pending: bool,
}

// WHAT ONE BINDING HAS BEEN ASKED, AND HOW FAR ITS ANSWERS HAVE BEEN READ.
//
// REPLACED WHOLE where a binding is installed and where one is taken away, which is what ties every field here to one
// generation: a stop's delivery, an exit already seen and a channel already read to its end are each about the driver
// that was running, and none of them may be true of the next one.
#[derive(Clone, Copy, Default)]
struct Exchange {
	// THE OUTCOME OF THE BIND OR THE PLANNED STOP THIS BINDING IS IN IS QUEUED - its answer or its expiry, whichever was
	// established first. One question has one outcome: a second answer is refused and a later deadline says nothing.
	settled: bool,
	// The tick read just before the `STOP` that was delivered. None until one was, and then a `STOPPED` answers nothing.
	stop_sent: Option<u64>,
	// ITS PROCESS HAS ENDED and its channel may still hold what it said last - see `node_woke`.
	exited: bool,
	// Its channel has been read to its end and that end is queued, so there is nothing more to take from it.
	ended: bool,
	// The last pass over its channel stopped with something left on it.
	unfinished: bool,
}

// A TEARDOWN THAT HAS BEEN STARTED AND NOT YET CONFIRMED.
//
// M4 says the exit and the claim reaching `Free` ARRIVE, as events, while the node is `Stopping`,
// and that the node leaves that state when both have. The rollback was one call instead: it killed
// the process, closed the Process handle in the same breath, released the device and answered where
// the node had landed - so nothing ever observed the child actually exit, `Stopping` was a label the
// record passed through rather than a state the node was in, and the teardown deadline M5 reserves
// had nothing to apply to. A child that ignores its death and a claim that never reaches `Free` were
// indistinguishable from a clean teardown.
//
// THE HANDLES STAY OPEN UNTIL THEIR EVENT ARRIVES, which is the whole mechanism: the Process handle
// is what the exit is waited on, and the Claim handle is what a release that answered `Releasing`
// settles through. The Domain is killed LAST, after both, for the reason the old rollback gave -
// killing it first takes the process out from under a teardown still reading its handles.
struct Teardown {
	// The handles still open and what has arrived, from the crate that also owns the ordering.
	pending: driver_binding::Pending,
	// The tick both confirmations must arrive by. A teardown that misses it ends at `Quarantined`
	// with the device out of circulation, which is P02M0098 M8's rule rather than a second one.
	deadline: u64,
	// Where the record goes once BOTH have arrived and the device is confirmed `Free`. `None` is
	// `StopIntent::Shutdown`'s answer: the manager is going away and there is no next binding.
	landed: Option<BindingState>,
	cause: FailureCause,
	// Whether this teardown was a retry that intends to bind again, which is what the caller reads
	// out of `resolve_teardown` to decide between another attempt and the next candidate.
	retrying: bool,
	// Whether a PLANNED stop is what led here, so the line describing it is printed once the
	// teardown has answered rather than before it has run.
	planned_stop: bool,
	intent: driver_binding::StopIntent,
	// The tick the binding's end began - where the time the node spends without a driver starts.
	began_at: u64,
	// One more failure of a run too long to write each of them down - see `Further::Quietly`.
	quiet: bool,
}

// WHAT WAS TRUE WHEN A BINDING WENT WRONG, taken BEFORE the process is gone.
//
// A FIXED LIST, written down so it cannot grow into a diagnostic subsystem: the binding and its
// generation, the state it was in, the cause, the last opcode received and how long ago, the
// restart count, and the Domain's counters at that moment. No device payload, no memory dump, no
// log excerpt - each of those is unbounded in a different way, and a capture whose size depends on
// what the driver was doing is one that fails on the driver that most needs capturing.
#[derive(Clone, Copy)]
struct Diagnostic {
	binding: BindingId,
	state: BindingState,
	cause: FailureCause,
	last_opcode: u16,
	// Ticks between the last frame and the capture. `u64::MAX` for a binding that never sent one,
	// which is a different fact from "a long time ago".
	silent_for: u64,
	attempts: u32,
	// The child Domain's counters. `None` where the Domain was already gone or never made, which is
	// itself worth recording rather than reporting zeros.
	domain: Option<DomainStats>,
}

// WHETHER THIS DRIVER'S CONTROL PATH IS MAKING PROGRESS.
//
// A different question from whether its device is busy, and a driver may not pet its watchdog
// through an unrelated child - which is why the answer travels on the control channel and echoes a
// number the manager chose.
// See `driver_binding::Heartbeat`: the state and its three decisions live where they can be driven,
// because the refusal tests M7 names could only compare enum variants while they lived here.
type Heartbeat = driver_binding::Heartbeat;

impl Node {
	fn new(index: u64, info: &DeviceInfo, candidates: Vec<&'static Entry>) -> Node {
		// A DEVICE THE FIRMWARE DESCRIBES IS NAMED BY ITS PLATFORM NUMBER - its row - and never by the zero
		// address it reports, which is the host bridge's.
		let id = if info.platform.kind == ROW_KIND_PLATFORM { BindingId::platform(index as u32, 0) } else { BindingId::new(info.bus, info.dev, info.func, 0) };
		Node { id, index, info: *info, record: BindingRecord::new(), restart_requested: false, retry_at: 0, binding: None, offers: Offers::new(), incident: Incident { opened: false, deadline: 0, teardown_reserve: 0 }, ready_deadline: 0, retries: Retries::default(), candidates, candidate: 0, running: None, spent: None, selection_pending: false, preferred: None, queue: BindingQueue::new(), node_request: 0, acpi_granted: (0, 0), needs: needs_of(info), beat: Heartbeat::default(), matched_rule: 0, granted_resources: 0, stop_intent: driver_binding::StopIntent::default(), last_opcode: 0, last_frame_at: 0, bind_at: 0, ended_at: 0, retry_once: false, retry_pending: false, incident_report: None, incident_stored: false, incident_serial: 0, teardown: None, waiting_for_claim: false, stop_deadline: 0, exchange: Exchange::default(), sleep_asked: SleepAsked::None, sleep_answer: None, disabled_by_policy: false, arrival: 0, departed: false, policy_pending: false }
	}

	// TAKE A BINDING, and with it nothing of the last one's: its exchange starts empty, and so does its watchdog - which is
	// armed at `READY` and until then holds no ping, no expiry and no count of anyone else's misses.
	fn install(&mut self, binding: Binding) {
		self.binding = Some(binding);
		self.exchange = Exchange::default();
		self.beat = Heartbeat::default();
	}

	// The process a live binding's end is waited for on, or 0 once it has been seen: a process that has ended is ready for
	// ever, and what is left to do about it is on the channel.
	fn awaited_process(&self) -> u64 {
		self.binding.as_ref().map_or(0, |binding| if self.exchange.exited { 0 } else { binding.process })
	}

	// WHAT WENT WRONG LAST, kept to be shown and to be stored. The one before it is over, stored or not.
	fn keep_incident(&mut self, report: Diagnostic) {
		self.incident_report = Some(report);
		self.incident_stored = false;
		self.incident_serial += 1;
	}

	// Whether this device refuses policy, because the system volume is on it or may be.
	fn protected(&self, root: driver_binding::SystemRoot) -> bool {
		root.protects(self.candidates.first().is_some_and(|entry| entry.bootstrap), self.id)
	}

	// A pre-claim refusal can try another candidate under the same unspent operator grant.
	fn finish_operator_attempt(&mut self) -> bool {
		if self.retry_once && !self.retry_pending {
			self.retry_once = false;
			return true;
		}
		false
	}

	// Queue one event for this node.
	fn push(&mut self, event: BindingEvent) -> bool {
		self.queue.push(event)
	}

	// Take the oldest event about the binding this node is holding now. A node holding neither a
	// binding nor a teardown has nothing an event could be about, which the queue answers by
	// draining.
	//
	// THE IDENTITY IS WHAT SAYS WHICH GENERATION, not a copy of the number inside the binding. Two
	// places holding one value is two places that agree until somebody updates one of them, and the
	// one that would have been missed is the one a stale event is filtered against.
	//
	// A TEARDOWN IS STILL HOLDING A BINDING'S WORTH OF STATE, AND THIS ASKED FOR GENERATION ZERO
	// (fixed 2026-09-02). The rollback TAKES `binding` out of the node before it runs, so from the
	// moment a teardown exists this answered 0 - and `BindingQueue::pop(0)` drains the queue and
	// returns None. Its two confirmations are pushed by `pump` as ordinary events carrying
	// `id.generation`, so they were dropped on the way in and `Pending::note` never saw them: every
	// teardown that had to WAIT ran to its deadline and settled `Unconfirmed`, which lands
	// `Quarantined`. That is every planned stop in the system - an operator's disable, a dependency
	// loss, a crash with attempts left - resolved as an unconfirmed teardown, and the reason nothing
	// caught it is that the suites send `STOP` at shutdown and exit before any teardown confirms.
	//
	// The generation is right for the teardown too: `node.id` is rebound only when the NEXT bind
	// takes a claim, so while a teardown is outstanding it still names the binding that ended, which
	// is exactly what its confirmations carry.
	fn pop(&mut self) -> Option<BindingEvent> {
		let holds_a_binding: bool = self.binding.is_some() || self.teardown.is_some();
		let generation: u64 = if holds_a_binding { self.id.generation } else { 0 };
		self.queue.pop(generation)
	}

	// The driver this node is currently trying, or an empty name for a node with none left.
	// THE ARTIFACT THIS NODE IS ON, or the LAST one it tried.
	//
	// Both exhaustion paths increment `candidate` past the final entry, so a record that has failed
	// every candidate read its artifact out of bounds and served an EMPTY name - on exactly the
	// failure an operator is trying to diagnose, and on a node where registry entries had matched and
	// been attempted. The last candidate is the one the failure is about.
	fn driver_name(&self) -> &'static [u8] {
		match self.entry().or_else(|| self.candidates.last().copied()) {
			Some(entry) => entry.name,
			None => b"",
		}
	}

	// THE REGISTRY ENTRY THIS NODE IS DESCRIBED BY RIGHT NOW - the one it is RUNNING if it is running
	// anything, and otherwise the one the cursor is on.
	//
	// One place makes this choice, because the three readers that need it were each making it
	// differently by reading the cursor directly, and a cursor an operator can move is not a
	// description of a live driver. See `Node::running`.
	fn entry(&self) -> Option<&'static Entry> {
		self.candidates.get(self.running.unwrap_or(self.candidate)).copied()
	}

	// Whether this node still has work in flight - a driver that has been sent `BIND` and has not
	// reached a terminal state.
	// A NODE THE CENTRAL WAIT HAS TO KEEP LOOKING AT. A binding being brought up or stopped, or a
	// teardown whose confirmations have not arrived - the second is why this is not just the first:
	// the binding is TAKEN out of the node before the rollback runs, so a node waiting for its
	// child to exit has no binding and is very much still in flight.
	fn in_flight(&self) -> bool {
		(self.binding.is_some() && matches!(self.record.state, BindingState::Binding | BindingState::Stopping)) || self.teardown.is_some()
	}
}

// ------------------------------------------------------- one bind, one transaction
//
// BIND USED TO BE A SEQUENCE OF STEPS THAT EACH SUCCEEDED SEPARATELY: map the ELF, spawn the
// process, hand over the device, wait for a report. A failure part-way left whatever the earlier
// steps did - the claim taken, the process running, the capability handed over - and the process
// handle was DROPPED after `spawn`, so nothing could end the process a failed bind had started.
//
// This is what the attempt has taken so far, and it is filled in as each thing is taken rather than
// reconstructed afterwards. A rollback that has to work out what happened is a rollback that gets it
// wrong on the path nobody exercises.
struct Attempt {
	// EVERYTHING THIS TRANSACTION HOLDS, AND THE ORDER IT GIVES IT BACK IN, from the crate where
	// both can be driven by a test. It lived here, in a binary nothing can run on a host, so the one
	// property this milestone rests on - a bind either completes or leaves nothing behind - was
	// asserted by reading the code, and two leaked handles survived that reading.
	held: driver_binding::Holdings,
	key: ClaimKey,
}

impl Attempt {
	fn new() -> Self {
		Self { held: driver_binding::Holdings::new(), key: ClaimKey::default() }
	}

	// Record a resource this attempt has acquired and not yet handed over.
	fn holds(&mut self, kind: u16, handle: u64) {
		let _ = self.held.hold(kind, handle);
	}

	// That resource has been transferred: it is the driver's now, and a rollback must not close it.
	fn handed_over(&mut self, handle: u64) {
		self.held.handed_over(handle);
	}

	// THE TRANSACTION COMMITS: what it took stays taken, and passes to whoever asked for the bind.
	//
	// CONSUMES the value rather than zeroing its fields, which is the difference between "these
	// handles are somebody else's now" and "somebody remembered to blank three variables". There is
	// no `Drop` here to disarm - a rollback that ran on every drop would have to be disarmed on this
	// path, and a disarm that is forgotten leaks a device silently.
	fn commit(self) {}

	// M4'S STEPS 1 TO 3, over the real syscalls. The order, the ledger and what step 4 is left
	// waiting for are `driver_binding::Holdings`'s, so this is the same teardown the fault cases in
	// that crate drive.
	fn begin_teardown(&mut self, offers: &mut Offers, deadline: u64) -> Teardown {
		let mut closes = Syscalls;
		// The offers go with the transaction: everything a driver announced and did not get to
		// commit is closed here, after the kill and with the rest of what the manager holds.
		let pending = {
			let mut held = core::mem::replace(&mut self.held, driver_binding::Holdings::new());
			let out = held.begin_teardown(&mut closes);
			offers.close_all();
			out
		};
		Teardown { pending, deadline, landed: None, cause: FailureCause::TeardownUnconfirmed, retrying: false, quiet: false, planned_stop: false, intent: driver_binding::StopIntent::Fault, began_at: clock() }
	}
}

// THE ROLLBACK'S EFFECTS, AS SYSCALLS. The other implementation of this trait is the fault suite's
// recorder, which is what makes the order below something a test asserts rather than reads.
struct Syscalls;

impl driver_binding::Closes for Syscalls {
	fn kill(&mut self, process: u64) {
		// NOT A REQUEST IT CAN DECLINE, and the handle is KEPT: the exit is what confirms this.
		signal(process, SIG_KILL);
	}

	fn close(&mut self, handle: u64) {
		close(handle);
	}

	fn release(&mut self, claim: u64) -> Option<u32> {
		let outcome = device_release(claim);
		if outcome < 0 || outcome as u32 == CLAIM_STATE_RELEASING { None } else { Some(outcome as u32) }
	}

	fn kill_domain(&mut self, domain: u64) {
		domain_kill(domain);
	}
}

// ------------------------------------------------- the manager half of the wire

// The providers one driver offered during its handshake, HELD UNPUBLISHED until it says `READY`.
//
// A driver that dies half way through announcing itself announces nothing: everything collected
// here is closed on a `FAILED` or a peer-close, and only a `READY` hands it on. Held by KIND rather
// than by arrival order, which is what the manager used to route on - it read the literal bytes
// `USBBUS` and `POINTER` out of two messages that followed the report, so what a capability was for
// was decided by parsing a string a driver chose.
struct Offers {
	kinds: [u16; driver_protocol::MAX_INITIAL_OFFERS],
	// The publisher-local token each offer carried. Unique for the entire exact binding generation,
	// including after withdrawal; it is the only name the driver has for its own publication.
	tokens: [u16; driver_protocol::MAX_INITIAL_OFFERS],
	handles: [u64; driver_protocol::MAX_INITIAL_OFFERS],
	// WHAT THE PUBLISHER CALLS IT, and empty for a publication with no name. One device can publish
	// two providers of one KIND - a virtio-serial console port and a named diagnostic port are both
	// `console-bytes` - and every other field the catalogue carries is the same for both, so without
	// this a consumer asking for the kind gets whichever it is handed.
	names: [[u8; driver_protocol::MAX_PROVIDER_NAME]; driver_protocol::MAX_INITIAL_OFFERS],
	name_lens: [u8; driver_protocol::MAX_INITIAL_OFFERS],
	count: usize,
}

impl Offers {
	fn new() -> Self {
		Self { kinds: [0; driver_protocol::MAX_INITIAL_OFFERS], tokens: [0; driver_protocol::MAX_INITIAL_OFFERS], handles: [0; driver_protocol::MAX_INITIAL_OFFERS], names: [[0; driver_protocol::MAX_PROVIDER_NAME]; driver_protocol::MAX_INITIAL_OFFERS], name_lens: [0; driver_protocol::MAX_INITIAL_OFFERS], count: 0 }
	}

	// Answers false when the bound is reached or a token is repeated, so the caller can close its
	// handle rather than accumulate. "Any number" is not a bound, and a driver is a separate process
	// that may be wrong or malicious.
	fn push(&mut self, kind: u16, token: u16, name: &[u8], handle: u64) -> bool {
		if self.count >= driver_protocol::MAX_INITIAL_OFFERS || self.tokens[..self.count].contains(&token) {
			return false;
		}
		self.kinds[self.count] = kind;
		self.tokens[self.count] = token;
		self.handles[self.count] = handle;
		// TRUNCATED RATHER THAN REFUSED, and the decode above already refuses anything past the
		// bound: what reaches here is at most a full name, and the copy is bounded regardless
		// because a name is bytes a driver chose.
		let keep = name.len().min(driver_protocol::MAX_PROVIDER_NAME);
		self.names[self.count][..keep].copy_from_slice(&name[..keep]);
		self.name_lens[self.count] = keep as u8;
		self.count += 1;
		true
	}

	// The name of one offer, as the catalogue records it.
	fn name(&self, index: usize) -> &[u8] {
		let length = self.name_lens.get(index).copied().unwrap_or(0) as usize;
		self.names.get(index).map(|name| &name[..length]).unwrap_or(&[])
	}

	// THERE IS NO `take` HERE ANY MORE. Taking a provider straight off the driver's message is what
	// routing by arrival order looked like; everything now goes into the catalogue first, where it
	// has an identity and can be withdrawn. What is left on this struct is what a handshake that
	// never reached `READY` leaves behind.

	// Everything still held goes, which is what a handshake that did not reach `READY` leaves.
	fn close_all(&mut self) {
		for index in 0..self.count {
			if self.handles[index] != 0 {
				close(self.handles[index]);
				self.handles[index] = 0;
			}
		}
		self.count = 0;
	}
}

// ------------------------------------------------------- the provider catalogue
//
// FOUR NAMED LOCALS, FILLED IN ARRIVAL ORDER, WAS THE DEFECT.
//
// `block_client`, `block2_client`, `block3_client` and `block4_client` were four variables, each
// routed by hand to the service that owns that kind. So a second disk DID have somewhere to go and a
// fifth did not, and which volume was which depended on which driver finished first. The defect is
// the fixed count and the hand-written routing, not the existence of a limit - the registry bounds
// what each entry may publish, on purpose.

// The catalogue grows with valid binding instances; registry bounds apply to each binding, not
// to the number of devices matching one driver program. Memory and the wire slot identity bound it.

// One published provider.
struct Provider {
	id: ProviderId,
	kind: u16,
	// The publisher's own name for it, which is what a withdrawal names.
	token: u16,
	// The channel the driver serves it on. Zero for a free slot.
	handle: u64,
	// HOW MANY CONSUMERS HAVE BEEN GIVEN A CONNECTION TO IT - the offered channel included, from the
	// moment it is handed to somebody rather than from publication. Bounded by what the driver's
	// registry entry declares for the kind - see `Entry::provides` - so a kind that admits one
	// refuses the second ask instead of answering with an endpoint nobody serves.
	//
	// EVERY PATH THAT HANDS ONE OUT COUNTS, and every consumer that goes gives its place back: the
	// bound is on CONCURRENT consumers, and a number that only rose would spend a declaration of one
	// on the first client that ever connected. See `Catalogue::take`, `mint_connection`,
	// `Devices::open` and `Catalogue::disconnected`.
	consumers: u16,
	// WHAT THE PUBLISHER CALLS IT, carried from the offer so a consumer can tell two providers of one
	// kind on one device apart. Empty for a publication with no name of its own, which is every
	// publication in this tree until a driver has two of the same kind.
	name: [u8; driver_protocol::MAX_PROVIDER_NAME],
	name_len: u8,
}

// A CONNECTION TO THE PROVIDER IN `slot`, by the rule `Devices::open` states: the OFFERED channel is
// the first connection, and a later consumer gets a minted one.
//
// The order is not a preference. A publication carries the endpoint the driver made itself, and a
// driver that declares it serves one consumer is refused a second - so handing that consumer a
// minted endpoint while the offered one sat unused would spend the declaration on a channel nobody
// serves, and a driver whose service loop does not accept `CONNECT` at all would close it. The entry
// stays in the catalogue either way, which is the difference from the routing this replaced: what
// moves is the HANDLE, and a later consumer reaches the same provider through `open`.

// ONE MORE CONNECTION TO THE PROVIDER IN `slot`, minted through the same `CONNECT` the served
// `open` uses. Zero when there is no live binding to ask, or when the ask failed.
//
// NOT A DUPLICATE OF THE CHANNEL THE PROVIDER WAS OFFERED ON. A duplicate shares the reply queue
// with whoever holds the original, which is the "two consumers competing over one reply queue" the
// whole per-consumer factory exists to prevent - and a change meant to honour that rule committed
// exactly it once, so it is written here where the next caller will read it.
fn mint_connection(catalogue: &mut Catalogue, nodes: &[Node], slot: usize) -> u64 {
	mint_scoped_connection(catalogue, nodes, slot, driver_protocol::Scope::Whole)
}

// THE SAME, SCOPED: a connection to ONE address or ONE line of a bus provider - the only kind of connection an
// `i2c-bus` or a `gpio-lines` publication ever gets, for a child binding with its claim and for the ACPI
// service. A scoped connection to any other kind, and an unscoped one to a bus, is refused here: the scope is
// what makes a bus connection safe to hand out, and a scope on anything else is a word with nothing behind it.
fn mint_scoped_connection(catalogue: &mut Catalogue, nodes: &[Node], slot: usize, scope: driver_protocol::Scope) -> u64 {
	let Some(binding) = catalogue.entries[slot].as_ref().map(|provider| provider.id.binding) else {
		return 0;
	};
	let Some(publisher) = nodes.iter().find(|node| node.id.same_function(binding) && node.id.generation == binding.generation).and_then(Publisher::of) else {
		return 0;
	};
	mint_on(catalogue, &publisher, slot, scope)
}

// A PUBLISHER'S LIVE BINDING, as a mint needs it: taken from its node - by `mint_scoped_connection`, or for a child's bind
// before it starts, since the bind holds only its own node.
#[derive(Clone, Copy)]
struct Publisher {
	id: BindingId,
	control: u64,
	entry: Option<&'static Entry>,
}

impl Publisher {
	fn of(node: &Node) -> Option<Publisher> {
		node.binding.as_ref().map(|live| Publisher { id: node.id, control: live.channel, entry: node.entry() })
	}
}

// THE MINT ITSELF, on the publisher of the provider in `slot`.
fn mint_on(catalogue: &mut Catalogue, publisher: &Publisher, slot: usize, scope: driver_protocol::Scope) -> u64 {
	let Some((binding, token, kind, taken)) = catalogue.entries[slot].as_ref().map(|provider| (provider.id.binding, provider.token, provider.kind, outstanding(provider))) else {
		return 0;
	};
	if driver_binding::scoped_only(kind) == (scope == driver_protocol::Scope::Whole) {
		print(b"DeviceManager: a connection was asked for with the wrong scope for its provider's kind; refused\n");
		return 0;
	}
	if !(publisher.id.same_function(binding) && publisher.id.generation == binding.generation) {
		return 0;
	}
	// AND THE BOOT'S OWN CONNECTIONS ARE CHECKED AGAINST THE DECLARATION TOO.
	//
	// This minted without consulting or incrementing anything, so a declared bound was already
	// understated before the first public `open`: the block probe takes one connection per block
	// provider and the role that mounts it takes another, and neither appeared against the
	// number the entry declares. A driver whose entry says it serves one consumer and is asked
	// for two by the boot itself is a manifest that is wrong about the driver, and finding that
	// out here is the point of declaring it.
	// FROM THE ENTRY THE PUBLISHER IS RUNNING, not the cursor - see `Node::entry`. A provider
	// belongs to a live binding, so its declared consumer bound is that driver's declaration and
	// not whichever candidate an operator has since selected for the next bind.
	let admits = publisher.entry.and_then(|entry| entry.provides.iter().find(|&&(declared, _, _)| declared == kind)).map_or(1, |&(_, _, consumers)| consumers);
	// A BUS'S SCOPED CONNECTIONS BY THE SHARED RULE (`driver_binding::admits_scoped`, host-tested); every other
	// kind by the one it always had.
	let refused = if driver_binding::scoped_only(kind) { !driver_binding::admits_scoped(kind, taken, admits) } else { taken >= admits };
	if refused {
		print(b"DeviceManager: a provider was asked for one more connection than its driver declares it admits; refused\n");
		return 0;
	}
	let (control, generation) = (publisher.control, publisher.id.generation);
	let Some((server, client)) = channel() else { return 0 };
	let mut payload = [0u8; driver_protocol::CONNECT_PAYLOAD_MAX];
	let len = driver_protocol::encode_connect(token, scope, &mut payload);
	if !send_frame(control, driver_protocol::Opcode::Connect, generation, &payload[..len], server, u32::MAX) {
		close(server);
		close(client);
		return 0;
	}
	if let Some(held) = catalogue.entries[slot].as_mut() {
		held.consumers = held.consumers.saturating_add(1);
	}
	client
}

// ---------------------------------------------------------------------------------------------- the ACPI service
//
// THE NAMESPACE IS BOUND AS IT ARRIVES: its rows reach this program as arrivals, and no bind round waits for it. What
// the arrivals cannot say is what the namespace attached to rows already bound - a companion joined to a function that
// bound before the service existed, and the lines and addresses the service holds through a controller - and that is
// read at each instance's "namespace loaded" report, once this program also holds that instance's connection.

// What the namespace attached to row `index` (`SYS_DEVICE_NODE`).
fn firmware_node(index: u64) -> Option<abi::FirmwareNode> {
	let mut node = abi::FirmwareNode::default();
	let answer = unsafe { syscall(abi::SYS_DEVICE_NODE, index, &mut node as *mut abi::FirmwareNode as u64, core::mem::size_of::<abi::FirmwareNode>() as u64, 0) } as i64;
	(answer == 0).then_some(node)
}

// THE IDENTITY A NODE'S FIRMWARE NODE HAS: a namespace row's own, or its PCI function's companion's path. `None` for a
// row the namespace describes nothing for.
fn firmware_identity(node: &Node) -> Option<alloc::string::String> {
	let part = &node.info.platform;
	if part.kind == abi::ROW_KIND_PLATFORM {
		return (part.source == abi::PLATFORM_SOURCE_ACPI).then(|| alloc::string::String::from_utf8_lossy(part.identity()).into_owned());
	}
	let attached = firmware_node(node.index)?;
	(attached.flags & abi::FIRMWARE_NODE_COMPANION != 0).then(|| alloc::string::String::from_utf8_lossy(attached.path()).into_owned())
}

fn acpi_admin_client() -> Option<proto::system::acpi_admin::Client<ipc_client::ChannelTransport>> {
	let chan = ACPI_ADMIN.load(core::sync::atomic::Ordering::Acquire);
	(chan != 0).then(|| proto::system::acpi_admin::Client::with_deadline(ipc_client::ChannelTransport { chan }, clock() + TICKS_PER_SECOND * 2))
}

// A connection that did not answer is an instance that ended: given up, and the next start's hand-off awaited.
fn acpi_admin_lost() {
	let old: u64 = ACPI_ADMIN.swap(0, core::sync::atomic::Ordering::AcqRel);
	if old != 0 {
		close(old);
		print(b"DeviceManager: the ACPI service's connection did not answer - its next instance's is awaited\n");
	}
}

fn say_acpi(parts: &[&[u8]]) {
	say_line(parts);
}

// ONE LINE, PRINTED WHOLE: `DeviceManager: `, the parts, and the newline in one write, so another program's output
// never lands inside it.
fn say_line(parts: &[&[u8]]) {
	let mut line: Vec<u8> = Vec::from(&b"DeviceManager: "[..]);
	for part in parts {
		line.extend_from_slice(part);
	}
	line.push(b'\n');
	print(&line);
}

// A driver's name as a line says it: underscores as dashes.
fn driver_text(name: &[u8]) -> Vec<u8> {
	name.iter().map(|byte| if *byte == b'_' { b'-' } else { *byte }).collect()
}

// ANSWER A DRIVER'S REQUEST FOR ITS NODE: the service's node channel, or word that there is none. False while nothing
// can be answered yet - no connection, or no namespace loaded.
fn answer_node_request(node: &mut Node, loaded_now: bool) -> bool {
	let Some((channel, generation)) = node.binding.as_ref().map(|binding| (binding.channel, node.id.generation)) else { return true };
	let Some(identity) = firmware_identity(node) else {
		let mut line: Vec<u8> = Vec::from(&b"DeviceManager: "[..]);
		line.extend(node.driver_name().iter().map(|byte| if *byte == b'_' { b'-' } else { *byte }));
		line.extend_from_slice(b" asked for its firmware node - the namespace describes none\n");
		print(&line);
		let _ = send_frame(channel, driver_protocol::Opcode::NodeAbsent, generation, &[], 0, u32::MAX);
		return true;
	};
	let Some(mut client) = acpi_admin_client() else { return false };
	match client.open_node(&identity) {
		Some(Ok(chan)) => {
			// ONE LINE, written whole: the driver it goes to prints as soon as the frame arrives.
			let mut line: Vec<u8> = Vec::from(&b"DeviceManager: handed "[..]);
			line.extend(node.driver_name().iter().map(|byte| if *byte == b'_' { b'-' } else { *byte }));
			line.extend_from_slice(b" its node channel (");
			line.extend_from_slice(identity.as_bytes());
			line.extend_from_slice(if loaded_now { b") at the ACPI service's namespace-loaded report\n" } else { b")\n" });
			print(&line);
			if !send_frame(channel, driver_protocol::Opcode::Node, generation, &[], chan, u32::MAX) {
				close(chan);
			}
			true
		}
		Some(Err(proto::system::Error::NotFound)) => {
			let _ = send_frame(channel, driver_protocol::Opcode::NodeAbsent, generation, &[], 0, u32::MAX);
			say_acpi(&[b"the ACPI service has no node ", identity.as_bytes(), b" - its driver is told there is none"]);
			true
		}
		Some(Err(_)) => false,
		None => {
			acpi_admin_lost();
			false
		}
	}
}

// THE CONNECTIONS A CONTROLLER'S FIRMWARE NODE LISTS, minted scoped through its published bus provider and handed to the
// service: each `_AEI` line with its trigger, each line a field reads (for level reads alone) and each address a field
// reaches.
#[derive(PartialEq, Eq)]
enum Granted {
	// Granted, or nothing to grant.
	Done,
	// The controller has not published the bus provider yet: asked again on a later pass.
	NotYet,
	// The service could not be reached.
	Lost,
}

fn grant_acpi_connections(nodes: &[Node], catalogue: &mut Catalogue, at: usize) -> Granted {
	let node = &nodes[at];
	let Some(attached) = firmware_node(node.index) else { return Granted::Done };
	// A PCI FUNCTION'S COMPANION, or a namespace row that is itself the controller.
	if attached.flags & (abi::FIRMWARE_NODE_COMPANION | abi::FIRMWARE_NODE_LISTS) == 0 || attached.aei().len() + attached.field_lines().len() + attached.field_addresses().len() == 0 {
		return Granted::Done;
	}
	let controller = alloc::string::String::from_utf8_lossy(attached.path()).into_owned();
	let slot_of = |catalogue: &Catalogue, kind: u16| catalogue.entries.iter().position(|entry| entry.as_ref().is_some_and(|provider| provider.kind == kind && provider.id.binding.same_function(node.id) && provider.id.binding.generation == node.id.generation));
	let mut wanted: Vec<(proto::system::AcpiConnectionKind, u32, u16, driver_protocol::Scope)> = Vec::new();
	for &value in attached.aei() {
		let trigger = driver_protocol::GpioTrigger::from_u8((value >> 24) as u8).unwrap_or(driver_protocol::GpioTrigger::Both);
		wanted.push((proto::system::AcpiConnectionKind::EventLine, value & 0xFFFF, driver_protocol::provider::GPIO_LINES, driver_protocol::Scope::GpioLine { line: value & 0xFFFF, trigger }));
	}
	for &line in attached.field_lines() {
		// A LINE `_AEI` ALREADY HOLDS is served on that connection: a controller grants each line once.
		if attached.aei().iter().any(|value| value & 0xFFFF == line) {
			continue;
		}
		wanted.push((proto::system::AcpiConnectionKind::FieldLine, line, driver_protocol::provider::GPIO_LINES, driver_protocol::Scope::GpioLine { line, trigger: driver_protocol::GpioTrigger::Level }));
	}
	for &address in attached.field_addresses() {
		let Ok(address) = u8::try_from(address) else { continue };
		wanted.push((proto::system::AcpiConnectionKind::FieldAddress, address as u32, driver_protocol::provider::I2C_BUS, driver_protocol::Scope::I2cAddress(address)));
	}
	for (kind, value, provider, scope) in wanted {
		let Some(slot) = slot_of(catalogue, provider) else { return Granted::NotYet };
		let connection = mint_scoped_connection(catalogue, nodes, slot, scope);
		if connection == 0 {
			say_acpi(&[b"a connection of ", controller.as_bytes(), b" for the ACPI service could not be minted"]);
			continue;
		}
		let Some(mut client) = acpi_admin_client() else {
			close(connection);
			return Granted::Lost;
		};
		match client.connection(&controller, &kind, &value, &connection) {
			Some(Ok(())) => {}
			// A CALL THAT NEVER REACHED A LIVE INSTANCE, or whose answer never came back, is not a refusal: it is the
			// ended instance's connection, used between the new one's "namespace loaded" report and the hand-off of
			// its own - and a grant marked done there was never made again, which left the new instance without the
			// connection. Given up as a lost instance's, and the whole grant made again on the hand-off.
			Some(Err(proto::system::Error::Again | proto::system::Error::CommitUncertain)) | None => {
				// A SEND THE ENDED INSTANCE'S CHANNEL REFUSED gives the connection back to this program, still live and
				// still holding its address or line at the controller. Kept, it held the field address for the rest of
				// the boot, and the grant made again on the hand-off was refused by the controller as a second holder.
				if matches!(client.last_error(), Some(proto::codec::TransportError::SendRefused)) {
					close(connection);
				}
				acpi_admin_lost();
				return Granted::Lost;
			}
			Some(Err(_)) => say_acpi(&[b"the ACPI service refused a connection of ", controller.as_bytes()]),
		}
	}
	let mut line = [0u8; 20];
	let n = decimal((attached.aei().len() + attached.field_lines().len() + attached.field_addresses().len()) as u64, &mut line);
	say_acpi(&[b"granted the ACPI service ", &line[..n], b" connection(s) of ", controller.as_bytes()]);
	Granted::Done
}

// ONE PASS: a new "namespace loaded" report acted on once this program holds a connection; every live binding that asked
// for its node answered; every controller's connections granted to the running instance - at the report, and for a
// controller bound after it, when it is.
fn acpi_pass(nodes: &mut [Node], catalogue: &mut Catalogue) {
	if ACPI_ADMIN.load(core::sync::atomic::Ordering::Acquire) == 0 {
		return;
	}
	let report: u64 = ACPI_REPORT.swap(0, core::sync::atomic::Ordering::AcqRel);
	let loaded_now = report != 0;
	if loaded_now {
		ACPI_LOADED.store(report, core::sync::atomic::Ordering::Release);
		let mut line = [0u8; 20];
		let n = decimal(report, &mut line);
		say_acpi(&[b"the ACPI service's instance ", &line[..n], b" loaded its namespace - reading the rows of every live binding again"]);
	}
	let loaded: u64 = ACPI_LOADED.load(core::sync::atomic::Ordering::Acquire);
	if loaded == 0 {
		return;
	}
	for at in 0..nodes.len() {
		let live = nodes[at].binding.is_some() && nodes[at].record.state == BindingState::Online;
		if !live {
			continue;
		}
		let generation = nodes[at].id.generation;
		if nodes[at].node_request != 0 && nodes[at].node_request == generation {
			if !answer_node_request(&mut nodes[at], loaded_now) {
				if ACPI_ADMIN.load(core::sync::atomic::Ordering::Acquire) == 0 {
					// The instance is gone; its successor's report will be acted on.
					ACPI_REPORT.store(0, core::sync::atomic::Ordering::Release);
					return;
				}
				continue;
			}
			nodes[at].node_request = 0;
		}
		if nodes[at].acpi_granted != (loaded, generation) {
			match grant_acpi_connections(nodes, catalogue, at) {
				Granted::Done => nodes[at].acpi_granted = (loaded, generation),
				Granted::NotYet => {}
				Granted::Lost => return,
			}
		}
	}
}

// One provider, as the wire describes it. `live` is what tells a publication from a withdrawal.
fn provider_info_wire(provider: &Provider, live: bool) -> proto::system::ProviderInfo {
	proto::system::ProviderInfo { kind: provider_kind_from_wire(provider.kind), bus: provider.id.binding.bus as u32, dev: provider.id.binding.dev as u32, func: provider.id.binding.func as u32, binding_generation: provider.id.binding.generation, slot: provider.id.slot as u32, provider_generation: provider.id.generation, live, name: alloc::string::String::from_utf8_lossy(provider.name()).into_owned().into(), platform: provider.id.binding.platform }
}

// One frame on one subscription. Answers false when the endpoint would not take it, which is a
// consumer that has gone.
fn send_provider_frame(subscriber: &mut Subscriber, info: &proto::system::ProviderInfo) -> bool {
	let mut frame = [0u8; 128];
	let mut frame_handles = wire::Handles::new();
	let Some(len) = proto::system::provider_catalogue::subscribe_frame(subscriber.seq, info, &mut frame, &mut frame_handles) else {
		for handle in frame_handles.as_slice() {
			close(*handle);
		}
		return false;
	};
	if !try_send_caps(subscriber.producer, &frame[..len], frame_handles.as_slice()) {
		for handle in frame_handles.as_slice() {
			close(*handle);
		}
		return false;
	}
	subscriber.seq = subscriber.seq.wrapping_add(1);
	true
}

// WHAT IS PUBLISHED, BY KIND, WITH THE MANAGER OWNING EVERY IDENTITY IN IT.
struct Catalogue {
	entries: Vec<Option<Provider>>,
	// Accepted tokens survive withdrawal: Disconnect has no provider generation, so a retired
	// connection must never alias a replacement. Released only after the binding is retired.
	used_tokens: Vec<(BindingId, u16)>,
	// Bumped every time a slot is filled, so a reused slot is never mistaken for the provider that
	// left it.
	generation: u32,
	// WHO IS LISTENING. See `Subscriber`.
	subscribers: [Option<Subscriber>; MAX_SUBSCRIBERS],
}

// A CONSUMER WATCHING ONE KIND, and the endpoint its frames go out on.
//
// `subscribe` returned a snapshot and the dispatcher never reached it: `OP_SUBSCRIBE` is a stream
// operation, so the generated `dispatch` answers `None` for it and the separate `subscribe_open` /
// `subscribe_frame` pair is the path - which nothing called. So the catalogue could be READ by
// nobody and could tell nobody anything, and the "late subscriber sees what is already there, and
// everything after it" contract was a sentence in the IDL.
//
// The snapshot and the live stream are ONE operation for the reason the IDL says: a provider
// published between a read and a registration would be in neither, which is the same race as a
// service started later seeing nothing.
struct Subscriber {
	// The producer end. The consumer end went to the subscriber in the reply.
	producer: u64,
	// The kind it asked about. A subscription is per kind, so a disk arriving does not wake the
	// service that watches network interfaces.
	kind: u16,
	seq: u32,
}

// How many subscriptions the catalogue serves at once. One per consumer that watches a kind, and a
// consumer that has gone is reaped at its first unsendable frame - so this bounds the LIVE ones.
const MAX_SUBSCRIBERS: usize = MAX_CATALOGUE_CLIENTS;

// THE TWO EFFECTS AN EMPTIED PUBLICATION OWES, as the library names them. See
// `driver_binding::Withdrawn`: the loop and its order are the library's and are under test there;
// what is here is the syscall and the send.
impl driver_binding::Withdrawn<Provider> for Catalogue {
	fn close_channel(&mut self, provider: &Provider) {
		if provider.handle != 0 {
			// SAFETY: the handle belongs to this catalogue and the slot it came from is empty.
			close(provider.handle);
		}
	}

	fn announce_gone(&mut self, provider: &Provider) {
		// SAFETY: sends on subscriber channels this catalogue owns.
		self.announce(provider, false);
	}
}

impl Catalogue {
	const fn new() -> Self {
		Self { entries: Vec::new(), used_tokens: Vec::new(), generation: 0, subscribers: [const { None }; MAX_SUBSCRIBERS] }
	}

	// REGISTER A SUBSCRIBER AND HAND IT WHAT IS ALREADY THERE, in one step, because the two cannot
	// be separated without a window. Answers false when it could not be registered, in which case
	// the caller closes the endpoint rather than serving a stream nothing will ever write to.
	fn subscribe_stream(&mut self, kind: u16, producer: u64) -> bool {
		// DEAD SUBSCRIPTIONS ARE REAPED BEFORE ONE IS REFUSED (added 2026-09-02).
		//
		// A subscriber was forgotten only when `announce` next FAILED to send it something, and
		// that needs a publication or a withdrawal of its own kind. On a machine whose provider
		// set is stable - which is every machine after bring-up - nothing ever announces again,
		// so a consumer that exits leaves its slot occupied for the life of the boot. Eight
		// consumer restarts and the ninth subscription is refused with every provider still
		// there, which is the late-subscriber contract failing for a reason that has nothing to
		// do with how many consumers there are.
		//
		// Reaped HERE rather than every pass: the count only matters when a slot is wanted, and
		// probing eight endpoints on every turn of the standing loop would pay for it on every
		// heartbeat instead. Putting the producer ends in the wait set would notice sooner and
		// costs eight wait entries permanently, which is the more expensive answer to a question
		// nobody asks until the array is full.
		if self.subscribers.iter().all(Option::is_some) {
			self.reap_dead_subscribers();
		}
		let Some(slot) = self.subscribers.iter().position(Option::is_none) else {
			print(b"DeviceManager: the provider catalogue has as many subscribers as it will hold; refusing another\n");
			// The endpoint goes back rather than being held by a subscription that does not
			// exist: closing it is what tells the consumer the stream ended before it began.
			close(producer);
			return false;
		};
		let mut subscriber = Subscriber { producer, kind, seq: 0 };
		// EVERYTHING OF THAT KIND PUBLISHED RIGHT NOW, before the registration is visible to a
		// publication - this function holds `&mut self`, so nothing can publish in between.
		for index in 0..self.entries.len() {
			let Some(provider) = self.entries[index].as_ref() else { continue };
			if provider.kind != kind {
				continue;
			}
			let info = provider_info_wire(provider, true);
			if !send_provider_frame(&mut subscriber, &info) {
				close(producer);
				return false;
			}
		}
		self.subscribers[slot] = Some(subscriber);
		true
	}

	// EVERY SUBSCRIPTION WHOSE CONSUMER HAS GONE, CLOSED AND FORGOTTEN.
	//
	// The probe is a non-blocking RECEIVE on the producer end, which is not a channel this service
	// ever reads for content: nothing is on the other side that sends, so a live consumer answers
	// `Empty` and a gone one answers `Closed`. That is the same fact `announce` learns from a failed
	// send, without needing something to announce.
	fn reap_dead_subscribers(&mut self) {
		let mut buf: [u8; 1] = [0; 1];
		for slot in 0..MAX_SUBSCRIBERS {
			let Some(subscriber) = self.subscribers[slot].as_ref() else { continue };
			if matches!(try_recv_caps(subscriber.producer, &mut buf), PolledCaps::Closed)
				&& let Some(dead) = self.subscribers[slot].take()
			{
				close(dead.producer);
				print(b"DeviceManager: a provider subscription whose consumer has gone is closed and its slot given back\n");
			}
		}
	}

	// A PUBLICATION OR A WITHDRAWAL, TO EVERYONE WATCHING THAT KIND. A subscriber whose endpoint
	// will not take the frame has gone: it is closed and forgotten rather than retried, because a
	// consumer that cannot be told is not a consumer.
	fn announce(&mut self, provider: &Provider, live: bool) {
		let info = provider_info_wire(provider, live);
		for slot in 0..MAX_SUBSCRIBERS {
			let Some(subscriber) = self.subscribers[slot].as_mut() else { continue };
			if subscriber.kind != provider.kind {
				continue;
			}
			if !send_provider_frame(subscriber, &info) {
				if let Some(dead) = self.subscribers[slot].take() {
					close(dead.producer);
				}
			}
		}
	}

	// Close every subscription. The manager is going away, and a stream whose producer stays open is
	// a consumer waiting for frames nobody will send.
	fn close_subscriptions(&mut self) {
		for slot in 0..MAX_SUBSCRIBERS {
			if let Some(dead) = self.subscribers[slot].take() {
				close(dead.producer);
			}
		}
	}

	// Take everything a committed binding offered into the catalogue, minting an id for each.
	//
	// Answers how many were published. A handle the catalogue has no room for is CLOSED rather than
	// dropped: a handle this service keeps and never serves is a channel the driver waits on
	// forever, and one it silently discards is a provider the machine has and cannot see.
	// THE LIVE PROVIDER OF `kind` THE FUNCTION `controller` PUBLISHES - whichever binding of it is live.
	fn serving(&self, controller: BindingId, kind: u16) -> Option<usize> {
		self.entries.iter().position(|entry| entry.as_ref().is_some_and(|provider| provider.kind == kind && provider.id.binding.same_function(controller)))
	}

	fn publish_all(&mut self, binding: BindingId, entry: &'static Entry, offers: &mut Offers) -> usize {
		let mut published: usize = 0;
		for index in 0..offers.count {
			let handle = offers.handles[index];
			if handle == 0 {
				continue;
			}
			offers.handles[index] = 0;
			// Tokens stay reserved for this exact binding generation, even after withdrawal.
			if self.used_tokens.contains(&(binding, offers.tokens[index])) {
				print(b"DeviceManager: a binding repeated a provider token; refused\n");
				close(handle);
				continue;
			}
			// A KIND THIS ENTRY NEVER DECLARED, OR ONE PAST WHAT IT DECLARED. `system-manifest`
			// checks the declaration is coherent; this checks the driver honoured it, which is
			// the half no build-time check can do. A compromised driver advertising itself as a
			// disk is refused here, with its handle closed rather than kept.
			let kind = offers.kinds[index];
			let Some(&(_, most, _)) = entry.provides.iter().find(|&&(declared, _, _)| declared == kind) else {
				print(b"DeviceManager: ");
				print(entry.name);
				print(b" offered a provider kind it does not declare in `provides`; refused\n");
				close(handle);
				continue;
			};
			if self.count_for(binding, kind) >= most as usize {
				print(b"DeviceManager: ");
				print(entry.name);
				print(b" offered more providers of one kind than it declares in `provides`; refused\n");
				close(handle);
				continue;
			}
			// Reserve identity history before committing or announcing the publication. Refused
			// offers consume neither a token nor the live declaration allowance.
			if self.used_tokens.try_reserve(1).is_err() {
				print(b"DeviceManager: no memory for provider token history; refused\n");
				close(handle);
				continue;
			}
			let slot = match self.entries.iter().position(Option::is_none) {
				Some(slot) => slot,
				None => {
					if self.entries.len() > u16::MAX as usize || self.entries.try_reserve(1).is_err() {
						print(b"DeviceManager: no memory or wire identity remains for a provider; refused\n");
						close(handle);
						continue;
					}
					self.entries.push(None);
					self.entries.len() - 1
				}
			};
			self.used_tokens.push((binding, offers.tokens[index]));
			self.generation = self.generation.wrapping_add(1);
			// ZERO, BECAUSE NOBODY HAS BEEN GIVEN A CONNECTION YET. This was `1` on the argument
			// that the offer a publication carries IS a connection - and the offer is not handed
			// to anybody at publication: it sits in this entry until `take` or `open` moves it.
			// Counting it here made the DEFAULT provider unusable through the public factory:
			// `open` refuses at the declared limit, a kind declaring one consumer was already at
			// it, and the retained handle was reachable only through the private `take` this
			// milestone exists to replace.
			//
			// The count is now what it says it is - how many consumers have been GIVEN a
			// connection - and every path that hands one out is the path that increments it:
			// `take`, `mint_connection` and `open`.
			let mut name = [0u8; driver_protocol::MAX_PROVIDER_NAME];
			let published_name = offers.name(index);
			name[..published_name.len()].copy_from_slice(published_name);
			// THE OFFERED ENDPOINT OF A BUS SERVES NOTHING: it would be an unscoped connection to the whole
			// controller, the driver keeps no end of it, and it is closed here without being counted - so
			// only the scoped connections this program mints count against `consumers`.
			let handle = if driver_binding::keeps_offered_endpoint(kind) {
				handle
			} else {
				close(handle);
				0
			};
			let provider = Provider { id: ProviderId::new(binding, slot as u16, self.generation), kind: offers.kinds[index], token: offers.tokens[index], handle, consumers: 0, name, name_len: published_name.len() as u8 };
			// AND EVERYONE WATCHING THAT KIND IS TOLD, which is the live half of a subscription:
			// a consumer that subscribed before this driver bound sees it appear.
			self.announce(&provider, true);
			self.entries[slot] = Some(provider);
			published += 1;
		}
		offers.count = 0;
		published
	}

	// The channel of the first published provider of `kind` that has not been handed out yet.
	//
	// THE ENTRY STAYS. Handing the channel to a consumer does not unpublish the provider - it is
	// still there, still belongs to its binding, and still has to be withdrawn when that binding
	// ends. Removing the entry was the first version and it made the catalogue a staging area that
	// reported nothing: everything routed, so everything read as absent.
	//
	// The HANDLE is what moves, and it moves once. A second take of one kind answers 0 rather than
	// handing one capability to two consumers, which is two consumers competing over one reply queue
	// and not two connections.
	// THE SAME MOVE, BUT ONLY FROM ONE PUBLISHER (added 2026-09-01).
	//
	// `take` below chooses among EVERY unclaimed provider of a kind, by bus address. That is right
	// where the caller is choosing among all of them - the boot's four block volumes - and wrong
	// where the caller is routing ONE driver's offers, which is what `route_offers` does: it was
	// calling the global form, so "the USB stick's block service" was whichever block provider
	// happened to be unclaimed and lowest-addressed at that moment, not the one the xHCI driver
	// published. An extra unclaimed non-xHCI disk could therefore be handed over as `USBBLOCK`.
	//
	// The previous round rejected an audit finding about this on the grounds that the take sits
	// inside `route_offers` and is therefore origin-scoped by construction. It is not: where a call
	// SITS says nothing about what it SELECTS, and this one selected from the whole catalogue. The
	// binding is what makes origin a rule rather than a likelihood, so it is passed in.
	// AND THERE IS NO PRIVATE TAKE LEFT AT ALL (2026-09-13).
	//
	// `take_from` stood here: it lifted one binding's publication OUT of the catalogue and handed
	// the raw channel to a consumer this program picked by the driver's artifact name. Its last
	// caller was the development channel's byte pipe, and that pipe is now an ordinary provider -
	// published, subscribed to, and opened by the agent itself. So the method has no caller in any
	// image, and a routing primitive with no caller is not kept for the next one: what made it
	// necessary was a consumer that could not ask, and there is no longer such a consumer.
	fn take(&mut self, kind: u16) -> u64 {
		// Deterministic handoff order only. StorageService classifies every probe and ServiceManager
		// selects media roles from its table; USB discovery matches the exact publishing binding.
		let Some(slot) = driver_binding::next_handoff_slot(&self.entries, |provider| provider.kind == kind && provider.handle != 0, |provider| provider.id) else {
			return 0;
		};
		match self.entries[slot].as_mut() {
			Some(provider) => {
				let handle = provider.handle;
				provider.handle = 0;
				// AND IT IS ONE CONSUMER, COUNTED. This moved a connection to a consumer without
				// touching the count, so the declared bound described the connections `open` had
				// minted and not the ones this provider is actually serving.
				provider.consumers = provider.consumers.saturating_add(1);
				handle
			}
			None => 0,
		}
	}

	// Withdraw one publication of `binding`, named by the token its publisher chose.
	//
	// Answers the id it had, so a caller can say WHICH provider went away rather than that one did.
	fn withdraw(&mut self, binding: BindingId, token: u16) -> Option<ProviderId> {
		let slot = self.entries.iter().position(|entry| entry.as_ref().is_some_and(|provider| provider.binding_is(binding) && provider.token == token))?;
		let provider = self.entries[slot].take()?;
		if provider.handle != 0 {
			close(provider.handle);
		}
		// AND EVERYONE WATCHING THAT KIND IS TOLD. A withdrawal that only removed the local
		// entry left a consumer holding a channel whose server is gone, which looks exactly like
		// one that is idle.
		self.announce(&provider, false);
		Some(provider.id)
	}

	// Withdraw everything a binding published, which is what the end of that binding means.
	fn withdraw_binding(&mut self, binding: BindingId) -> usize {
		// Take and announce one slot at a time. Withdrawal needs no allocation, even when the
		// catalogue grew because several devices matched the same registry entry.
		let mut gone = 0;
		for slot in 0..self.entries.len() {
			if !self.entries[slot].as_ref().is_some_and(|provider| provider.binding_is(binding)) {
				continue;
			}
			let taken = [self.entries[slot].take()];
			gone += driver_binding::apply_withdrawal(&taken, self);
		}
		gone
	}

	// Called after final teardown closes the old binding channel and prevents further offers.
	// Visibility removal alone must not release these names while old frames can still arrive.
	fn retire_binding(&mut self, binding: BindingId) {
		self.used_tokens.retain(|(owner, _)| *owner != binding);
	}

	// How many providers of `kind` THIS BINDING has published, which is what a per-entry bound is
	// about: two controllers of one kind each publishing one is not one controller publishing two.
	fn count_for(&self, binding: BindingId, kind: u16) -> usize {
		self.entries.iter().filter(|entry| entry.as_ref().is_some_and(|provider| provider.binding_is(binding) && provider.kind == kind)).count()
	}

	// A CONSUMER OF ONE PUBLICATION HAS GONE, so its place against the declared bound comes back.
	//
	// Named by the publisher's own token, like a withdrawal: a driver never sees a `ProviderId`.
	// Saturating, because a driver reporting more departures than it was given connections is a
	// driver to disbelieve rather than a count to wrap into a bound nobody declared.
	fn disconnected(&mut self, binding: BindingId, token: u16) {
		if let Some(provider) = self.entries.iter_mut().filter_map(Option::as_mut).find(|provider| provider.binding_is(binding) && provider.token == token) {
			provider.consumers = provider.consumers.saturating_sub(1);
		}
	}

	// How many providers this binding has published, of any kind.
	fn count_for_binding(&self, binding: BindingId) -> usize {
		self.entries.iter().filter(|entry| entry.as_ref().is_some_and(|provider| provider.binding_is(binding))).count()
	}

	// How many providers of `kind` are published. The answer a subscriber wants, and the one the
	// four fixed locals could only give up to four.

	fn count_of(&self, kind: u16) -> usize {
		self.entries.iter().filter(|entry| entry.as_ref().is_some_and(|provider| provider.kind == kind)).count()
	}
}

// HOW MANY CONNECTIONS TO THIS PROVIDER EXIST OR ARE PROMISED.
//
// The connections handed out, PLUS the offered channel while it is still sitting in the entry. The
// offered one is not a consumer yet - nobody holds it - but it is a connection this driver made and
// is serving, and it will go to whoever asks next. So a path that would MINT a new one has to count
// it, or a provider declaring one consumer would mint a second endpoint for a driver already serving
// the first, and the two would compete over one reply queue - the exact failure the per-consumer
// factory exists to prevent.
//
// A path that hands out the OFFERED channel does not add to this: it moves the same connection from
// promised to held.
fn outstanding(provider: &Provider) -> u16 {
	provider.consumers.saturating_add(u16::from(provider.handle != 0))
}

impl Provider {
	// WHAT THE PUBLISHER CALLS IT, as it was offered. Empty for a publication with no name, which is
	// every one until a driver publishes two providers of a single kind.
	fn name(&self) -> &[u8] {
		&self.name[..self.name_len as usize]
	}

	// Whether this provider belongs to that binding - the same function AND the same generation,
	// because a provider published by a binding that is over is not this binding's.
	fn binding_is(&self, binding: BindingId) -> bool {
		// THE SHARED RULE, not a second copy of it. `driver_binding::ProviderId::belongs_to` is what
		// the host-testable `Publications` asks as well, so the withdrawal this catalogue performs
		// and the one the race test drives are the same decision.
		self.id.belongs_to(binding)
	}
}

/// How long a send to a DRIVER may wait for room before it is called a failed send.
///
/// ONE SECOND, IN THE TICK EVERY DEADLINE HERE IS IN. A driver whose queue is full for a moment is
/// a driver under load; one whose queue is full for a second has stopped reading, which is the
/// condition the heartbeat above exists to notice.
const SEND_ROOM_TICKS: u64 = 100;

/// A send that gives up instead of parking this program for ever.
///
/// **`send_blocking` WAITS WITH NO END**, and the peer here is a DRIVER - a separate process that
/// can stop reading. The supervisor's loop sends a heartbeat to every bound driver on every pass, so
/// one driver with a full queue takes the whole supervisor down with it: no catalogue, no device
/// policy, no bus events, no teardowns, and no chassis events. That is the same shape as the three
/// receives in this file that were waits with no end, and it is the same fix - a bound, after which
/// the answer is `false` and the caller's existing failure path runs.
fn send_with_room(channel: u64, bytes: &[u8], xfer: u64) -> bool {
	send_with_room_at(channel, bytes, xfer).is_some()
}

/// The same send, answering WHEN IT WAS DELIVERED - and None when it was not.
///
/// The tick is read immediately before each attempt and only the delivering one's is kept, so it is never later than the
/// moment the message was queued: an answer to it is stamped at that tick or after, and a frame stamped before it was on
/// its way already. A tick of zero is a tick.
fn send_with_room_at(channel: u64, bytes: &[u8], xfer: u64) -> Option<u64> {
	let deadline = clock().saturating_add(SEND_ROOM_TICKS);
	loop {
		let asked = clock();
		match try_send_outcome(channel, bytes, xfer) {
			SendOutcome::Delivered => return Some(asked),
			SendOutcome::Failed => return None,
			SendOutcome::Stalled => {
				if clock() >= deadline {
					return None;
				}
				yield_now();
			}
		}
	}
}

// One frame's bytes, written into `frame`: the header and the payload. Answers the length.
fn encode_frame(frame: &mut [u8; driver_protocol::HEADER_LEN + driver_protocol::MAX_PAYLOAD], opcode: driver_protocol::Opcode, generation: u64, payload: &[u8]) -> usize {
	let header = driver_protocol::Header { version: driver_protocol::VERSION, opcode, generation, payload_len: payload.len() as u32 };
	frame[..driver_protocol::HEADER_LEN].copy_from_slice(&header.encode());
	frame[driver_protocol::HEADER_LEN..driver_protocol::HEADER_LEN + payload.len()].copy_from_slice(payload);
	driver_protocol::HEADER_LEN + payload.len()
}

// One frame, sent only if the driver's queue has room NOW - and why not, when it has none. The heartbeat's send: see
// `tick_heartbeats`.
fn offer_frame(channel: u64, opcode: driver_protocol::Opcode, generation: u64, payload: &[u8]) -> SendOutcome {
	let mut frame = [0u8; driver_protocol::HEADER_LEN + driver_protocol::MAX_PAYLOAD];
	let len = encode_frame(&mut frame, opcode, generation, payload);
	try_send_outcome(channel, &frame[..len], 0)
}

// Ask a driver to stop, and keep WHEN the question reached it. Every planned stop goes through here - an operator's
// disable, a lost dependency, a device that left or failed, and the shutdown - because a `STOPPED` is only an answer to a
// `STOP` that was delivered, whoever asked. Answers whether it was.
//
// THE WINDOW OPENS WITH THE QUESTION: what was settled before it was about the bind.
fn send_stop(node: &mut Node) -> bool {
	let Some(binding) = &node.binding else { return false };
	let mut frame = [0u8; driver_protocol::HEADER_LEN + driver_protocol::MAX_PAYLOAD];
	let len = encode_frame(&mut frame, driver_protocol::Opcode::Stop, node.id.generation, &[]);
	node.exchange.settled = false;
	node.exchange.stop_sent = send_with_room_at(binding.channel, &frame[..len], 0);
	node.exchange.stop_sent.is_some()
}

// Send one frame, optionally moving one capability with it under `mask`.
fn send_frame(channel: u64, opcode: driver_protocol::Opcode, generation: u64, payload: &[u8], handle: u64, mask: u32) -> bool {
	let mut frame = [0u8; driver_protocol::HEADER_LEN + driver_protocol::MAX_PAYLOAD];
	let len = encode_frame(&mut frame, opcode, generation, payload);
	let bytes = &frame[..len];
	// THE PLAIN SEND IS THE ONE THAT REPEATS. A frame that MOVES a capability is a bind, a stop or a
	// resource hand-over - once per driver per transition - while the plain one was also the heartbeat
	// this loop sends to every bound driver on every pass, which is the send that can park a supervisor
	// for ever; the heartbeat waits for nothing now and goes through `offer_frame`, because a bounded
	// wait on every pass was still a second's wait in front of every other driver. The attenuated path
	// keeps its wait: it is not on the repeating path, and a capability transfer that gave up half way
	// is a harder thing to be right about than one that waits.
	// SUPERVISOR-WAIT-OK: a frame that MOVES a capability is once per driver per transition, not the
	// per-pass heartbeat, and a transfer that gave up half way is harder to be right about than one
	// that waits. The repeating send above it is the bounded one.
	if handle == 0 { send_with_room(channel, bytes, 0) } else { send_blocking_attenuated(channel, bytes, handle, mask) }
}

// GIVE THE ATTEMPT BACK AND STOP TRYING.
//
// The node lands where the table allows a failed bind to land, and never in `Unbound`: that is where
// a node STARTS and what invites a bind, so a failed bind landing there is a bind that immediately
// happens again with nothing recorded about why the last one did not work.
//
// `Backoff` when the teardown confirmed and there is something a later attempt could change,
// `Failed` when there is not, `Quarantined` when the release could not be confirmed - which outranks
// both, because a device that may still be live is not a device to try again on.
// The same, for a failure that happened BEFORE the binding was installed and may still have attempts.
//
// `give_up` hardcoded "no attempts left", on the reasoning that it "is only called once the decision
// to stop trying has been made". That is true of the post-`Online` paths and false of `begin_bind`,
// which calls it for `SpawnFailed` and for a `DriverExited` while sending the initial frames - both of
// which the crate's own `retryable()` classifies as worth another try. So a transient spawn shortage
// ended the node permanently, and M3's `Stopping -> Backoff` edge was unreachable from the one place
// that needed it.
fn give_up_retryable(record: &mut BindingRecord, txn: &mut Attempt, offers: &mut Offers, pending: &mut Option<Teardown>, deadline: u64, cause: FailureCause, driver_name: &[u8], further: Further) -> bool {
	give_up_with_budget(record, txn, offers, pending, deadline, cause, driver_binding::StopIntent::Fault, driver_name, if cause.retryable() { further } else { Further::No })
}

// The same, for a node that was asked to stop rather than one that failed.
//
// THE INTENT IS WHAT `Stopping` RESOLVES AGAINST. P02M0162's table sends a confirmed teardown on to
// `Backoff` and then back to `Binding`, which is right for a driver that died and exactly wrong for
// one that was asked to stop: the operator stops it and it starts again. An UNCONFIRMED teardown
// ignores the intent entirely and ends at `Quarantined`, because what is unknown is whether the
// device is still live and no intent changes that.
fn give_up_with(record: &mut BindingRecord, txn: &mut Attempt, offers: &mut Offers, pending: &mut Option<Teardown>, deadline: u64, cause: FailureCause, intent: driver_binding::StopIntent, driver_name: &[u8]) -> bool {
	give_up_with_budget(record, txn, offers, pending, deadline, cause, intent, driver_name, Further::No)
}

// `further` is what the table's confirmed outcome branches on - see `give_up_retryable`.
#[allow(clippy::too_many_arguments)]
fn give_up_with_budget(record: &mut BindingRecord, txn: &mut Attempt, offers: &mut Offers, pending: &mut Option<Teardown>, deadline: u64, cause: FailureCause, intent: driver_binding::StopIntent, driver_name: &[u8], further: Further) -> bool {
	// THE PATH THROUGH THE TABLE DEPENDS ON WHETHER A DEVICE WAS TAKEN, and flattening that was
	// wrong. `Binding -> Failed` is for a transaction that failed BEFORE the claim; once there
	// is a device to quieten, the table's only way out is `Binding -> Stopping -> Failed`,
	// because `Stopping` is what "there is a teardown to run" means. Going straight to `Failed`
	// records a node that never had a device, which is a different story about the same boot.
	let took_the_device = txn.held.claim != 0;
	if took_the_device && record.state != BindingState::Stopping {
		record.move_to(BindingState::Stopping, Some(cause));
	}
	// STEPS 1 TO 3. Where the node lands is decided when the confirmations arrive, so it is
	// recorded on the teardown rather than applied now - see `resolve_teardown`.
	let mut teardown = txn.begin_teardown(offers, deadline);
	teardown.cause = cause;
	// `give_up` is only reached once the decision to stop trying has been made, so there are no
	// attempts left to spend - which for a fault is `Failed`, and for the other intents is
	// whatever they say. `Shutdown` answers None: the manager is going away, so there is no next
	// binding to describe and entering a state nobody will read is a state nobody wrote down for
	// a reason.
	teardown.landed = intent.confirmed_lands_at(further != Further::No);
	teardown.retrying = false;
	teardown.intent = intent;
	teardown.quiet = further == Further::Quietly;
	if teardown.quiet {
		*pending = Some(teardown);
		return false;
	}
	print(b"DeviceManager: ");
	print_driver_name(driver_name);
	if intent == driver_binding::StopIntent::Fault {
		print(b" did not bind (");
		print(cause.name());
		print(b") - stopping it");
	} else {
		print(b" was stopped (");
		print(intent.name());
		print(b") - stopping it");
	}
	print(b"\n");
	*pending = Some(teardown);
	false
}

// STEP 4, AND THE ONLY PLACE A TEARDOWN ENDS. Answers `Some` once both confirmations have arrived or
// the teardown deadline has passed, and `None` while the node is still `Stopping` and waiting.
fn resolve_teardown(node: &mut Node, driver_name: &[u8], now: u64) -> Option<BindingState> {
	let Some(teardown) = node.teardown.as_mut() else { return None };
	let mut closes = Syscalls;
	let deadline = teardown.deadline;
	// A CONFIRMATION THAT IS THERE IS READ BEFORE THE DEVICE IS CALLED UNCONFIRMED. A wait hands over one ready handle a
	// pass, the lowest in its set first, so with several drivers failing at once a node late in it is not reached until the
	// earlier ones are quiet - and its slice was judged by when this manager came round, with the exit and the settled claim
	// both waiting: a device that had been given back was kept from its driver for the boot.
	if now >= deadline {
		teardown.pending.exited |= teardown.pending.process != 0 && poll_ready(teardown.pending.process);
		if teardown.pending.state.is_none() && teardown.pending.claim != 0 {
			teardown.pending.state = settled_claim(teardown.pending.claim);
		}
	}
	let confirmed = match teardown.pending.settle(&mut closes, now, deadline)? {
		driver_binding::Settled::Free => BindingState::Backoff,
		driver_binding::Settled::Unconfirmed => BindingState::Quarantined,
	};
	let (cause, landed, retrying) = (teardown.cause, teardown.landed, teardown.retrying);
	let (planned_stop, intent, began_at, quiet) = (teardown.planned_stop, teardown.intent, teardown.began_at, teardown.quiet);
	node.teardown = None;
	// Cleanup of an empty transaction only proves that this manager owns nothing.
	// A kernel quarantine observed at acquisition is terminal even when that cleanup succeeds.
	if node.record.state == BindingState::Quarantined {
		return Some(BindingState::Quarantined);
	}
	if confirmed == BindingState::Quarantined {
		node.record.move_to(BindingState::Quarantined, Some(FailureCause::TeardownUnconfirmed));
		print(b"DeviceManager: ");
		print_driver_name(driver_name);
		print(b" - the teardown did not confirm, so this device is quarantined for the boot\n");
		if planned_stop {
			print(b"DeviceManager: ");
			print_driver_name(driver_name);
			print(b" answered the stop, and its teardown did NOT confirm - nothing here says its work was flushed: ");
			print(intent.name());
			print(b"\n");
			// AND THIS ONE IS AN INCIDENT, which is why `advance` no longer captures one for an
			// answered stop. A planned stop that ends in `Quarantined` is a device that may still
			// be live, and that is exactly the thing an operator has to be able to read
			// afterwards - so the capture happens HERE, where the failure became known, and
			// carries the cause that describes it rather than the one the stop was labelled with.
			let report = capture(node, FailureCause::TeardownUnconfirmed);
			report_incident(driver_name, &report);
			node.keep_incident(report);
		}
		return Some(BindingState::Quarantined);
	}
	if planned_stop {
		say_line(&[&driver_text(driver_name), b" stopped cleanly: ", intent.name()]);
	}
	if retrying {
		node.record.move_to(BindingState::Backoff, Some(cause));
		node.ended_at = began_at;
		if quiet {
			return Some(BindingState::Backoff);
		}
		print(b"DeviceManager: restarting ");
		print_driver_name(driver_name);
		// WHAT ITS CHAIN HAS LEFT, said with it: a recovery the boot's deadline had clamped to under a second looked
		// in the log exactly like one with two minutes in hand, until its driver was failed with its answer unread.
		if node.incident.deadline != 0 {
			let mut number = [0u8; 20];
			let n = decimal(node.incident.deadline.saturating_sub(now), &mut number);
			print(b", ");
			print(&number[..n]);
			print(b" tick(s) of its window left");
		}
		print(b"\n");
		return Some(BindingState::Backoff);
	}
	let state = match landed {
		Some(landed) if node.record.move_to(landed, Some(cause)) => landed,
		_ => node.record.state,
	};
	if quiet && state == BindingState::Backoff {
		return Some(state);
	}
	print(b"DeviceManager: ");
	print_driver_name(driver_name);
	print(b" - the node is ");
	print(state.name());
	// A FAILURE ANOTHER BIND COULD HAVE CHANGED, AND THERE IS NONE LEFT: said apart from one that ended the device by itself.
	if state == BindingState::Failed && cause.retryable() && node.allowance(now).is_none() {
		print(b": ");
		print(service_logic::restart_schedule::Over::Spent.text().as_bytes());
	}
	print(b"\n");
	Some(state)
}

// GIVE THE ATTEMPT BACK AND TRY AGAIN. Answers false when the teardown did not confirm, which ends
// the node rather than rebinding over a device that may still be writing to memory.
fn retry_or_quarantine(txn: &mut Attempt, offers: &mut Offers, pending: &mut Option<Teardown>, deadline: u64, cause: FailureCause, quiet: bool) {
	let mut teardown = txn.begin_teardown(offers, deadline);
	teardown.cause = cause;
	teardown.retrying = true;
	teardown.quiet = quiet;
	*pending = Some(teardown);
}

// Launch (and, on a crash during bring-up, restart) the driver for device `i`,
// handing it only that device's MMIO capability and info. Returns true once the
// driver reports in. If a started driver crashes before reporting, the kernel tears
// it down and its bootstrap channel peer-closes (recv returns Closed); DeviceManager
// then re-acquires a fresh capability and respawns it, up to a few times - the
// driver crash/restart cycle. Drivers do not crash in normal operation, so the
// restart path is dormant on a healthy boot.
// ------------------------------------------------------- the one wait
//
// SHORT NON-BLOCKING STEPS DRIVEN FROM ONE CENTRAL WAIT.
//
// Bring-up used to be a blocking `launch_one` per device: claim, spawn, and then park on the
// handshake until it answered. One driver that never answered held the manager, and every other
// device waited behind the bring-up of a device nobody was using. An actor framework is not needed
// for this and is not wanted - what is needed is that no step blocks.
//
// The wait set is two handles per node in flight: its channel, and its process. The second is what
// makes an exit an EVENT rather than something discovered by a read failing.

// The ceiling on nodes in flight at once, from the kernel's wait-set limit and two handles each.
const MAX_NODES_IN_FLIGHT: usize = abi::MAX_WAIT_HANDLES / 2;

// What a handle in the wait set is: a driver's channel, its process, or the claim of a teardown
// waiting to settle.
const WAIT_CHANNEL: u8 = 0;
const WAIT_EXIT: u8 = 1;
const WAIT_CLAIM: u8 = 2;

// WHEN THE NEXT BIND WINDOW CLOSES, for the wait to come back at.
//
// IT EXPIRES NOTHING. It used to queue a timeout for every window the clock had passed, and the clock passing one is no
// evidence that nothing came: the answer may have arrived while this program was starting another driver, and be waiting
// unread. The wake is a reason to look at the channel again, and `drain_channel` is where looking decides.
fn tick_handshakes(nodes: &[Node], mut soonest: u64) -> u64 {
	for node in nodes.iter().filter(|node| node.binding.is_some() && node.record.state == BindingState::Binding) {
		let due = window_of(node);
		if due != 0 && (soonest == 0 || due < soonest) {
			soonest = due;
		}
	}
	soonest
}

// THE STATE A RELEASED CLAIM ENDED IN, or None while it has not: a read that failed, or one that says the release has not
// settled after the handle signalled, is neither a terminal state nor a confirmation, and a teardown that cannot learn one
// ends at its deadline.
fn settled_claim(claim: u64) -> Option<u32> {
	device_claim_info(claim).ok().filter(|info| info.settled != 0).map(|info| info.state)
}

// WHAT A WAKE ON ONE OF A NODE'S OWN HANDLES MEANS, in the one place both loops ask.
//
// AN EXIT IS READ AFTER THE CHANNEL AND NOT INSTEAD OF IT. A wait over several handles looks at them one after another, so
// a driver that says its last word and goes between two of those looks is reported by its process and not by its channel -
// and its answer to a stop, or its reason for refusing the bind, is still queued. Taken as `Exited` there and then, a clean
// stop was recorded as a driver that died and a refusal lost its cause. So the exit of a LIVE binding is remembered and
// queued by the pass that finds nothing left to read; one that arrives for a teardown is the confirmation it waits for.
fn node_woke(node: &mut Node, kind: u8, handle: u64, buf: &mut [u8]) {
	let generation: u64 = node.id.generation;
	match kind {
		WAIT_CLAIM => {
			// THE OTHER HALF OF THE TEARDOWN. Read once the wait has woken, which is what the claim
			// handle is waitable for - a manager on one `wait_any` loop cannot spin on a status.
			//
			if let Some(state) = settled_claim(handle) {
				node.push(BindingEvent::ClaimSettled { generation, state });
			}
		}
		WAIT_EXIT if node.binding.is_some() && node.teardown.is_none() => {
			node.exchange.exited = true;
			drain_channel(node, buf);
		}
		WAIT_EXIT => {
			node.push(BindingEvent::Exited { generation });
		}
		// A READABLE CHANNEL IS DRAINED, not read once. Several frames can be waiting - a driver
		// sends its offers and its `READY` back to back - and taking one per wait would cost a
		// syscall per frame and reorder nothing.
		_ => drain_channel(node, buf),
	}
}

// Wait for one thing to happen anywhere, and queue it on the node it belongs to.
//
// Returns false when there is nothing in flight to wait for, which is the loop's exit condition.
fn pump(nodes: &mut [Node], in_flight_from: usize, catalogue: &mut Catalogue, buf: &mut [u8]) -> bool {
	// The wait set, and which node each entry belongs to. Rebuilt every pass because what is in
	// flight changes every pass.
	let mut handles: [u64; abi::MAX_WAIT_HANDLES] = [0; abi::MAX_WAIT_HANDLES];
	let mut owner: [usize; abi::MAX_WAIT_HANDLES] = [0; abi::MAX_WAIT_HANDLES];
	// What each ready handle means - see `node_woke`.
	let mut kind: [u8; abi::MAX_WAIT_HANDLES] = [WAIT_CHANNEL; abi::MAX_WAIT_HANDLES];
	let mut set: usize = 0;
	// The earliest deadline anywhere, so the wait ends when the FIRST node runs out rather than
	// when the last one does.
	let mut soonest: u64 = 0;
	// THE WATCHDOG RUNS DURING BRING-UP TOO, over EVERY node and not only the ones this phase is
	// binding. Phase two takes seconds, and a driver bound in phase one that nothing pinged for
	// the length of it was declared wedged for being unattended rather than for being wedged -
	// which is a supervisor reporting its own inattention as a driver fault.
	let beats: u64 = tick_heartbeats(nodes, buf);
	if beats != 0 {
		soonest = beats;
	}
	soonest = tick_handshakes(nodes, soonest);
	// Earlier phases still own live drivers and pending teardowns. Consume their confirmations
	// through settlement; a Backoff landing retains its retry for the standing recovery loop.
	for at in 0..in_flight_from {
		if nodes[at].record.state != BindingState::Online && !nodes[at].in_flight() {
			continue;
		}
		let name: &[u8] = nodes[at].driver_name();
		let _ = advance(&mut nodes[at], name, catalogue);
	}
	// Draining a channel can queue READY or STOPPED before the wait. Consume that work now;
	// an admitted STOPPED has already cleared its deadline and cannot wait for another frame.
	if nodes.iter().skip(in_flight_from).any(|node| !node.queue.is_empty()) {
		return true;
	}
	// A pre-spawn rollback can already have both confirmations and no waitable handles. Its
	// Domain still belongs to Pending until advance settles it, so run that step before either
	// ending the phase or waiting on an unrelated driver.
	if nodes.iter().any(|node| node.teardown.as_ref().is_some_and(|teardown| teardown.pending.exited && teardown.pending.state.is_some())) {
		return true;
	}
	for (at, node) in nodes.iter().enumerate() {
		if !node.in_flight() || set + 2 > abi::MAX_WAIT_HANDLES {
			continue;
		}
		// A TEARDOWN'S TWO HANDLES, WHICH IS WHAT MAKES ITS CONFIRMATIONS EVENTS. The Process
		// handle is still open because the exit has not arrived, and the Claim handle is open
		// when the release answered `Releasing` rather than terminally. The node has no binding
		// at this point - it was taken out before the rollback - which is why this is checked
		// first and not inside the binding arm.
		if let Some(teardown) = &node.teardown {
			if teardown.pending.process != 0 && !teardown.pending.exited {
				handles[set] = teardown.pending.process;
				owner[set] = at;
				kind[set] = WAIT_EXIT;
				set += 1;
			}
			if teardown.pending.claim != 0 && teardown.pending.state.is_none() && set < abi::MAX_WAIT_HANDLES {
				handles[set] = teardown.pending.claim;
				owner[set] = at;
				kind[set] = WAIT_CLAIM;
				set += 1;
			}
			if soonest == 0 || teardown.deadline < soonest {
				soonest = teardown.deadline;
			}
			continue;
		}
		let Some(binding) = &node.binding else { continue };
		handles[set] = binding.channel;
		owner[set] = at;
		kind[set] = WAIT_CHANNEL;
		set += 1;
		let process: u64 = node.awaited_process();
		if process != 0 {
			handles[set] = process;
			owner[set] = at;
			kind[set] = WAIT_EXIT;
			set += 1;
		}
		let deadline: u64 = window_of(node);
		if deadline != 0 && (soonest == 0 || deadline < soonest) {
			soonest = deadline;
		}
	}
	// A CHANNEL WHOSE LAST PASS STOPPED SHORT IS LOOKED AT AGAIN BEFORE ANYTHING SLEEPS. The wait below still runs, with no
	// time to spend, so the handles that are ready have their turn too.
	if nodes.iter().any(|node| node.exchange.unfinished) {
		soonest = clock().max(1);
	}
	// A NODE PARKED ON SOMEBODY ELSE'S RELEASE IS WORK IN FLIGHT WITH NO HANDLE TO WAIT ON.
	//
	// `in_flight` is a question about HANDLES - a binding being brought up, or a teardown whose
	// confirmations have not arrived - and a node waiting for a device's claim to reach `Free`
	// has neither. So it contributed nothing to the set below, `set == 0` read as "nothing left
	// to do", and the loop returned for the last time with the node still parked: the re-read
	// `BindStart::WaitingForTheClaim` promises was never performed by anything. The wait such a
	// node needs is a DEADLINE rather than a handle, so it is one here.
	//
	// NOT A NODE WHOSE NEXT BIND IS THE STANDING LOOP'S: this pass ends without it - see `Retries::carried`.
	let parked: Option<u64> = nodes.iter().skip(in_flight_from).map(Node::retry_due_in_this_pass).filter(|due| *due != 0).min();
	if let Some(due) = parked
		&& (soonest == 0 || due < soonest)
	{
		soonest = due;
	}
	if set == 0 {
		if nodes.iter().skip(in_flight_from).any(|node| node.restart_requested && !node.retries.carried) || settle_dependencies(nodes, catalogue) > 0 {
			return true;
		}
		// Nothing to wake ON, so the deadline IS the wait. Bounded by the kernel's own latched
		// release deadline rather than by anything here: once it passes, `observe_claim` answers
		// `Terminal` and the next attempt ends the node instead of parking it again.
		let Some(due) = parked.into_iter().chain(nodes.iter().filter_map(|node| node.teardown.as_ref().map(|teardown| teardown.deadline))).min() else { return false };
		if due > clock() {
			sleep_until(soonest);
		}
		return true;
	}
	let ready: i64 = wait_any(&handles[..set], soonest);
	if ready < 0 {
		// A timer wake says nothing about any one node: the next pass looks at every channel again, and that is what a
		// deadline is judged by. An invalid wait set is another matter - it cannot supervise its bindings at all.
		if ready != abi::ERR_TIMED_OUT {
			for node in nodes.iter_mut().skip(in_flight_from).filter(|node| node.in_flight() && !node.exchange.settled) {
				if node.push(BindingEvent::TimedOut { generation: node.id.generation }) {
					node.exchange.settled = true;
				}
			}
		}
		return true;
	}
	let at: usize = ready as usize;
	if at < set {
		node_woke(&mut nodes[owner[at]], kind[at], handles[at], buf);
	}
	true
}

// One normal control-channel queue per pass. A concurrent producer can refill every consumed
// slot, so draining until Empty would let it prevent all other supervision from running.
const MAX_DRIVER_FRAMES_PER_PASS: usize = 64;

// THE DEADLINE OF WHAT THIS BINDING HAS BEEN ASKED AND HAS NOT ANSWERED, or 0 when nothing is owed.
//
// One question at a time, and the state says which: its bind while it is `Binding`, the outstanding ping while it is
// `Online`, its stop while it is `Stopping`. A question whose outcome is queued is owed nothing more.
fn window_of(node: &Node) -> u64 {
	match node.record.state {
		BindingState::Binding if !node.exchange.settled => node.ready_deadline,
		BindingState::Online if node.beat.awaiting() => node.beat.wake_at(),
		BindingState::Stopping if !node.exchange.settled => node.stop_deadline,
		_ => 0,
	}
}

// CLOSE THE WINDOW OF WHATEVER THIS BINDING WAS ASKED, if `evidence` says nothing came inside it.
//
// `evidence` IS NEVER SIMPLY THE TIME - see `driver_binding::window_closed`: it is the tick read before a poll that found
// nothing, or the stamp of the first frame nobody has judged yet. Every deadline a driver is held to on this channel is
// decided here and nowhere else, so none of them can be decided by a clock while the answer waits unread.
fn expire_window(node: &mut Node, evidence: u64) {
	match node.record.state {
		BindingState::Binding => {
			if node.binding.is_some() && !node.exchange.settled && driver_binding::handshake_expired(node.record.state, node.ready_deadline, evidence) && node.push(BindingEvent::TimedOut { generation: node.id.generation }) {
				node.exchange.settled = true;
			}
		}
		BindingState::Online => expire_heartbeat(node, evidence),
		BindingState::Stopping => expire_planned_stop(node, evidence),
		_ => {}
	}
}

// Establish an elapsed deadline before any later frame can renew it or fill the event queue.
// Only the Online binding owns this watchdog; rebind and planned stop have their own deadlines.
fn expire_heartbeat(node: &mut Node, evidence: u64) {
	if node.record.state == BindingState::Online && node.binding.is_some() && node.beat.expire(evidence) && node.push(BindingEvent::Wedged { generation: node.id.generation }) {
		node.beat.expiry_queued();
	}
}

// Read what this binding's driver has said, and settle what it was asked by WHEN IT ANSWERED.
//
// THE FRAMES FIRST AND THE DEADLINE AFTER THEM was the order this was corrected to once already, when a deadline checked
// before the read put a timeout in the queue AHEAD of an answer sitting in the channel - and the manager reported a driver
// that "never answered its bind at all" while holding the sentence it had answered with (measured on the q35 chipset's
// built-in SATA controller: two full bind windows waited out for a refusal given twice).
//
// THE ORDER WAS NOT ENOUGH, because the time an answer was given was still the time it was READ. This program is one
// thread, and between two waits it starts drivers and takes others down, each a matter of seconds on a slow machine.
// Measured after a resume on riscv64: a `READY` read 1.7 s after it was sent, three ticks past its deadline, and the
// network driver was torn down for never having answered. The kernel stamps each message as it is queued, so what is judged
// is the arrival; the clock says when to look, and what was found is what decides (`expire_window`).
//
// THE LAST PASS STOPPING SHORT IS REMEMBERED, for the loops to come back before they sleep: a cut-off pass has proved
// nothing about silence, and what is left may be the answer.
fn drain_channel(node: &mut Node, buf: &mut [u8]) {
	let finished = drain_frames(node, buf);
	node.exchange.unfinished = !finished;
}

// Queue a bounded batch of this binding's frames. Answers whether its channel was read to where it ends now; the frames a
// pass leaves behind stay readable for the next one.
fn drain_frames(node: &mut Node, buf: &mut [u8]) -> bool {
	let Some(binding) = &node.binding else { return true };
	let (channel, generation): (u64, u64) = (binding.channel, node.id.generation);
	if node.exchange.ended {
		return true;
	}
	// An expiry already established and refused by a full queue goes in front of anything this pass reads.
	expire_window(node, 0);
	for _ in 0..MAX_DRIVER_FRAMES_PER_PASS {
		// ROOM FOR WHAT ONE FRAME CAN RAISE, BEFORE IT IS TAKEN: its own event, and the expiry its stamp may prove. A
		// frame taken into a full queue is an answer lost by the only program that was waiting for it, and the wait would
		// then run to a deadline about an answer already given. Left on the channel it is there after the older events
		// are.
		if node.queue.room() < 2 {
			return false;
		}
		// THE CLOCK BEFORE THE POLL, so that finding nothing means nothing came up to this tick.
		let sampled: u64 = clock();
		let (len, handles, arrived) = match try_recv_caps_stamped(channel, buf) {
			PolledStamped::Message { len, handles, arrived } => (len, handles, arrived),
			PolledStamped::Empty => {
				// THE LAST THING A DEAD PROCESS SAID HAS BEEN READ, so its end is what comes next - once, and with no
				// verdict about a deadline beside it: a driver that is gone is not one that is slow.
				if node.exchange.exited {
					node.push(BindingEvent::Exited { generation });
					node.exchange.ended = true;
					return true;
				}
				expire_window(node, sampled);
				// THE DEADLINE CAME AFTER THAT CLOCK WAS READ, so the poll says nothing about it. Once more, with a clock
				// that can.
				if driver_binding::window_closed(window_of(node), clock()) {
					continue;
				}
				return true;
			}
			PolledStamped::Closed => {
				node.push(if node.exchange.exited { BindingEvent::Exited { generation } } else { BindingEvent::Closed { generation } });
				node.exchange.ended = true;
				return true;
			}
		};
		// THE FIRST FRAME PAST THE DEADLINE CLOSES THE WINDOW BEFORE IT IS LOOKED AT, whatever it is: everything that came
		// earlier has been read by now and none of it was the answer. Traffic is not an answer, and a driver that keeps
		// talking about something else is as silent about this as one that says nothing.
		expire_window(node, arrived);
		let refuse = |handles: &wire::Handles| {
			for &handle in handles.as_slice() {
				close(handle);
			}
		};
		let Ok(header) = driver_protocol::Header::decode(&buf[..len]) else {
			refuse(&handles);
			continue;
		};
		// A FRAME CARRYING A STALE GENERATION IS DROPPED RATHER THAN ACTED ON, and its handles
		// with it: a capability from a binding that is over is not a capability to publish.
		if header.check_handles(handles.as_slice().len()).is_err() || header.generation != generation {
			refuse(&handles);
			continue;
		}
		// WHEN THIS DRIVER LAST SAID ANYTHING, for the capture. Recorded on the way past rather
		// than reconstructed later: after the process is gone there is nobody to ask.
		node.last_opcode = header.opcode as u16;
		node.last_frame_at = arrived;
		match header.opcode {
			// A DRIVER SENDING `CONNECT` IS SENDING THE MANAGER'S OWN FRAME BACK. This is
			// manager-to-driver and nothing else; a frame arriving here under it is refused with
			// its handle closed, like every other opcode this direction does not carry.
			driver_protocol::Opcode::Connect => {
				refuse(&handles);
				continue;
			}
			driver_protocol::Opcode::Offer => {
				let Ok((kind, token, name)) = driver_protocol::decode_offer(header.payload(buf)) else {
					refuse(&handles);
					continue;
				};
				if node.offers.push(kind, token, name, handles.as_slice()[0]) {
					node.push(BindingEvent::Offered { generation });
				} else {
					// PAST THE BOUND IS A REFUSAL WITH THE HANDLE CLOSED, not an accumulation.
					refuse(&handles);
				}
			}
			driver_protocol::Opcode::Ready => {
				if driver_protocol::decode_ready(header.payload(buf)).is_ok() {
					let answers = node.record.state == BindingState::Binding && !node.exchange.settled;
					// LATE IS NOT SILENT, and the two are reported apart: this driver answered, by this much too late.
					let late = (node.record.state == BindingState::Binding && driver_binding::window_closed(node.ready_deadline, arrived)).then(|| arrived.saturating_sub(node.ready_deadline));
					if node.bind_at != 0 && (answers || late.is_some()) {
						report_bind_window(node, arrived, late);
					}
					if answers {
						// AND, AFTER A RESTART, HOW LONG THE NODE WAS WITHOUT A DRIVER: from the tick its last driver's end
						// began - the teardown, the backoff and this bind together - which is the recovery a driver item
						// records and the one figure no other line gives.
						if node.ended_at != 0 {
							let mut number = [0u8; 20];
							let digits = decimal(clock().saturating_sub(node.ended_at), &mut number);
							print(b"DeviceManager: ");
							print_driver_name(node.driver_name());
							print(b" recovered ");
							print(&number[..digits]);
							print(b" tick(s) after its last driver ended\n");
							node.ended_at = 0;
						}
						node.exchange.settled = node.push(BindingEvent::Ready { generation });
					} else if late.is_none() {
						print(b"DeviceManager: ");
						print_driver_name(node.driver_name());
						print(b" said it was ready and no bind was waiting for it; the frame is refused\n");
					}
				}
			}
			driver_protocol::Opcode::Failed => {
				// A `FAILED` WHOSE PAYLOAD IS NOT ONE IS REFUSED, not rounded to a code.
				//
				// This mapped every decode error to `InternalError` and queued an ordinary
				// `Failed`, so a malformed frame became the recorded FACT `DriverReported(
				// InternalError)` - a driver-owned vocabulary entry manufactured from input that
				// did not contain one, carrying that code's non-retryable policy with it. The
				// vocabulary is closed precisely so a driver cannot hand the manager a fact it
				// did not state. A refused frame is dropped like every other malformed one; what
				// the driver does next - a valid terminal frame, an exit, or nothing until the
				// deadline - is what the manager concludes from.
				let Ok(code) = driver_protocol::decode_failed(header.payload(buf)) else {
					refuse(&handles);
					continue;
				};
				// SAID WHERE THE FRAME IS READ, not only where it is reduced.
				//
				// A refusal that the queue or the state machine then drops left no trace anywhere,
				// and the boot log's only word for it became the bind timeout that followed - which
				// names a silence, from a driver that had answered.
				print(b"DeviceManager: ");
				print_driver_name(node.driver_name());
				print(b" answered its bind with a refusal - ");
				print(code.name());
				// THE FIRST ANSWER INSIDE THE WINDOW IS THE ANSWER. A refusal behind a `READY`, or past the deadline, is
				// said with the code it carried and changes nothing.
				if node.record.state == BindingState::Binding && !node.exchange.settled {
					node.exchange.settled = node.push(BindingEvent::Failed { generation, code });
				} else {
					print(b" (and that bind was already answered or out of time)");
				}
				print(b"\n");
			}
			driver_protocol::Opcode::Pong => {
				// Settled here rather than as an event, by the tick it ARRIVED at, so later lifecycle
				// processing cannot expire a beat that was answered.
				//
				// A MISMATCH STILL BECOMES AN EVENT, because that is the case worth reporting: a
				// duplicate, one from an earlier round, or a number nobody asked with does NOT
				// reset the watchdog, and saying so is the whole difference from `rt::heartbeat`.
				if let Ok(sequence) = driver_protocol::decode_sequence(header.payload(buf)) {
					if node.record.state == BindingState::Online && node.beat.answered(sequence, arrived, driver_protocol::heartbeat_period(node.beat.deadline())) {
					} else {
						node.push(BindingEvent::Ponged { generation, sequence });
					}
				}
			}
			driver_protocol::Opcode::Stopped => {
				// ONLY WHERE A STOP WAS ACTUALLY ASKED FOR. This queued any generation-matching
				// STOPPED, so a driver could announce a clean stop nobody requested and the
				// manager would print that it stopped cleanly and tear the binding down. A
				// planned stop is a state this manager put the node INTO; an unsolicited frame
				// claiming one is a driver describing a conversation that did not happen.
				if node.record.state == BindingState::Stopping && node.stop_intent != driver_binding::StopIntent::Fault {
					// AND ONLY AN ANSWER TO THE `STOP` THAT REACHED IT, INSIDE THE SLICE: a frame already on its way when
					// the question went certifies nothing about what the driver did with it, and neither does one behind a
					// question that was never delivered. Refused, it leaves the wait as it was - the answer may still be
					// behind it.
					if !node.exchange.settled && driver_binding::answers_in_time(node.exchange.stop_sent, node.stop_deadline, arrived) && node.push(BindingEvent::Stopped { generation }) {
						// A timely answer is settled even if its queued event is handled later.
						node.exchange.settled = true;
						node.exchange.stop_sent = None;
						node.stop_deadline = 0;
					} else {
						print(b"DeviceManager: a late or duplicate STOPPED was refused\n");
					}
				} else {
					print(b"DeviceManager: ");
					print_driver_name(node.driver_name());
					print(b" said it had stopped and nothing had asked it to; the frame is refused\n");
				}
			}
			// Manager-to-driver opcodes coming the wrong way: refused rather than ignored,
			// because a driver asking the manager whether IT is alive, or telling it to stop,
			// is a driver that has misunderstood which end of this channel it is on.
			driver_protocol::Opcode::Ping | driver_protocol::Opcode::Stop => refuse(&handles),
			driver_protocol::Opcode::Withdraw => {
				if let Ok(token) = driver_protocol::decode_withdraw(header.payload(buf)) {
					node.push(BindingEvent::Withdrawn { generation, token });
				}
			}
			driver_protocol::Opcode::Disconnect => {
				if let Ok(token) = driver_protocol::decode_disconnect(header.payload(buf)) {
					node.push(BindingEvent::Disconnected { generation, token });
				}
			}
			// THE DRIVER ASKS FOR ITS FIRMWARE NODE. Answered by `acpi_pass` when it can be - at once, or at the ACPI
			// service's "namespace loaded" report.
			driver_protocol::Opcode::NodeRequest => {
				node.node_request = generation;
			}
			// THE SUSPEND EXCHANGE'S ANSWERS, taken only where this manager asked - a driver announcing a suspend or a
			// resume nobody requested is describing a conversation that did not happen, as an unasked STOPPED is.
			driver_protocol::Opcode::Suspended => match driver_protocol::decode_suspended(header.payload(buf)) {
				Ok(answer) if node.sleep_asked == SleepAsked::Suspend => {
					node.sleep_asked = SleepAsked::None;
					node.sleep_answer = Some(SleepAnswer::Suspended(answer));
					node.push(BindingEvent::Suspended { generation, answer });
				}
				_ => {
					print(b"DeviceManager: ");
					print_driver_name(node.driver_name());
					print(b" said it had suspended and nothing had asked it to; the frame is refused\n");
				}
			},
			driver_protocol::Opcode::Resumed => match driver_protocol::decode_resumed(header.payload(buf)) {
				Ok(back) if node.sleep_asked == SleepAsked::Resume => {
					node.sleep_asked = SleepAsked::None;
					node.sleep_answer = Some(SleepAnswer::Resumed(back));
					// A binding the unwind resumes after it did not answer its suspend is still `Online`: its answer is
					// the step's to read and moves nothing.
					if node.record.state == BindingState::Suspended {
						node.push(BindingEvent::Resumed { generation, back });
					}
				}
				_ => {
					print(b"DeviceManager: ");
					print_driver_name(node.driver_name());
					print(b" said it had resumed and nothing had asked it to; the frame is refused\n");
				}
			},
			// Manager-to-driver opcodes, coming the wrong way. Refused, not ignored.
			driver_protocol::Opcode::Bind | driver_protocol::Opcode::Resource | driver_protocol::Opcode::Node | driver_protocol::Opcode::NodeAbsent | driver_protocol::Opcode::Suspend | driver_protocol::Opcode::Resume | driver_protocol::Opcode::Pressed => refuse(&handles),
		}
	}
	// THE PASS'S OWN LIMIT, reached with the channel not known to be empty.
	false
}

// THE WINDOW THIS DRIVER TOOK, printed on the ordinary path rather than only when something failed. The timer runs at
// 100 Hz on every architecture, so a tick is ten milliseconds and the first number is the one a driver item records for
// this target.
//
// TWO NUMBERS AND NOT THEIR SUM: how long the driver took, and how long its answer then waited for this program to read
// it. One figure for both charged a driver for this program's own work. `late` is by how much an answer missed the
// deadline, and an answer that met it exactly missed it by nothing and is refused all the same.
fn report_bind_window(node: &Node, arrived: u64, late: Option<u64>) {
	let (mut took, mut waited, mut missed) = ([0u8; 20], [0u8; 20], [0u8; 20]);
	let took_len = decimal(arrived.saturating_sub(node.bind_at), &mut took);
	let waited_len = decimal(clock().saturating_sub(arrived), &mut waited);
	let missed_len = decimal(late.unwrap_or(0), &mut missed);
	let refused: [&[u8]; 3] = if late.is_some() { [b", ", &missed[..missed_len], b" tick(s) past its deadline - refused"] } else { [b"", b"", b""] };
	say_line(&[
		b"bind window ",
		node.driver_name(),
		b" = ",
		&took[..took_len],
		b" tick(s) from BIND to READY, read ",
		&waited[..waited_len],
		b" tick(s) after it arrived",
		refused[0],
		refused[1],
		refused[2],
	]);
}

// One decimal number into `out`, answering how many bytes it wrote.
//
// A capture that cannot be READ is a capture nobody takes seriously, and this program has no
// formatter - every other line it prints is a fixed byte string. Twenty digits covers `u64::MAX`.
fn decimal(value: u64, out: &mut [u8; 20]) -> usize {
	if value == 0 {
		out[0] = b'0';
		return 1;
	}
	let mut digits = [0u8; 20];
	let mut at: usize = 0;
	let mut rest = value;
	while rest > 0 && at < digits.len() {
		digits[at] = b'0' + (rest % 10) as u8;
		rest /= 10;
		at += 1;
	}
	for index in 0..at {
		out[index] = digits[at - 1 - index];
	}
	at
}

// Print the capture. One line, in the order `Diagnostic` declares its fields, so the log and the
// struct cannot drift into two different stories about the same incident.
fn report_incident(driver_name: &[u8], report: &Diagnostic) {
	let mut number = [0u8; 20];
	print(b"DeviceManager: incident ");
	print_driver_name(driver_name);
	print(b" at ");
	if let Some(platform) = report.binding.platform {
		print(b"platform device ");
		let n = decimal(u64::from(platform), &mut number);
		print(&number[..n]);
	} else {
		let n = decimal(report.binding.bus as u64, &mut number);
		print(&number[..n]);
		print(b":");
		let n = decimal(report.binding.dev as u64, &mut number);
		print(&number[..n]);
		print(b".");
		let n = decimal(report.binding.func as u64, &mut number);
		print(&number[..n]);
	}
	print(b" generation ");
	let n = decimal(report.binding.generation, &mut number);
	print(&number[..n]);
	print(b", ");
	print(report.state.name());
	print(b", last opcode ");
	let n = decimal(report.last_opcode as u64, &mut number);
	print(&number[..n]);
	if report.silent_for == u64::MAX {
		print(b" (it never sent one)");
	} else {
		print(b" ");
		let n = decimal(report.silent_for, &mut number);
		print(&number[..n]);
		print(b" tick(s) ago");
	}
	print(b", attempt ");
	let n = decimal(report.attempts as u64, &mut number);
	print(&number[..n]);
	match report.domain {
		Some(stats) => {
			print(b", domain memory ");
			let n = decimal(stats.memory_used, &mut number);
			print(&number[..n]);
			print(b" peak ");
			let n = decimal(stats.memory_peak, &mut number);
			print(&number[..n]);
			print(b", handles ");
			let n = decimal(stats.handles_used, &mut number);
			print(&number[..n]);
			print(b", threads ");
			let n = decimal(stats.threads_used, &mut number);
			print(&number[..n]);
			print(b", dma ");
			let n = decimal(stats.dma_used, &mut number);
			print(&number[..n]);
		}
		// A DIFFERENT FACT FROM ZEROS. A Domain that was never made or is already gone has no
		// counters, and printing zeros would say the driver used nothing.
		None => print(b", no domain counters were readable"),
	}
	print(b"\n");
	// THE CAUSE IS LAST AND IT IS NOT A NUMBER. It is the one field a reader acts on, and a
	// discriminant would make them count variants in a source file to find out what happened.
	print(b"DeviceManager:   cause: ");
	print(cause_name(report.cause));
	print(b"\n");
}

// A name for each cause. `driver-reported` carries the driver's own code, which is the half that
// explains anything - "the driver said it failed" without saying what it said explains nothing.
fn cause_name(cause: FailureCause) -> &'static [u8] {
	match cause {
		FailureCause::DriverMissing => b"the registry names a driver this image does not contain",
		FailureCause::ProtocolMismatch => b"its note declares a protocol version this build does not implement",
		FailureCause::ClaimRefused => b"somebody else holds the device",
		FailureCause::IommuRequired => b"its DMA policy demands translation on a machine that is not enforcing it",
		FailureCause::ResourceExhausted => b"a quota or an allocation refused",
		FailureCause::SpawnFailed => b"the process could not be started",
		FailureCause::HandshakeTimeout => b"it never answered its bind at all",
		FailureCause::Hung => b"it came up and then stopped answering its control path",
		FailureCause::DriverExited => b"it exited without saying anything",
		FailureCause::Stopped => b"it was asked to stop and it did",
		FailureCause::ConnectionRefused => b"a connection its firmware names cannot be granted",
		FailureCause::DriverReported(code) => code.name(),
		FailureCause::TeardownUnconfirmed => b"the release did not confirm, so the device may still be live",
	}
}

// Take the bounded capture. See `Diagnostic` for why the list is fixed.
fn capture(node: &Node, cause: FailureCause) -> Diagnostic {
	let now: u64 = clock();
	Diagnostic {
		binding: node.id,
		state: node.record.state,
		cause,
		last_opcode: node.last_opcode,
		// NEVER SPOKE IS NOT "A LONG TIME AGO". A binding whose driver sent nothing at all is a
		// different failure from one that went quiet, and collapsing them would lose the
		// difference between a driver that never started and one that stopped.
		silent_for: if node.last_frame_at == 0 { u64::MAX } else { now.saturating_sub(node.last_frame_at) },
		attempts: node.record.attempts,
		domain: node.binding.as_ref().filter(|binding| binding.domain != 0).and_then(|binding| domain_stats(binding.domain)),
	}
}

// WHETHER EVERY KIND THIS ENTRY DECLARED IS PUBLISHED.
//
// EVERY, not the first - starting a bind on the first published requirement is a bind that fails on
// the second, which spends an attempt and reports a driver failure for a condition that was never
// the driver's.
fn requirements_met(entry: &'static Entry, catalogue: &Catalogue) -> bool {
	entry.requires.iter().all(|&kind| catalogue.count_of(kind) > 0)
}

// ---------------------------------------------------------------------------------------------- child bindings
//
// A DEVICE ON ANOTHER DRIVER'S BUS - a HID-over-I2C touchpad on a virtio-i2c controller, its interrupt a line of a
// virtio-gpio controller - is a platform row of its own whose CONNECTIONS its firmware names: each an address or a line
// on a controller's row. Each connection is a REQUIREMENT of the node beside its entry's `requires`, and it names the
// controller's FUNCTION, so a controller rebound under a new generation satisfies it again. The wait and the
// dependency-lost stop are `requires`'s own; at bind each connection is minted SCOPED on the controller's live
// publication and handed over as a `Connection` resource, in the row's order, and the child's binding ending closes
// them, which gives the address and the line back.

// ONE CONNECTION'S REQUIREMENT: the controller function it is on, and the provider kind that serves it.
#[derive(Clone, Copy)]
struct Need {
	controller: BindingId,
	kind: u16,
}

// The requirements a platform row's connections make. A connection joined to no controller, or of a kind nothing
// serves, makes none: its bind refuses it by name (`child_connection`).
fn needs_of(info: &DeviceInfo) -> Vec<Need> {
	let mut out: Vec<Need> = Vec::new();
	if info.platform.kind != ROW_KIND_PLATFORM {
		return out;
	}
	for connection in info.platform.connections() {
		let kind = match connection.kind {
			abi::CONNECTION_I2C => driver_protocol::provider::I2C_BUS,
			abi::CONNECTION_GPIO_LINE => driver_protocol::provider::GPIO_LINES,
			_ => continue,
		};
		if let Some(controller) = controller_function(connection.controller) {
			out.push(Need { controller, kind });
		}
	}
	out
}

// THE BINDING IDENTITY OF ROW `index` AS A CONTROLLER - its PCI function, or its platform number.
fn controller_function(index: u32) -> Option<BindingId> {
	if index == u32::MAX {
		return None;
	}
	let mut info: DeviceInfo = DeviceInfo::default();
	if !device_info(index as u64, &mut info) {
		return None;
	}
	Some(if info.platform.kind == ROW_KIND_PLATFORM { BindingId::platform(index, 0) } else { BindingId::new(info.bus, info.dev, info.func, 0) })
}

fn needs_met(node: &Node, catalogue: &Catalogue) -> bool {
	node.needs.iter().all(|need| catalogue.serving(need.controller, need.kind).is_some())
}

// Every live controller `child`'s connections are on - nothing, and no allocation, for a node with none.
fn publishers_for(nodes: &[Node], child: &Node) -> Vec<Publisher> {
	if child.needs.is_empty() {
		return Vec::new();
	}
	nodes.iter().filter(|node| child.needs.iter().any(|need| node.id.same_function(need.controller))).filter_map(Publisher::of).collect()
}

// ONE CONNECTION OF A CHILD'S ROW, minted scoped on its controller's live publication - or the cause and the words it
// is refused with.
fn child_connection(catalogue: &mut Catalogue, publishers: &[Publisher], info: &DeviceInfo, connection: &abi::Connection) -> Result<u64, (FailureCause, &'static [u8])> {
	let scope = driver_protocol::connection_scope(info.platform.source, connection).map_err(|why| (FailureCause::ConnectionRefused, why.as_bytes()))?;
	let kind = match scope {
		driver_protocol::Scope::I2cAddress(_) => driver_protocol::provider::I2C_BUS,
		driver_protocol::Scope::GpioLine { .. } => driver_protocol::provider::GPIO_LINES,
		driver_protocol::Scope::Whole => return Err((FailureCause::ConnectionRefused, b"a connection with no scope" as &[u8])),
	};
	let controller = controller_function(connection.controller).ok_or((FailureCause::ConnectionRefused, b"a connection joined to no controller" as &[u8]))?;
	// A LINE THE ACPI SERVICE HOLDS FOR `_AEI` IS NOT A CHILD'S: the firmware answers that line's events itself.
	if let driver_protocol::Scope::GpioLine { line, .. } = scope
		&& firmware_node(connection.controller as u64).is_some_and(|node| node.aei().iter().any(|value| value & 0xFFFF == line))
	{
		return Err((FailureCause::ConnectionRefused, b"a line the ACPI service holds for the firmware's own _AEI events" as &[u8]));
	}
	let slot = catalogue.serving(controller, kind).ok_or((FailureCause::ResourceExhausted, b"a connection whose controller publishes nothing to mint it on" as &[u8]))?;
	let publisher = publishers.iter().find(|publisher| publisher.id.same_function(controller)).ok_or((FailureCause::ResourceExhausted, b"a connection whose controller has no live binding" as &[u8]))?;
	match mint_on(catalogue, publisher, slot, scope) {
		0 => Err((FailureCause::ResourceExhausted, b"a connection its controller would not take" as &[u8])),
		handle => Ok(handle),
	}
}

// Start this node's current candidate, or park it waiting for what it declared.
//
// THE QUESTION IS ASKED AT EVERY ATTEMPT AND NOT ONLY THE FIRST. Reacting to a withdrawal EVENT
// while a node sits in `Backoff` is not enough: a node can arrive in `Backoff` from `Stopping` after
// a crash, and if the requirement went away DURING that teardown the event is spent - so the expiry
// would proceed into a bind gated on a condition that no longer holds. One rule, asked every time,
// instead of an edge per way of getting there.
fn gate_on_requirements(node: &mut Node, entry: &'static Entry, catalogue: &Catalogue) -> bool {
	let declared = requirements_met(entry, catalogue);
	if declared && needs_met(node, catalogue) {
		return true;
	}
	if node.record.move_to(BindingState::DependencyPending, None) {
		let why: &[u8] = if declared { b" is waiting for the controllers its firmware connections are on" } else { b" is waiting for a provider it declares in `requires`" };
		say_line(&[&driver_text(entry.name), why]);
	}
	false
}

// SPEND THE CANDIDATE THAT ENDED, which is not always the one the cursor is on.
//
// Both `Step::NextCandidate` handlers used to do `candidate += 1` directly, and that is only right
// while the cursor still describes what ran. It does not after a `select`: that verb moves the cursor
// to the entry the NEXT bind must start from, and an operator may ask for it while a DIFFERENT entry
// is online. When that online entry then failed, the advance stepped past the selection and started
// the entry after it - so the one verb whose whole contract is "this applies at the next bind" was
// skipped by the next bind.
//
// The entry that ended is `Node::spent`, latched when the binding was taken out of the node; the
// cursor is the answer only when nothing was running, which is the pre-claim failures
// `start_candidate` advances for itself.
fn spend_candidate(node: &mut Node) {
	let ran: usize = node.spent.take().unwrap_or(node.candidate);
	// AN UNSTARTED SELECTION IS NEVER SPENT BY SOMETHING ELSE ENDING (fixed 2026-09-02).
	//
	// This compared the cursor with the entry that ran and kept it only when it was numerically
	// LATER, on the reasoning that a cursor past what ran must have been moved on purpose. That is
	// true of a later selection and false of every other one: an operator selecting the FIRST
	// candidate, or the one that is running, leaves a cursor at or before `ran`, which looked
	// exactly like a cursor that had not advanced yet - so `select` worked only when it happened to
	// name a higher index, which is not a contract anybody can use.
	//
	// A flag says what a comparison cannot. `PolicyVerb::Select` sets it, `begin_bind` clears it
	// when an attempt actually starts from that entry, and while it is set the cursor is left where
	// the operator put it. That is exactly "applies at the NEXT bind": one bind starts there and the
	// selection is spent, so a selected candidate that then fails advances like any other and cannot
	// hold the node in a loop on one entry.
	// THE RULE IS THE LIBRARY'S (2026-09-03) - see `driver_binding::cursor_after_an_attempt`. It is
	// the composition the definition of done asks to be under test: `select` moves the cursor and
	// sets the flag, this is what makes the move SURVIVE the end of whatever was running, and
	// `begin_bind` clearing the flag is what spends it. All three lived in a binary no host test can
	// run, and both of the corrections recorded above were found by reading rather than by a failure.
	node.candidate = driver_binding::cursor_after_an_attempt(ran, node.candidate, node.selection_pending);
	// AND THE COUNT IS NOT RESET HERE, WHICH IS THE HALF THAT MADE IT PER CANDIDATE (corrected
	// 2026-09-04). It is the NODE's, and so is the chain's deadline; zeroing it on every cursor advance
	// handed each fallback candidate three more attempts and a fresh window with them, which is the
	// boot-time multiplication both bounds exist to prevent. A candidate that could not RUN spends
	// nothing, so a fallback list still works for the failures it is for.
}

// HOW LONG A PLANNED STOP THIS MANAGER ASKED FOR HAS TO BE ANSWERED IN.
//
// The same slice the shutdown path already uses, so a driver's stop is bounded by one number
// wherever the stop came from: the node's own teardown reserve, floored at the protocol's longest
// heartbeat deadline so a node whose incident carries no reserve is still bounded by something.
fn planned_stop_deadline(node: &Node) -> u64 {
	clock().saturating_add(node.incident.teardown_reserve.max(driver_protocol::MAX_HEARTBEAT_DEADLINE as u64))
}

// A PLANNED STOP THAT RAN OUT OF ITS SLICE IS FORCED, AND SAYS SO (added 2026-09-04). M3: the deadline that expires forces
// the revocation and never claims the work was flushed. `Wedged` is the event the heartbeat watchdog raises too, so a
// forced stop takes the one teardown route rather than inventing a second.
//
// Every stop comes here through `expire_window`, whoever asked for it and whichever loop is waiting - with evidence of
// silence rather than a clock, and before a late acknowledgement can be read as a timely one.
fn expire_planned_stop(node: &mut Node, evidence: u64) {
	if node.exchange.settled || !driver_binding::window_closed(node.stop_deadline, evidence) {
		return;
	}
	if node.record.state == BindingState::Stopping && node.binding.is_some() {
		if !node.push(BindingEvent::Wedged { generation: node.id.generation }) {
			return;
		}
		node.exchange.settled = true;
		node.exchange.stop_sent = None;
		print(b"DeviceManager: ");
		print_driver_name(node.driver_name());
		print(b" did not answer the stop inside its slice; the teardown is FORCED and nothing here says its work was flushed\n");
	}
	node.stop_deadline = 0;
}

// OPEN THE TRANSACTION AND SEND `BIND`, AND DO NOT WAIT FOR THE ANSWER.
//
// Everything this attempt takes is recorded in the transaction as it is taken, so there is no path
// out that leaves a claim, a process, a handle or a provider behind. What is different from the
// blocking bring-up this replaces is only where it ENDS: with the frames sent and the node in
// flight, for the central wait to hear about.
//
// Returns false when the attempt could not be opened at all, having already put the node wherever
// the table says a bind that failed this early belongs.
#[allow(clippy::too_many_arguments)]
// WHAT STARTING A BIND ANSWERED, and why one bit could not say it (2026-09-01).
//
// `begin_bind` returned a bool, and every caller read `false` as "this candidate is spent". One of
// its `false` paths does not mean that at all: a device whose claim is still `Releasing` is one
// somebody else is giving back, and the node is parked in `Backoff` with `retry_at` set so the
// standing loop looks again. Read as a failure, that path consumed a candidate per pass until the
// cursor ran off the end of the list - after which the retry starts nothing, because there is
// nothing left to start - and on the boot path it dropped the node entirely rather than keeping it.
// A transient state became a permanent one by way of a return type that could not express it.
//
// The bind's own comment already said this was fixed. What had been fixed was the STATE TRANSITION
// inside `begin_bind`; the callers still could not tell the two `false`s apart, so the defect stayed.
enum BindStart {
	// A claim was taken and a child started. The central wait owns it from here.
	Opened,
	// Nothing was started and this candidate IS spent - the claim was refused, the spawn failed.
	CandidateFailed,
	// Nothing was started and this candidate is NOT spent. The device's claim is still being
	// released by whoever held it; the node waits in `Backoff` and the standing loop re-reads the
	// claim when `retry_at` comes due. Bounded by the kernel's own latched release deadline, after
	// which `observe_claim` answers `Terminal` instead and this stops being reachable.
	WaitingForTheClaim,
	// Nothing was started and this candidate is NOT spent: its chain has no time left for a bind. The
	// node waits for one the standing loop opens - see `restarts`.
	OutOfTime,
}

// AND ONE THAT TOOK THE DEVICE AND CAME TO NOTHING IS A FAILURE OF THE RUN, counted here once for every way out of it: a
// claim is what moves the node's generation, and a bind refused before that has run nothing.
#[allow(clippy::too_many_arguments)]
fn begin_bind(node: &mut Node, info: &DeviceInfo, elf: &[u8], driver_name: &[u8], key_producer: u64, power: u64, console_input: u64, device_privilege: u64, children: Option<(&mut Catalogue, &[Publisher])>) -> BindStart {
	let generation: u64 = node.id.generation;
	let started = open_bind(node, info, elf, driver_name, key_producer, power, console_input, device_privilege, children);
	if node.id.generation != generation && node.binding.is_none() {
		node.ended(true, clock());
	}
	started
}

#[allow(clippy::too_many_arguments)]
fn open_bind(node: &mut Node, info: &DeviceInfo, elf: &[u8], driver_name: &[u8], key_producer: u64, power: u64, console_input: u64, device_privilege: u64, children: Option<(&mut Catalogue, &[Publisher])>) -> BindStart {
	// A STORED DISABLE IS CONSULTED BEFORE EVERY BIND, not applied once when it was read.
	//
	// The record is a desire that outlives any one binding, so the question "may this device be
	// bound" has to be asked HERE, where a bind starts, rather than answered once against whatever
	// state the node happened to be in when what is stored was read. A driver whose device is
	// disabled while it runs would otherwise bind again on its next crash, against a record that was
	// still on disk.
	if node.disabled_by_policy {
		node.record.move_to(BindingState::Disabled, None);
		print(b"DeviceManager: ");
		print_driver_name(driver_name);
		print(b" is disabled in stored policy; this bind does not start\n");
		return BindStart::CandidateFailed;
	}
	// One absolute window survives every candidate, including missing artifacts and
	// failed attempts. Expiry does not mean no incident exists. A successful binding,
	// an operator request, or the next online failure establishes the next incident.
	if !node.incident.opened {
		node.open_chain(driver_binding::Chain::BringUp);
	}
	// THE TEARDOWN SLICE THIS ATTEMPT'S ROLLBACK GETS, computed once from the window rather than
	// at each failure point - so every exit from this function gives its rollback the same
	// budget, which is what "reserved" means.
	let teardown_deadline: u64 = node.incident.teardown_deadline();
	// WHAT THIS ARTIFACT SAYS IT SPEAKS, BEFORE THE DEVICE IS GIVEN TO IT.
	//
	// The note exists for exactly this moment - its own definition says so: "refusing a driver
	// AFTER the claim would mean taking a device back from something that should never have held
	// it." Nothing read it. `driver_protocol::declared_version` answers for the RUNNING binary
	// and `common::handshake` calls it once the process is already spawned and the device already
	// claimed, so an artifact declaring a version this build does not implement was claimed,
	// started, and only then failed on the frame exchange.
	//
	// NO NOTE IS NOT A MISMATCH. An artifact without one is not an artifact this build produced,
	// and that is a packaging fault rather than a version disagreement - but it is equally not
	// something to hand a device to, and `protocol-mismatch` is the cause for both. It is the
	// variant M0161 defined for this and the reason it had no producer.
	// THE ONE PREDICATE, in the crate that owns the note - see `speaks_this_version`. A caller
	// comparing the number itself has to remember that a missing note and a stale one lead to
	// the same refusal, and remembering is what a shared predicate is for.
	match driver_protocol::speaks_this_version(elf) {
		true => {}
		false => {
			print(b"DeviceManager: ");
			print_driver_name(driver_name);
			print(b" does not declare this build's driver protocol; refusing before the claim\n");
			// The refusal happens BEFORE the node enters `Binding` - that is the whole point of
			// reading the note here - so this is a pre-attempt terminal failure, and it is
			// recorded from wherever the attempt started: a fallback candidate reached after one
			// has already failed would otherwise attempt the forbidden `Failed -> Failed`, log
			// the refusal and keep the earlier cause (corrected 2026-09-03).
			if !node.record.record_failure(FailureCause::ProtocolMismatch) {
				print(b"DeviceManager: a candidate refused for its protocol note could not be recorded as failed\n");
			}
			return BindStart::CandidateFailed;
		}
	}
	// WHETHER THIS NODE STILL HAS AN ATTEMPT, computed once and handed to every failure exit below.
	// A failure here is a failure BEFORE the binding is installed, and `SpawnFailed` and a
	// `DriverExited` while sending the initial frames are both classified retryable by the crate -
	// so ending the node permanently on the first transient shortage was the table's
	// `Stopping -> Backoff` edge being unreachable from the one place that needed it.
	let further: Further = node.further(node.failures(clock()).saturating_add(1), clock());
	// The backoff this attempt was waiting out is spent; nothing should wake for it again - and
	// this attempt IS the re-read a parked node was waiting to make, so the park is over
	// whatever this attempt turns out to be. The arm below sets it again if the claim is still
	// being released.
	node.retry_at = 0;
	node.waiting_for_claim = false;
	// AND AN OPERATOR'S SELECTION IS SPENT BY THE BIND IT ASKED FOR. From here the entry this
	// attempt is on is an ordinary candidate: if it fails, the cursor advances like any other.
	node.selection_pending = false;
	// AND SO IS THE INTENT OF THE STOP THAT CAME BEFORE IT (2026-09-03).
	//
	// `stop_intent` says why the CURRENT stop was asked for, and a bind starting is the proof
	// that no stop is outstanding: the previous one ran, its teardown landed, and this node has
	// been asked to come back. Only the operator's `enable` ever put it back to `Fault`, so
	// every OTHER way out of a planned stop carried the intent into the next binding's whole
	// life - and `advance` reads `stop_intent != Fault` as "planned", which is never retried.
	//
	// The reachable case is a dependency: losing a requirement stores `DependencyLost`, the
	// requirement returns, `settle_dependencies` asks for a bind and `READY` ends the incident
	// window - and then a genuine crash an hour later was judged a PLANNED
	// stop. It skipped the retry decision, landed at `DependencyPending` whatever the attempts
	// said, and the standing loop - finding the requirement present - started it again with the
	// budget reset. A crash loop with no backoff and no ceiling, which is the one outcome M0162
	// exists to bound.
	//
	// Here rather than at `READY`, because a handshake that FAILS has to be judged as a fault
	// too: a bind that got as far as `Binding` and then reported `FAILED` belongs in `Backoff`,
	// not in the state the previous stop's intent names.
	node.stop_intent = driver_binding::StopIntent::Fault;
	let mut txn = Attempt::new();
	if !node.record.move_to(BindingState::Binding, None) {
		print(b"DeviceManager: refusing an illegal transition into binding for ");
		print_driver_name(driver_name);
		print(b"\n");
		return BindStart::CandidateFailed;
	}
	// WHAT THIS DEVICE IS DOING, READ BEFORE IT IS ASSUMED FREE.
	//
	// A NEW MANAGER CAN LEGITIMATELY ARRIVE AT A DEVICE THAT IS `Releasing`. `Domain::kill` marks
	// the subtree and `Process::terminate` closes each handle table synchronously, so the claim
	// handle's last close - and with it the forced teardown - starts promptly; what is
	// asynchronous is the rest, and the teardown still has to confirm the device is quiet.
	//
	// Treating that as a refusal would be a permanent `Failed` for a state that was about to
	// clear on its own, because `claim-refused` is classified as NOT retryable: a transient
	// condition promoted to a terminal one by two correct rules meeting.
	//
	// AND A BIND IS ATTEMPTED ONLY ON AN OBSERVED `Free`, never on a deadline having merely
	// passed. "Waits and then binds" is not one of the branches.
	match observe_claim(node, device_privilege, driver_name) {
		ClaimReadiness::Bindable => {}
		ClaimReadiness::WaitAndSeeAgain => {
			// COME BACK TO IT, rather than losing it.
			//
			// This returned `false`, and both callers read that as "this candidate failed": the
			// non-boot path moved to the next candidate while the record was still `Binding` - so
			// no later candidate could enter `Binding` either - and the boot path dropped the
			// device entirely. A `Releasing` claim is a device somebody else is still giving
			// back, which is a WAIT and not a failure, and the kernel has already latched the
			// deadline, so the only thing missing was something to make this manager look again.
			// `Backoff` is the state for an attempt that has not started, and `retry_at` is what
			// the standing loop's wait is bounded by.
			node.record.move_to(BindingState::Backoff, None);
			node.retry_at = clock().saturating_add(CLAIM_RECHECK_TICKS);
			// AND THE NODE IS MARKED AS PARKED ON THAT RELEASE, which is the half that was
			// missing (2026-09-01). `retry_at` alone said WHEN to look again and nothing said
			// that anything should: the node has no binding and no teardown, so `Node::in_flight`
			// excludes it, `pump` found an empty wait set and answered "nothing in flight", and
			// the bring-up loop returned with the re-read never performed. On a bootstrap
			// device that is a manager reporting itself online with a zero system-block handle.
			// See `Node::waiting_for_claim`.
			node.waiting_for_claim = true;
			return BindStart::WaitingForTheClaim;
		}
		ClaimReadiness::Terminal(cause) => return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, cause, driver_name, further)),
	}
	let Some(admitted) = node.admit_bind_attempt(clock()) else {
		// THE TIME ENDS A CHAIN AND THE COUNT ENDS THE DEVICE, as `start_candidate` tells them apart before it.
		if node.allowance(clock()).is_some() {
			node.record.move_to(BindingState::Backoff, None);
			node.carry_over();
			return BindStart::OutOfTime;
		}
		node.record.record_failure(FailureCause::HandshakeTimeout);
		return BindStart::CandidateFailed;
	};
	// THE ENTRY THIS ATTEMPT IS ON, NAMED TO THE KERNEL. A fallback candidate carries its own name
	// and therefore its own DMA policy, rather than inheriting the first matching row's; the
	// kernel checks that the name is one the image declares for this device and refuses a stale
	// or mismatched identity by name.
	let grant: ClaimGrant = match device_claim(node.index, device_privilege, driver_name) {
		Ok(grant) => grant,
		Err(errno) => {
			node.refund_unclaimed_attempt(admitted);
			// ATTACH can quarantine the device before the syscall publishes any handles.
			// Its resulting state outranks the errno, which also represents ordinary refusal
			// or generation retirement. An empty local ledger cannot establish kernel Free.
			let cause = match device_claim_snapshot(node.index, device_privilege) {
				Some(snapshot) if snapshot.state == CLAIM_STATE_QUARANTINED => {
					observe_claim_snapshot(node, &snapshot, driver_name);
					FailureCause::TeardownUnconfirmed
				}
				_ if errno == abi::ERR_ACCESS_DENIED => FailureCause::IommuRequired,
				_ => FailureCause::ClaimRefused,
			};
			return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, cause, driver_name, further));
		}
	};
	node.claim_admitted();
	// WHAT FOLLOWS IF THIS ONE FAILS IS ASKED AGAIN, with what it was admitted on used up.
	let further: Further = node.further(node.failures(clock()).saturating_add(1), clock());
	txn.held = driver_binding::Holdings::claimed(grant.claim, driver_protocol::ResourceKind::Device as u16, grant.memory);
	txn.key = grant.key;
	node.record.generation = grant.key.generation;
	// THE SAME FUNCTION, ONE BINDING LATER. The BDF is what survives a rebind and the
	// generation is what makes the last binding's messages refusable.
	node.id = node.id.rebound(grant.key.generation);
	let (dm_side, driver_side): (u64, u64) = match channel() {
		Some(pair) => pair,
		None => return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further)),
	};
	txn.held.channel = dm_side;
	// HELD BY THE TRANSACTION until the spawn consumes it - see `Attempt::driver_side`.
	txn.held.driver_side = driver_side;
	// THE PROCESS HANDLE IS KEPT. It used to be dropped the moment `spawn` returned, so
	// nothing could end the process a failed bind had started - which is what made "leaves
	// nothing behind" untrue in the one case it is written for. It is also the handle the
	// central wait watches, which is what makes an exit an event rather than a read failing.
	// ONE CHILD DOMAIN PER BINDING, and this is the change M5 is actually about: every driver
	// used to be launched with `spawn`, which is `spawn_in(.., 0)`, and domain 0 means the
	// SPAWNER'S OWN Domain. So every driver in the system was charged to DeviceManager, and a
	// driver that exhausted memory exhausted the manager's budget rather than its own.
	//
	// NOT RESOURCE-BOUNDED HERE. Limits are ResourceManager's subject; a number invented at this
	// line would be a policy nobody declared. What the Domain buys without one is ATTRIBUTION -
	// memory, handles, threads, IPC, DMA and stack, per binding, which `DomainStats` already
	// reports - and a subtree that can be killed as a unit.
	let domain: i64 = domain_create(u64::MAX, u64::MAX, u64::MAX);
	if domain < 0 {
		return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
	}
	txn.held.domain = domain as u64;
	let process: i64 = spawn_in(elf, driver_side, domain as u64);
	if process < 0 {
		// The spawn did NOT take the bootstrap handle - `spawn_prepared_in` says so - so it is
		// still the transaction's and the rollback closes it.
		return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::SpawnFailed, driver_name, further));
	}
	// Taken by the spawn: no longer this transaction's to close.
	txn.held.driver_side = 0;
	txn.held.process = process as u64;
	#[cfg(feature = "development")]
	faults::bound(driver_name, node.index, process as u64);
	// ASSEMBLE THE RESOURCE LIST BEFORE ANNOUNCING ITS LENGTH.
	//
	// `BIND` states how many `RESOURCE` frames follow, and that number is this service's own
	// count of the list it is ABOUT TO SEND - not a number read out of the registry entry,
	// which has no resource list to read one from. A promise about what is already in hand
	// is the only kind that can be kept, and the driver's receive loop is bounded by it:
	// state one too many and the driver waits forever for a frame that is not coming.
	//
	// The interrupt-driven drivers (virtio-input, virtio-net, virtio-snd, xhci, virtio-gpu,
	// dev-channel, virtio-console, virtio-scsi, virtio-gpio) each take their own per-device MSI-X vector, edge-triggered
	// with no INTx sharing. The gpu routes only its CONFIG vector to it and keeps its control
	// queue polled; the dev channel is idle almost always and must block on its interrupt rather
	// than poll, because a spinning driver starves the cooperative scheduler for the guest's
	// whole life - and the console driver joined that list when its multiport ports became byte
	// streams served to consumers, which is the same idle-then-burst shape on the same hardware.
	// virtio-scsi joined it for its EVENT queue: a unit arriving or leaving is announced there and
	// nowhere else, so without a vector the only way to notice is a thread polling for the guest's
	// whole life over a disk that may never be plugged. virtio-gpio joined it for ITS event queue, on
	// which a line that may never fire is reported.
	// The remaining polling drivers get none, so their device IRQs stay silent.
	// RECORDED ON THE TRANSACTION AS THEY ARE TAKEN. The list used to be a local array, so a
	// failure while acquiring a later entry - or while sending - reached `give_up` with the
	// earlier ones held and nothing able to close them.
	let use_msix: bool = driver_name == b"virtio_input" || driver_name == b"virtio_net" || driver_name == b"virtio_snd" || driver_name == b"xhci" || driver_name == b"virtio_gpu" || driver_name == b"dev_channel" || driver_name == b"virtio_console" || driver_name == b"virtio_scsi" || driver_name == b"virtio_gpio";
	// WHICH RESOURCE REFUSED, SAID WHERE IT REFUSED.
	//
	// Every arm below ends as `resource-exhausted`, which the manager then prints for all of them -
	// so a controller that lost an interrupt vector, one that could not be given a key sink and one
	// the power service would not mint a connection for are one line of output with three meanings.
	// On a machine where the xHCI controller did not bind, that word was the entire diagnosis and it
	// named none of the four things it could have been.
	let refused = |what: &[u8]| {
		print(b"DeviceManager: ");
		print(driver_name);
		print(b" could not be given ");
		print(what);
		print(b"\n");
	};
	if use_msix {
		let irq: i64 = device_msix_acquire(grant.claim);
		if irq < 0 {
			refused(b"an interrupt vector");
			return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
		}
		txn.holds(driver_protocol::ResourceKind::Irq as u16, irq as u64);
	}
	// THE EARLIER USB CONTROLLERS HAVE NO MSI, so their interrupt is the function's INTx: line 0 of its row, bound by
	// the kernel as a level line it shares with whatever else the firmware routed to the same IRQ.
	let usb_legacy: bool = driver_name == b"ehci" || driver_name == b"ohci" || driver_name == b"uhci";
	if usb_legacy && info.platform.kind != ROW_KIND_PLATFORM {
		let line: i64 = device_resource_acquire(grant.claim, abi::RESOURCE_KIND_LINE, 0);
		if line < 0 {
			refused(b"its INTx line - the kernel would not bind the function's interrupt");
			return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
		}
		txn.holds(driver_protocol::ResourceKind::Line as u16, line as u64);
	}
	if driver_name == b"virtio_input" || driver_name == b"xhci" || usb_legacy {
		let sink: i64 = duplicate(key_producer, RIGHT_SEND | RIGHT_TRANSFER);
		if sink < 0 {
			refused(b"a key sink - the raw-key channel could not be duplicated");
			return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
		}
		txn.holds(driver_protocol::ResourceKind::Keys as u16, sink as u64);
		// AND THE TRUSTED SINK, to these alone: the physical keyboard drivers this system binds - virtio-input and the
		// four USB host controllers. A catalogue provider, the Bluetooth stack, console injection and a client's key
		// stream have no producer for it, which is what makes a key on it a key a person pressed on this keyboard.
		let trusted_producer: u64 = TRUSTED_KEY_PRODUCER.load(core::sync::atomic::Ordering::Relaxed);
		if trusted_producer != 0 {
			let trusted: i64 = duplicate(trusted_producer, RIGHT_SEND | RIGHT_TRANSFER);
			if trusted < 0 {
				refused(b"a trusted key sink - the trusted key channel could not be duplicated");
				return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
			}
			txn.holds(driver_protocol::ResourceKind::TrustedKeys as u16, trusted as u64);
		}
		// A CONNECTION OF ITS OWN, not a copy of an authority. These two used to be handed a
		// duplicate of the root-Domain handle - which can kill every process on the machine -
		// so that the Power key would work. What they get now can ask for a reboot and
		// nothing else, on a channel nobody else answers on.
		let Some(connection) = service_connect(power) else {
			refused(b"a power connection - the power service minted none");
			return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
		};
		txn.holds(driver_protocol::ResourceKind::SysPower as u16, connection);
		// The capability that lets those keystrokes reach the console at all. A duplicate
		// per driver, for the same reason as the power connection.
		if console_input != 0 {
			let feed: i64 = duplicate(console_input, RIGHT_TRANSFER);
			if feed < 0 {
				refused(b"a console feed - the console input channel could not be duplicated");
				return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
			}
			txn.holds(driver_protocol::ResourceKind::Console as u16, feed as u64);
		}
	}
	// THE CONTROL-METHOD BUTTONS carry out a press as the fixed ones do: the power button through a `system-power`
	// connection of its own, as the keyboards do, and the sleep button through a `system-sleep` one - minted ahead by
	// ServiceManager while any is left, from the door it handed this program after (`button_sleep_connection`). A boot
	// that granted neither leaves the button saying so when pressed.
	if driver_name == b"acpi_button" {
		let Some(connection) = service_connect(power) else {
			refused(b"a power connection - the power service minted none");
			return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
		};
		txn.holds(driver_protocol::ResourceKind::SysPower as u16, connection);
		let granted = SLEEP_DOOR.load(core::sync::atomic::Ordering::Relaxed) != 0 || SLEEP_POOL.load(core::sync::atomic::Ordering::Relaxed) != 0;
		if granted {
			let Some(connection) = button_sleep_connection() else {
				refused(b"a sleep connection - ServiceManager minted none");
				return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
			};
			txn.holds(driver_protocol::ResourceKind::SysSleep as u16, connection);
		}
	}
	// A THERMAL ZONE'S BINDING arms the kernel's forced power-off past `_CRT` when the thermal policy is not there to: a
	// `system-power` connection of its own, as the buttons have - to a zone's binding alone, never to a battery's or an
	// adapter's of the same program.
	if driver_name == b"acpi_power" && info.platform.match_ids().iter().any(|id| id.text() == b"THERMALZONE") {
		let Some(connection) = service_connect(power) else {
			refused(b"a power connection - the power service minted none");
			return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
		};
		txn.holds(driver_protocol::ResourceKind::SysPower as u16, connection);
	}
	// THE TIME AND ALARM DEVICE'S DRIVER hands the kernel the wall clock under the clock source's privilege - a
	// duplicate of the one this program holds, to that driver alone.
	if driver_name == b"acpi_tad" {
		let kept: u64 = CLOCK_SOURCE.load(core::sync::atomic::Ordering::Relaxed);
		if kept != 0 {
			let copy: i64 = duplicate(kept, RIGHT_TRANSFER);
			if copy < 0 {
				refused(b"the clock source's privilege - it could not be duplicated");
				return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
			}
			txn.holds(driver_protocol::ResourceKind::ClockSource as u16, copy as u64);
		}
	}
	// EVERY PORT RANGE THE ROW CARRIES, one resource each, in the row's order - no per-driver list decides
	// it, exactly as the register window is passed. A range the kernel will not mint ends the attempt: a
	// driver handed part of its device fails later, and less clearly.
	for which in 0..info.port_count as u64 {
		let range: i64 = device_resource_acquire(grant.claim, abi::RESOURCE_KIND_PORT_RANGE, which);
		if range < 0 {
			refused(b"a port range - the kernel would not mint one the row carries");
			return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
		}
		txn.holds(driver_protocol::ResourceKind::PortRange as u16, range as u64);
	}
	// AND A PLATFORM ROW'S EVERY OTHER RESOURCE, by the same rule: each MMIO range after the first - which is the
	// claim's own window, passed as `Device` - and each wired line, as an interrupt the kernel masks while the
	// driver services a level one. What the firmware described is what the driver gets, all of it or none.
	if info.platform.kind == ROW_KIND_PLATFORM {
		for which in 1..info.platform.mmio_count as u64 {
			let memory: i64 = device_resource_acquire(grant.claim, abi::RESOURCE_KIND_MMIO, which);
			if memory < 0 {
				refused(b"a register window - the kernel would not mint one the row carries");
				return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
			}
			txn.holds(driver_protocol::ResourceKind::Mmio as u16, memory as u64);
		}
		for which in 0..info.platform.line_count as u64 {
			let line: i64 = device_resource_acquire(grant.claim, abi::RESOURCE_KIND_LINE, which);
			if line < 0 {
				refused(b"a wired line - the kernel would not bind one the row carries");
				return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
			}
			txn.holds(driver_protocol::ResourceKind::Line as u16, line as u64);
		}
		// AND THE CONSOLE UART'S TAP: the claim above took the kernel console's UART, and the kernel's output
		// leaves its ring through the tap from now on. A driver of that row without it would hold a UART the
		// kernel can no longer write to.
		if info.platform.flags & abi::PLATFORM_FLAG_CONSOLE != 0 {
			let tap: i64 = device_resource_acquire(grant.claim, abi::RESOURCE_KIND_CONSOLE_TAP, 0);
			if tap < 0 {
				refused(b"the console tap - the kernel would not mint the console UART's");
				return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
			}
			txn.holds(driver_protocol::ResourceKind::ConsoleTap as u16, tap as u64);
		}
	}
	// AND THE ROW'S DECLARED REGISTERS, where it declares any - a PCI function's arming registers, a chipset or
	// firmware register in memory. The kernel answers `invalid` for a row that declares none, which is every other
	// row; any other refusal ends the attempt, since a driver of a row that declares registers needs them.
	let registers: i64 = device_resource_acquire(grant.claim, abi::RESOURCE_KIND_REGISTERS, 0);
	if registers >= 0 {
		txn.holds(driver_protocol::ResourceKind::Registers as u16, registers as u64);
	} else if registers != ERR_INVALID {
		refused(b"its declared registers - the kernel would not mint them");
		return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
	}
	// AND THE ROW'S CONNECTIONS, a child binding's: each minted SCOPED on its controller's live publication, in the row's
	// order - the controller serves that one address or line and nothing beside it.
	if info.platform.kind == ROW_KIND_PLATFORM && !info.platform.connections().is_empty() {
		let Some((catalogue, publishers)) = children else {
			refused(b"its connections - they are minted only where the controllers' bindings are in hand");
			return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::ResourceExhausted, driver_name, further));
		};
		for (at, connection) in info.platform.connections().iter().enumerate() {
			match child_connection(catalogue, publishers, info, connection) {
				Ok(handle) => txn.holds(driver_protocol::ResourceKind::Connection as u16, handle),
				Err((cause, why)) => {
					let mut number = [0u8; 20];
					let n = decimal(at as u64, &mut number);
					say_line(&[&driver_text(driver_name), b"'s connection ", &number[..n], b" is refused: ", why]);
					return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, cause, driver_name, further));
				}
			}
		}
	}
	let resource_count: usize = txn.held.resources().len();
	node.granted_resources = resource_count as u32;
	// WHICH RULE CHOSE THIS DRIVER, recorded where the choice is still in hand. An entry may
	// declare several and "virtio_console bound it" does not say which applied - the pinned
	// development console and the ordinary one are the same artifact under two rules.
	node.matched_rule = node.candidates.get(node.candidate).and_then(|entry| entry.rules.iter().position(|rule| rule.matches(info))).unwrap_or(0) as u32;
	node.ready_deadline = node.incident.attempt_deadline(node.failures(clock()).saturating_add(1));
	node.bind_at = clock();
	// `BIND` - the device, and the count of what follows. No capability travels with it.
	let mut payload = [0u8; driver_protocol::MAX_PAYLOAD];
	let payload_len = driver_protocol::encode_bind(info, resource_count as u16, &mut payload);
	if !send_frame(dm_side, driver_protocol::Opcode::Bind, grant.key.generation, &payload[..payload_len], 0, 0) {
		return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::DriverExited, driver_name, further));
	}
	for index in 0..resource_count {
		let (kind, handle) = txn.held.resources()[index];
		let mut kind_payload = [0u8; driver_protocol::U16_PAYLOAD_LEN];
		driver_protocol::encode_u16(kind, &mut kind_payload);
		// THE DEVICE CAPABILITY ARRIVES WITHOUT RIGHT_TRANSFER, through one attenuating
		// move. It is minted here WITH it, because this process is the one that hands it
		// over and cannot do that with a capability it may not move - minting it without
		// TRANSFER outright would break the boot on the first try, right here. The rule is
		// about the HOLDER: a driver cannot pass its device on.
		let mask: u32 = if kind == driver_protocol::ResourceKind::Device as u16 { RIGHT_READ | RIGHT_WRITE | RIGHT_MAP } else { RIGHTS_ALL };
		if !send_frame(dm_side, driver_protocol::Opcode::Resource, grant.key.generation, &kind_payload, handle, mask) {
			// The send did not transfer it, so it is still the transaction's - and so is every
			// entry after it, which is exactly what the rollback now closes.
			return bind_start_of(give_up_retryable(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, teardown_deadline, FailureCause::DriverExited, driver_name, further));
		}
		txn.handed_over(handle);
	}
	// IN FLIGHT. The transaction's holdings become the node's binding, which is what the
	// central wait watches and what a rollback gives back.
	node.install(Binding { domain: txn.held.domain, process: txn.held.process, channel: txn.held.channel, claim: txn.held.claim, key: txn.key });
	// AND WHICH CANDIDATE IS RUNNING IT. Latched with the binding, from the cursor as it stands
	// now, so a later `select` cannot change the answer for a driver already started. See
	// `Node::running`.
	node.running = Some(node.candidate);
	txn.commit();
	BindStart::Opened
}

// `give_up_retryable` answers a bool and that bool is always `false` - see `give_up_with_budget`,
// whose every path ends there. It is a "this did not open" marker rather than an outcome, so the
// argument is taken and discarded: what it means at every use inside `begin_bind` is the same thing,
// that nothing started and this candidate is spent. Where the node was LEFT - `Backoff`, `Failed`,
// `Stopping` - is the record's business and the caller does not branch on it.
fn bind_start_of(_did_not_open: bool) -> BindStart {
	BindStart::CandidateFailed
}

// What one node's state machine decided, for the caller that knows what to do about it.
enum Step {
	// Still in flight: nothing terminal has arrived.
	Waiting,
	// Committed. Its offers are on the node, and routing them is the caller's - which provider
	// goes where is a policy this machinery has no business knowing.
	Online,
	// Rolled back, and this candidate may be tried again.
	Again,
	// Rolled back, and this candidate is spent. The next one, if there is one, follows.
	NextCandidate,
	// RESTING, WHICH IS NOT THE SAME AS SPENT. A teardown that was ASKED for landed where its intent
	// says it lands - `Disabled` for an operator's stop, `DependencyPending` for a provider that went
	// away - and neither of those is a candidate that failed. This exists because the two used to
	// share `NextCandidate`, and the cursor advance that answer carries turned both landings into a
	// spent entry: a one-candidate device disabled by an operator could never be enabled again, and a
	// node parked on a lost dependency lost the entry `settle_dependencies` restarts it from. The
	// node keeps its cursor and waits for whatever revives it - `PolicyVerb::Enable`, or the
	// provider being published again.
	Resting,
	// Terminal: `Failed` or `Quarantined`. Nothing further happens on this node this boot.
	Done,
}

// Drain one node's queue and act on what is in it.
//
// ONE EVENT AT A TIME AND IN ORDER, which is the whole point of the queue: an exit that arrives
// during a teardown and a `READY` that arrives on the next binding are two events about two
// bindings, and the generation on each is what keeps them apart.
fn advance(node: &mut Node, driver_name: &[u8], catalogue: &mut Catalogue) -> Step {
	loop {
		// A Copy event must leave scope before effects can see the admitted payload.
		let decision = {
			let Some(popped) = node.pop() else { break };
			// THE WATCHDOG'S VERDICT ON A DRIVER THAT HAS SINCE BEEN ASKED TO STOP. The state a `Wedged` is reduced in is what
			// says which question it answers, and one queued while the node was `Online` can be reduced after a stop began -
			// where it would force a teardown for a slice that has only just opened. The stop's own expiry is queued with its
			// outcome settled, and this one is not.
			if matches!(popped, BindingEvent::Wedged { .. }) && node.record.state == BindingState::Stopping && !node.exchange.settled {
				continue;
			}
			// A TEARDOWN TAKES ITS OWN TWO CONFIRMATIONS, AND THE CLOSURE OF THE CHANNEL IT ENDED, AND
			// NOTHING ELSE.
			//
			// This routed EVERY event to the outstanding teardown while one existed - and
			// `Pending::note` consumes exactly two of them, `Exited` and `ClaimSettled`, discarding
			// the rest. So a driver's terminal answer that arrived with a teardown outstanding was
			// dropped on the floor: the node sat in `Binding` with the answer already given, ran to
			// its bind deadline, and the manager reported that the driver "never answered its bind
			// at all" - and then restarted it, because a code it never read could not tell it not to.
			//
			// Measured on the q35 chipset, whose built-in SATA controller carries only an ATAPI
			// device: the AHCI driver read the ports, refused with `unsupported-device`, and the boot
			// spent TWO full bind windows waiting for an answer it had been given twice. The generation
			// filter in `pop` has already established that the event is about the binding this node
			// holds NOW, which is the question routing was standing in for.
			//
			// AND THE CHANNEL OF A BINDING THE TEARDOWN HAS ALREADY TAKEN, CLOSING, IS THE TEARDOWN'S
			// TOO (2026-11-04) - `note` discards it, as it says of everything a dying binding emits.
			//
			// A driver answers `STOP` with `STOPPED` and exits, so one drain reads the frame and then
			// the closed channel, and both are queued. `STOPPED` starts the teardown and takes the
			// binding; the closure then reached the reducer as `driver-exited` with `planned_stop`
			// false, and was captured as an incident - so every clean stop of a driver that exits
			// straight after answering was stored as a failure, and a forced stop had its `hung`
			// overwritten by the same. Measured on a live machine: `lsdev --incident` after an
			// operator's disable of `virtio_gpu` said `state=stopping, cause=driver-exited,
			// last-opcode=10` - a crash whose last word was the clean answer. The process's exit is
			// still the teardown's confirmation, waited for on its own handle; a closure while a
			// binding is live is about that binding and goes on to the reducer as before.
			if let Some(teardown) = node.teardown.as_mut()
				&& (matches!(popped, BindingEvent::Exited { .. } | BindingEvent::ClaimSettled { .. }) || node.binding.is_none() && matches!(popped, BindingEvent::Closed { .. }))
			{
				teardown.pending.note(popped);
				continue;
			}
			driver_binding::reduce_event(node.record.state, popped)
		};
		let driver_binding::EventDecision::Admitted { event, next_state, cause, planned_stop } = decision else {
			print(b"DeviceManager: an event outside its binding phase was refused\n");
			continue;
		};
		// Whether its lines are not printed. The incident is kept either way.
		let quiet: bool = node.ends_quietly(cause);
		match event {
			// AN OFFER BEFORE `READY` IS HELD; AN OFFER AFTER IT IS PUBLISHED AT ONCE.
			//
			// Driver readiness and provider readiness are different facts. `READY` means the
			// process is initialised and supervised; a provider appears when its OWN probe is
			// complete, and for a controller with children that is later - the xHCI driver
			// reports in and then enumerates its bus. Holding every offer until the terminal
			// frame is right for the handshake, where a driver that dies half way through
			// announcing itself must announce nothing, and wrong afterwards, where there is no
			// handshake left to be half way through.
			BindingEvent::Offered { .. } => {
				// AGAINST THE DECLARATION THE RUNNING DRIVER ACTUALLY MADE - see `Node::entry`.
				// This read the cursor, so a late offer from a live driver was published against
				// whichever entry an operator had since selected: the wrong `provides` set, and
				// the wrong consumer bound for a kind the running driver never declared.
				if node.record.state == BindingState::Online
					&& let Some(entry) = node.entry()
				{
					catalogue.publish_all(node.id, entry, &mut node.offers);
				}
				continue;
			}
			// A LIVE DRIVER RETIRING ONE OF ITS OWN PUBLICATIONS. Not an outcome either: the
			// driver stays bound and its other providers stay published. Named by the token it
			// chose, because a driver never sees the identity this service minted.
			// AN ANSWER THAT ECHOES THE NUMBER IT WAS ASKED WITH, and nothing else counts.
			//
			// This is the whole of what `rt::heartbeat` gets wrong: it returns true for ANY
			// message, so a driver emitting unrelated traffic reads as responsive and a busy
			// driver and a wedged one look the same. A pong with a sequence nobody is waiting
			// for - a duplicate, one from an earlier round, one invented - does NOT reset the
			// watchdog. Stale GENERATIONS never reach here at all: `pop` drops them.
			// ONLY A MISMATCH REACHES HERE - `drain_channel` settles the answer that was asked
			// for. A duplicate, one from an earlier round, or a number nobody asked with does
			// NOT reset the watchdog, and this is where that is said out loud.
			//
			// SAID AT THE FIRST AND AT EVERY DOUBLING of the misses, as the mark below is: a late answer follows every miss
			// of a driver the machine is too slow to run inside its deadline, and a line for each one fed the flood it
			// reported - measured on riscv64 under TCG, 2884 of these lines and their misses' in one boot that never
			// reached ProcessService, each line more for a boot processor already behind to put on the console.
			BindingEvent::Ponged { .. } => {
				if node.beat.missed().is_power_of_two() {
					print(b"DeviceManager: ");
					print_driver_name(driver_name);
					print(b" answered a ping nobody asked; the watchdog is not reset by it\n");
				}
				continue;
			}
			// A WEDGED DRIVER IS TORN DOWN LIKE A CRASHED ONE. The teardown is the same
			// transaction and the same retry-and-quarantine counter; what differs is the reason
			// for starting it, which is what the record carries.
			BindingEvent::Wedged { .. } => {
				// THE WATCHDOG'S MISS OF A DRIVER THAT IS MARKED AND LEFT RUNNING is said with its count, below, at the first
				// and at every doubling - not at each one (see `Ponged` above). A planned stop that was not confirmed is said
				// every time: it is one event, and it starts a teardown.
				let marked_miss = next_state.is_none() && cause.is_none();
				if !marked_miss || (node.beat.missed() + 1).is_power_of_two() {
					print(b"DeviceManager: ");
					print_driver_name(driver_name);
					print(b" stopped answering its control path inside the deadline its registry entry declares\n");
				}
				// `hung`, NOT `handshake-timeout`. A driver that came up and then went quiet is
				// a different fact from one that never answered at all, and a reader cannot act
				// on "it did not answer" without knowing which.
				//
				// **EXCEPT THE PROVIDER THE VOLUME ITSELF STANDS ON, WHICH IS MARKED AND LEFT
				// RUNNING (2026-09-21, the owner's decision).**
				//
				// Tearing that one down takes the system volume with it, and the artifact needed
				// to bring it back is ON the volume that is gone. The init-package fallback in
				// `start_candidate` closes the second half of that circle - the bytes are found -
				// but it cannot close the first: between the teardown and the rebind there is a
				// window with no disk, and every service that tried to start in it failed to.
				// Measured on all three architectures: one missed heartbeat ended with four
				// `restarting virtio-blk` and `0 of 0 device(s) online` on a disk the machine had
				// been reading a second earlier.
				//
				// AND THE MISS IS NOT NOTHING, WHICH IS WHY IT IS MARKED RATHER THAN IGNORED. A
				// deadline of one second is a deadline this machine misses under load on a port
				// that emulates every instruction; a provider that has missed four hundred is a
				// provider that is gone, and the two must not read the same. The count is the
				// difference and it is said out loud - at the first miss and whenever it doubles,
				// so a driver missing a beat a second reports six times in a minute instead of
				// sixty, and the first one is never the one that got rate-limited.
				//
				// **AND IT IS EVERY DRIVER, NOT ONLY THE VOLUME'S (2026-09-21).** This was narrowed
				// to the bootstrap drivers when it was written, on the reasoning that the volume's own
				// provider is the one whose teardown removes the ground the recovery stands on.
				// That reasoning was right about the volume and wrong about the set: the manifest
				// pinned exactly ONE driver then, `virtio_blk`, so the narrowing protected
				// one driver and left every other one on the old path.
				//
				// MEASURED ON aarch64, A FULL BOOT: `virtio-gpu` and `xhci` each reported READY -
				// the manager's own `bind window virtio_gpu = 164 tick(s) from BIND to READY` can
				// only be printed for a driver that did - then missed a one-second ping while
				// eleven other drivers were binding, were torn down, spent their retry budget and
				// ended `the node is failed`. Behind them: DisplayService's console chain and the
				// USB volume route, which is four of the twenty-four services.
				//
				// AND A TICK IS NOT A UNIT OF WORK, which is the whole of why this happens here and
				// not on x86_64. `heartbeat-deadline = 100` is one second of WALL CLOCK; on a port
				// that emulates every instruction, one second of wall clock during bring-up is a
				// fraction of the work it is on hardware. The driver is not slow to answer, the
				// machine is slow to run it.
				//
				// WHAT THIS COSTS, SAID PLAINLY: the watchdog no longer KILLS. A driver that is
				// genuinely wedged stays bound, and what happens instead is that it is pinged for
				// ever and its misses are counted and reported - at the first and at every
				// doubling. That is a real loss and it is the answer the owner gave: mark it, do
				// not kill it. What is NOT lost is the observation; what is lost is the automatic
				// recovery, which on this evidence was recovering drivers that had nothing wrong
				// with them and killing the boot to do it.
				//
				// **AND IT IS THE HEARTBEAT'S `Wedged` AND NOT EVERY `Wedged` (corrected
				// 2026-09-21).** This event has TWO injectors and the comment eighty lines above
				// says so: `expire_heartbeat` raises it for a driver that went quiet, and
				// `expire_planned_stop` raises it for one that was ASKED to stop and did not
				// confirm inside its slice. Widening the arm to every driver widened it to both,
				// so an operator disabling a device stopped forcing the teardown and the device
				// went on running - which is the opposite of what the operator asked for.
				//
				// THE TWO ARE TOLD APART BY THE STATE THEY ARE RAISED IN, which each injector
				// already requires: `Online` for the watchdog, `Stopping` for the planned stop. The
				// REDUCER reads that state and admits the watchdog's with no transition and no cause
				// - `reduce_event` says why - so the mark-and-leave is that decision, and everything
				// else falls through to the one teardown route, which is what the arm did before.
				// It read the record's state here once, a second decision beside the reducer's.
				//
				// FOUND BY `planned_stop_deadlines`, a fixture that runs at startup in the
				// DEVELOPMENT build and asserts the node ends `Disabled` with no binding. The
				// ordinary suites never run it, so 440 tests on three ports had nothing to say
				// about this: the first thing that did was a cold scenario refusing to boot.
				if next_state.is_none() && cause.is_none() {
					let missed: u32 = node.beat.resume(clock(), driver_protocol::heartbeat_period(node.beat.deadline()));
					if missed.is_power_of_two() {
						let mut count = [0u8; 20];
						let written = decimal(missed as u64, &mut count);
						print(b"DeviceManager: ");
						print_driver_name(driver_name);
						print(b" is marked suspect and left running, and it is still asked - ");
						print(&count[..written]);
						print(b" deadline(s) missed so far\n");
					}
					continue;
				}
			}
			// THE SLEEP'S ANSWERS. Not outcomes: a suspended binding keeps everything a stop would take, and the step
			// that asked reads the answer itself (`sleep::step`). A refusal moves nothing.
			BindingEvent::Suspended { .. } => {
				if let Some(next) = next_state
					&& !node.record.move_to(next, None)
				{
					print(b"DeviceManager: the admitted binding transition was refused\n");
				}
				continue;
			}
			// BACK: online again, and supervised again a whole period from now - a `PING` outstanding when it suspended
			// is forgotten, not expired against the sleep. NOT BACK falls through to the teardown a crash takes, as a
			// retryable failure, and is bound again once the step has ended.
			BindingEvent::Resumed { back: true, .. } => {
				if let Some(next) = next_state
					&& !node.record.move_to(next, None)
				{
					print(b"DeviceManager: the admitted binding transition was refused\n");
					continue;
				}
				node.beat.restart(clock(), driver_protocol::heartbeat_period(node.beat.deadline()));
				continue;
			}
			BindingEvent::Resumed { back: false, .. } => {
				print(b"DeviceManager: ");
				print_driver_name(driver_name);
				print(b" says its device did not come back from the sleep\n");
				// ITS REBIND IS THE SLEEP'S, NOT A FAULT'S: one bind that is charged to nobody, so a device that loses its
				// state at every S3 is bound again after each of them, however many the boot has.
				node.retries.lost_at = Some(clock());
			}
			// A CLAIM SETTLING WHEN NO TEARDOWN IS OUTSTANDING. The teardown arm above consumes
			// these; one arriving here belongs to a teardown that has already been resolved -
			// its deadline passed and the late confirmation came anyway - and a node that has
			// been quarantined for it is not un-quarantined by the answer turning up.
			BindingEvent::ClaimSettled { .. } => continue,
			BindingEvent::Withdrawn { token, .. } => {
				let withdrawn = catalogue.withdraw(node.id, token);
				print(b"DeviceManager: ");
				print_driver_name(driver_name);
				print(if withdrawn.is_some() { b" withdrew a provider it had published\n" } else { b" withdrew a provider that was not published under that token\n" });
				continue;
			}
			// ONE PLACE GIVEN BACK against what the entry declares. The bound is on CONCURRENT
			// consumers, and with nothing coming this way the count only rose - so a kind
			// admitting one was refused for the rest of the boot the moment its first consumer
			// closed. Saturating, because a driver reporting more departures than connections is
			// a driver to disbelieve, not a count to wrap.
			BindingEvent::Disconnected { token, .. } => {
				catalogue.disconnected(node.id, token);
				continue;
			}
			BindingEvent::Ready { .. } => {
				// THE TRANSACTION COMMITS. What it took stays taken, and everything held
				// unpublished through the handshake enters the catalogue here - in one place,
				// so a provider offered before `READY` and one offered after it are published
				// by the same code under the same bound.
				if let Some(next) = next_state {
					if !node.record.move_to(next, cause) {
						print(b"DeviceManager: the admitted binding transition was refused\n");
						continue;
					}
				}
				// Success ends the incident window and not the run of failures: that is over once the device has been
				// well for as long as its policy asks. A fault before then opens a fresh window with only the
				// remaining attempts.
				node.incident.opened = false;
				node.retries.streak.up(clock());
				node.ready_deadline = 0;
				// AND THE OPERATOR'S ONE ATTEMPT SUCCEEDED, so there is nothing left to spend.
				// A flag left set here would stop the FIRST later crash from trying the next
				// candidate, long after the request that set it was answered.
				node.retry_once = false;
				node.retry_pending = false;
				// The entry this binding is RUNNING - see `Node::entry`. Latched at the bind
				// commit, so a `select` between the commit and this `READY` cannot publish the
				// live driver's providers against another candidate's declaration.
				let Some(entry) = node.entry() else { continue };
				catalogue.publish_all(node.id, entry, &mut node.offers);
				// SUPERVISION STARTS WHERE THE DRIVER SAYS IT IS UP, not at the bind: before
				// `READY` the bind budget is what bounds it, and two deadlines over one
				// interval is two authorities that disagree the first time one is slower.
				node.beat.arm(entry.heartbeat_deadline, clock(), entry.heartbeat_deadline.map_or(0, driver_protocol::heartbeat_period));
				return Step::Online;
			}
			// A `FAILED` FRAME IS ABOUT THE DRIVER, NEVER ABOUT ONE OF ITS CHILDREN.
			//
			// A controller whose child fails says so by WITHDRAWING that child's provider - the
			// binding stays `Online` and its siblings stay published. There is no child-failure
			// frame and there should not be one: the two are different facts and the protocol
			// already has a word for each.
			BindingEvent::Failed { code, .. } => {
				// A DRIVER THAT SAID WHY. Retryability is read off the code rather than decided
				// again here: `device-not-responding` and `out-of-memory` are the two a second
				// attempt can change, and the other three describe a driver that has read its
				// device and will not drive it however many times it is asked.
				if !quiet {
					print(b"DeviceManager: ");
					print_driver_name(driver_name);
					print(if code.retryable() { b" reported a retryable failure - " } else { b" reported a permanent failure - " });
					print(code.name());
					print(b"\n");
				}
				// Measured on the q35 chipset, which carries a SATA controller with only an ATAPI
				// device on it.
			}
			// A PLANNED STOP COMPLETING, which is not a failure and must not be recorded as one.
			// The node carries the intent it was stopped WITH, and that is what decides where a
			// confirmed teardown lands - a driver that died goes back round to `Backoff` and
			// then `Binding`, and an operator's stop that did the same would be a stop that
			// starts the driver again.
			BindingEvent::Stopped { .. } | BindingEvent::Exited { .. } | BindingEvent::Closed { .. } => {}

			BindingEvent::TimedOut { .. } => {
				// A DRIVER THAT IS STILL THERE AND HAS NOT ANSWERED, which is the case the
				// budget exists for: before it, this wait had no end and one silent driver held
				// the manager - and therefore the boot - for as long as it liked.
				if !quiet {
					print(b"DeviceManager: ");
					print_driver_name(driver_name);
					print(b" did not report in inside its share of the boot window\n");
				}
			}
		};
		let Some(cause) = cause else { continue };
		// THE CAPTURE COMES FIRST, BEFORE ANYTHING IS GIVEN BACK. The Domain's counters cannot
		// be read once the Domain is killed, and the process cannot be asked once it is signalled
		// - so a capture taken after the rollback is a capture of the rollback.
		//
		// AND A DRIVER THAT ANSWERED A STOP IS NOT AN INCIDENT AT ALL (corrected 2026-09-01).
		//
		// This ran unconditionally. Naming the cause `Stopped` rather than `DriverExited` made
		// the label honest and left every SURFACE saying the same wrong thing: `incident()`
		// answers `present: true` off `incident_report` being set, `lsdev --incident` renders
		// "nothing has gone wrong here" only for `present: false`, and `StoredPolicy` writes
		// a `device.policy.incident.` row that outlives this program. So an operator who disabled
		// a device, or a machine that shut one down cleanly, found a stored report of it for the
		// rest of the boot and the next one. The arm above says in as many words that a planned
		// stop "is not a failure and must not be recorded as one"; this is where that stops being
		// a comment.
		//
		// `planned_stop` and not `node.stop_intent`: the intent says what was ASKED FOR, and a
		// driver that was asked to stop and instead died without answering is an incident - the
		// operator wanted a clean stop and did not get one. The `STOPPED` frame is what makes it
		// clean, and it is what this reads. An answered stop whose teardown then fails to confirm
		// is captured in `resolve_teardown`, where that failure becomes known.
		if !planned_stop {
			let report = capture(node, cause);
			if !quiet {
				report_incident(driver_name, &report);
			}
			node.keep_incident(report);
		}
		// EVERYTHING THIS BINDING PUBLISHED GOES WITH IT, and the count is SAID.
		//
		// A provider outliving the binding that published it is a channel whose server is gone:
		// a consumer holding it waits on a driver that no longer exists, which is a failure
		// nobody can attribute. And the number is on the line because a forced teardown does not
		// know whether the work in flight on those channels completed - reporting silently
		// would let a reader assume it did.
		let published = catalogue.withdraw_binding(node.id);
		if published > 0 && !quiet {
			print(b"DeviceManager: ");
			print_driver_name(driver_name);
			print(b" went away holding published providers; they are withdrawn and whatever was in flight on them is NOT confirmed\n");
		}
		// ROLL BACK WHAT THIS BINDING HELD, through the one order there is. The binding is
		// TAKEN out of the node first, so an interrupted rollback cannot be re-entered against
		// handles it has already given back.
		let Some(binding) = node.binding.take() else { return Step::Done };
		// WHAT THIS END IS TO THE RUN OF FAILURES, judged by the policy of the driver that ran: one that was asked for is
		// no failure, however the driver answered.
		let planned: bool = node.stop_intent != driver_binding::StopIntent::Fault;
		node.ended(!planned && !planned_stop, clock());
		// The binding is over, so there is no running candidate any more and the cursor is the
		// only answer again. See `Node::running`. WHICH ENTRY IT WAS is kept, because the
		// answer arrives later than this: the teardown resolves on its own confirmations, and
		// `spend_candidate` needs to know what ended rather than where the cursor has since
		// been moved to. See `Node::spent`.
		node.spent = node.running.take();
		// THE STOP THAT WAS ASKED FOR HAS BEEN ANSWERED - by a `STOPPED`, by an exit, or by the
		// forced `Wedged` above. Whatever ended it, the binding is going and there is no longer
		// a stop outstanding to bound. See `Node::stop_deadline`.
		node.stop_deadline = 0;
		// AND ITS EXCHANGE ENDS WITH IT, all but one thing: a process already seen to have ended is half of what the
		// teardown below waits for, and nobody waits on it again to find out. An end that is QUEUED reaches the teardown
		// as an event, behind the outcome that started it.
		let exchange = core::mem::take(&mut node.exchange);
		let exit_unqueued: bool = exchange.exited && !exchange.ended;
		let mut txn = binding.into_attempt();
		// A RECOVERY IS A NEW CHAIN, AND THIS IS WHERE IT STARTS (added 2026-09-04).
		//
		// M5: "the deadline covers ONE bind or recovery attempt-chain and starts again with the
		// next incident". A binding that was ONLINE and has just ended is the beginning of a
		// recovery, and until now it was judged against whatever window was last opened - the
		// bring-up's, or `READY`'s, both long expired for a driver that ran for any length of
		// time. So the first retryable crash was refused for lack of room to back off, and a healthy
		// driver's first fault ended the device for the boot.
		//
		// Gated on `Online` and not on the window being expired, because those are different
		// questions: a bind attempt that fails after its chain's window ran out MUST end the
		// chain, and reopening there would make the absolute deadline unreachable. What starts a
		// new chain is a binding that had come up.
		//
		// AND ITS WINDOW IS ITS OWN, NOT WHAT IS LEFT OF THE BOOT'S (2026-11-08) - see
		// `driver_binding::Chain`: a suspend to RAM resumed ten seconds before the boot's deadline
		// failed the rebinds of every driver that did not come back from it.
		if matches!(node.record.state, BindingState::Online | BindingState::Suspended) {
			node.open_chain(driver_binding::Chain::Recovery);
			// The time window is fresh; previously admitted automatic attempts remain spent.
		}
		if let Some(next) = next_state {
			if !node.record.move_to(next, Some(cause)) {
				print(b"DeviceManager: the admitted binding transition was refused\n");
				return Step::Done;
			}
		}
		// A PLANNED STOP IS NEVER RETRIED, whatever the cause reads as: the whole point of
		// asking a driver to stop is that it stays stopped.
		//
		// AND ONLY THE COUNT IS ASKED. Whether the chain has the time for it is asked where the device has been given back and
		// the next bind is due - see `Node::await_retry` - and what it cannot fit waits for a chain of its own.
		let further: Further = if !planned && cause.retryable() { node.further(node.failures(clock()), clock()) } else { Further::No };
		let deadline: u64 = node.incident.teardown_deadline();
		if further != Further::No {
			retry_or_quarantine(&mut txn, &mut node.offers, &mut node.teardown, deadline, cause, further == Further::Quietly);
		} else {
			give_up_with(&mut node.record, &mut txn, &mut node.offers, &mut node.teardown, deadline, cause, node.stop_intent, driver_name);
		}
		// THE STOP IS DESCRIBED WHEN THE TEARDOWN ANSWERS, not now. "Stopped cleanly" is a claim
		// about a device being quiet, and at this point nothing has observed it go quiet: the
		// kill has been sent and the release started, and both confirmations are still to come.
		if let Some(teardown) = node.teardown.as_mut() {
			if exit_unqueued {
				teardown.pending.note(BindingEvent::Exited { generation: node.id.generation });
			}
			teardown.planned_stop = planned_stop;
			if planned_stop {
				teardown.intent = node.stop_intent;
			}
		}
		// THE NODE IS `Stopping` AND STAYS THERE until its exit and its claim have both arrived.
		// This used to be the point where the whole rollback had already run, so what came back
		// was a verdict; now it is a wait, and the verdict is `resolve_teardown`'s.
		return Step::Waiting;
	}
	// THE TEARDOWN'S OWN CONFIRMATIONS, which are events like any other. A node whose teardown
	// is still outstanding is `Stopping` and has nothing else to do.
	if node.teardown.is_some() {
		let now: u64 = clock();
		let Some(landed) = resolve_teardown(node, driver_name, now) else { return Step::Waiting };
		catalogue.retire_binding(node.id);
		return match landed {
			// A confirmed teardown that intends to try again re-opens the transaction from
			// `Backoff`, which the table allows.
			//
			// WHAT THE POLICY SAYS IS ASKED AGAIN: it may have changed while the device was being given back.
			BindingState::Backoff if node.record.state == BindingState::Backoff && node.allowance(now).is_some() => {
				node.await_retry();
				Step::Again
			}
			BindingState::Backoff => {
				node.call_off();
				Step::NextCandidate
			}
			BindingState::Quarantined => {
				node.call_off();
				Step::Done
			}
			// A TEARDOWN THAT WAS ASKED FOR DID NOT SPEND A CANDIDATE - see `Step::Resting`.
			// These two landings are where a PLANNED stop ends, and the entry that ran is the
			// entry the node comes back on: an enable rebinds it and a returning provider
			// restarts it. Reading them as a failed candidate advanced the cursor past the only
			// entry either revival could use.
			BindingState::Disabled | BindingState::DependencyPending => Step::Resting,
			// Everything else is this candidate finished. `Failed` ends the node; the phases
			// read `NextCandidate` as "there may be another entry to try".
			_ => Step::NextCandidate,
		};
	}
	Step::Waiting
}

// THE PROVIDER CATALOGUE, SERVED.
//
// `subscribe` answers with everything of that kind published RIGHT NOW. One operation, because two
// would have a window between them: a provider added after the read and before the registration
// would be in neither, which is the same race as a service started later seeing nothing. The
// generated stream opens FROM the snapshot, so there is no second step to lose anything in.
struct CatalogueView<'a> {
	catalogue: &'a mut Catalogue,
	nodes: &'a [Node],
	// WHAT THE CONNECTION THIS REQUEST ARRIVED ON MAY REACH. Not what the request says it wants:
	// the subset is this program's own record of what it minted, and a caller that could be
	// believed about its kind could name a different one.
	scope: Scope,
}

// START THE TEARDOWN AN OPERATOR ASKED FOR, on a binding that is running.
//
// The providers go first and the driver is asked second, which is the order `stop_all` uses and for
// the reason written there: a driver asked to finish while work keeps arriving is a driver that
// cannot finish. What this does NOT do is wait - the standing loop's own wait already watches this
// node's channel and its process, and `advance` resolves the `Stopping` against the intent recorded
// here. A verb that blocked would be the teardown-blocks-every-other-node defect with a nicer name.
// A REQUIREMENT THAT ARRIVED, AND ONE THAT WENT AWAY.
//
// `gate_on_requirements` was asked only where `start_candidate` was called, so a node parked in
// `DependencyPending` stayed there for the rest of the boot however many providers arrived
// afterwards - nothing revisited it - and an online driver whose declared requirement was withdrawn
// went on running against a provider that had gone. M6's wait-then-bind and dependency-lost
// behaviour were both a state name with no transition into or out of it.
//
// ASKED ONCE PER PASS OVER THE CATALOGUE AS IT IS, rather than wired to a publish and a withdraw
// event. There are four ways the catalogue changes - a `READY` publishing a driver's offers, an
// `OFFER` after it, a `WITHDRAW` frame, and a binding ending - and an edge per way is four places
// for the rule to differ. The condition is a property of the catalogue, so it is read from the
// catalogue; the loops that own the node array already come round for the wait.
//
// Answers how many nodes it moved, so a caller can say whether anything changed.
fn settle_dependencies(nodes: &mut [Node], catalogue: &mut Catalogue) -> usize {
	let mut moved: usize = 0;
	// EVERY NODE THAT WILL LOSE ITS DEPENDENCY, WORKED OUT BEFORE ANY OF THEM IS STOPPED.
	//
	// A stop withdraws what the node published, and that withdrawal is what takes the requirement
	// away from ITS dependents - so the set is a closure and not a single pass. Computing it
	// first is what makes the order below possible: acting node by node stops each one as it is
	// discovered, which is the provider before its dependent, exactly backwards.
	moved += stop_nodes_that_lost_a_dependency(nodes, catalogue);
	for node in nodes.iter_mut() {
		// THE ENTRY THE NODE IS ACTUALLY DESCRIBED BY, not the cursor - see `Node::entry`. Read
		// from the cursor, an operator selecting a future driver applied THAT driver's
		// `requires` to the running one, which stops a binding whose own requirements are met.
		let Some(entry) = node.entry() else { continue };
		if entry.requires.is_empty() && node.needs.is_empty() {
			continue;
		}
		let met: bool = requirements_met(entry, catalogue) && needs_met(node, catalogue);
		match node.record.state {
			// WAITING, AND WHAT IT WAS WAITING FOR IS HERE. Asked for exactly one attempt - the
			// same mechanism an operator's retry uses, so a node woken by a publication and one
			// woken by a person take the same path.
			//
			// AND IT DOES NOT GO THROUGH `Unbound`, WHICH IS WHY IT NEVER WOKE (fixed
			// 2026-09-01). This asked for `DependencyPending -> Unbound` first and did the rest
			// of its work only if that transition succeeded. It cannot succeed: the record's
			// table has no such edge, deliberately, and `driver-binding` has a test named
			// `a_node_waiting_for_a_dependency_has_no_way_back_to_where_a_bind_begins` asserting
			// the refusal with the reason - "a node waiting for a provider that then goes away is
			// waiting harder, not waiting less". So `move_to` answered false, the flag was never
			// set, nothing counted the node as moved, and a driver whose declared requirement
			// arrived sat in `DependencyPending` for the rest of the boot. The requires-edge that
			// M6 asks to WAKE a node only ever put it to sleep.
			//
			// The state this node needs is `Binding`, and `DependencyPending -> Binding` IS a
			// legal edge - it is the one the table leaves open on purpose. `begin_bind` performs
			// it, so the flag alone is the whole of the work here: the standing loop consumes it,
			// calls `start_candidate`, and the ordinary bind path makes the transition. That is
			// also exactly what the operator's retry does, which is what the comment above always
			// claimed this shared with it.
			BindingState::DependencyPending if met => {
				// A returned dependency preserves automatic spending, a sleep's free rebind and any unspent
				// operator allowance. Waking a parked request grants no new attempt and does not change
				// its one-shot chain marker.
				node.retry_at = 0;
				node.restart_requested = true;
				let why: &[u8] = if entry.requires.is_empty() { b" was waiting for the controllers its firmware connections are on, and they are here now" } else { b" was waiting for a provider it declares in `requires`, and it is here now" };
				say_line(&[&driver_text(entry.name), why]);
				moved += 1;
			}
			// ONLINE, AND WHAT IT DECLARED IS GONE - handled by
			// `stop_nodes_that_lost_a_dependency` above, which needs the whole set before it can
			// order it. It is named here because this is the match a reader looks at to find out
			// what happens to an online node whose requirement went away.
			_ => {}
		}
	}
	moved
}

// EVERY ONLINE NODE WHOSE DECLARED REQUIREMENT HAS GONE, STOPPED DEPENDENTS FIRST.
//
// Two rules meet here and the previous version kept neither.
//
// THE SET IS A CLOSURE. Stopping a node withdraws what it published, and that withdrawal is what
// takes the requirement away from whatever depended on IT. Asking `requirements_met` once per node
// against the live catalogue therefore sees only the first level: in A requires B, B requires C, the
// loss of C stopped B, and A learned about it only after B's teardown had completed and withdrawn
// B's providers - a pass later, and after the driver A was talking to had already gone. So the set
// is closed here first, discounting the providers of nodes already known to be going, and nothing is
// stopped while it is being computed.
//
// AND THE ORDER IS DEPENDENTS FIRST, by the same depth `stop_all` uses - the milestone states the
// rule once and it is not a rule about shutdown, it is a rule about taking a provider away from
// something that is using it.
//
// AND EACH ONE IS WITHDRAWN BEFORE IT IS ASKED. `begin_dependency_stop` deliberately did not, on the
// reasoning that the teardown would withdraw them anyway and withdrawing here would re-enter this
// function's own condition for the node's dependents. It would - and that re-entry IS the closure
// above, which is the thing that was missing rather than a hazard to avoid. What the omission cost
// is the rule M3 states without qualification and the operator's stop and the shutdown both keep:
// while a driver drains, its providers stayed in the catalogue, so a consumer could open a fresh
// connection to a driver that had already been told to finish.
// WHICH NODES A WITHDRAWAL CAN STOP - the ones that are USING what went away.
//
// `Online` was the whole answer, and M6's table names two: a requirement withdrawn while a node is
// still HANDSHAKING is the same loss, and the node holds the same claim. Left out, a provider that
// went away during a bind ran to completion and the dependent came online against a requirement that
// no longer held - and then stayed there, because nothing asks again after `Online` except this
// function, which had already made its pass. `Binding -> Stopping` is an edge the table has for
// exactly this, and the intent carries it on to `DependencyPending` when the teardown confirms.
//
// The table's other pre-claim edge, `Binding -> DependencyPending`, has no trigger here on purpose:
// a node is only observable in `Binding` once `begin_bind` has taken the claim and installed the
// binding - everything before that happens inside one synchronous call, and `gate_on_requirements`
// is asked at the start of it. So the pre-claim withdrawal cannot be observed from outside, and a
// branch for it would be a branch nothing can reach.
fn stoppable_on_a_lost_dependency(node: &Node) -> bool {
	matches!(node.record.state, BindingState::Online | BindingState::Binding) && node.binding.is_some()
}

fn stop_nodes_that_lost_a_dependency(nodes: &mut [Node], catalogue: &mut Catalogue) -> usize {
	// AND THE ORDINARY PASS ALLOCATES NOTHING. This runs on every turn of the standing loop -
	// every catalogue query, every teardown confirmation, every deadline - and on all but a
	// handful of them no node has lost anything. The closure below needs two vectors; asking the
	// cheap question first means they are allocated on the passes that are going to use them.
	if !nodes.iter().any(|node| stoppable_on_a_lost_dependency(node) && (node.entry().is_some_and(|entry| !entry.requires.is_empty() && !requirements_met(entry, catalogue)) || !needs_met(node, catalogue))) {
		return 0;
	}
	// THE CLOSURE. A node is doomed when a kind it requires is provided by nothing that is
	// staying: `count_of` over the whole catalogue, less what the already-doomed nodes publish of
	// that kind. Every pass can only add to the set, so `nodes.len()` passes is the worst case
	// and the fixed point is reached however the nodes happen to be enumerated.
	let mut doomed: Vec<bool> = alloc::vec![false; nodes.len()];
	// Doomed by a controller its connections are on, rather than by a kind it declares.
	let mut by_connection: Vec<bool> = alloc::vec![false; nodes.len()];
	let mut any = false;
	for _ in 0..nodes.len() {
		let mut grew = false;
		for at in 0..nodes.len() {
			if doomed[at] || !stoppable_on_a_lost_dependency(&nodes[at]) {
				continue;
			}
			let Some(entry) = nodes[at].entry() else { continue };
			if entry.requires.is_empty() && nodes[at].needs.is_empty() {
				continue;
			}
			let lost = entry.requires.iter().any(|&kind| {
				let leaving: usize = (0..nodes.len()).filter(|&other| doomed[other]).map(|other| catalogue.count_for(nodes[other].id, kind)).sum();
				catalogue.count_of(kind) <= leaving
			});
			// A CONNECTION'S CONTROLLER serves its kind no more, or is itself leaving.
			let cut = nodes[at].needs.iter().any(|need| catalogue.serving(need.controller, need.kind).is_none() || (0..nodes.len()).any(|other| doomed[other] && nodes[other].id.same_function(need.controller)));
			if lost || cut {
				doomed[at] = true;
				by_connection[at] = cut && !lost;
				grew = true;
				any = true;
			}
		}
		if !grew {
			break;
		}
	}
	if !any {
		return 0;
	}
	let depth: Vec<usize> = dependency_depths(nodes);
	let mut order: Vec<usize> = (0..nodes.len()).filter(|&at| doomed[at]).collect();
	// Deepest first, the index breaking ties so two unrelated nodes at one level stop in a stable
	// order rather than in whatever order the sort happened to leave them.
	order.sort_by_key(|&at| (core::cmp::Reverse(depth[at]), at));
	let mut moved: usize = 0;
	for at in order {
		let why: &[u8] = if by_connection[at] { b" is connected through a controller whose binding ended; stopping it" } else { b" declares a provider in `requires` that has been withdrawn; stopping it" };
		say_line(&[&driver_text(nodes[at].driver_name()), why]);
		nodes[at].stop_intent = driver_binding::StopIntent::DependencyLost;
		begin_dependency_stop(&mut nodes[at], catalogue);
		moved += 1;
	}
	moved
}

// Ask an online driver to stop because what it requires has gone. The same shape as the operator's
// disable, including the withdrawal that comes first - see `stop_nodes_that_lost_a_dependency`,
// which is the only caller and which owns the ORDER the withdrawals happen in.
// THE BUS CHANGED SHAPE WHILE THE MACHINE WAS RUNNING, and this is what this program does about it.
//
// AN ARRIVAL AND A DEPARTURE ARE NOT SYMMETRIC, which is why they are not one branch with a flag.
// An arrival is a new NODE with a candidate list to walk, exactly as a boot-time device is; a
// departure is a binding that has to be ASKED TO STOP and then confirmed, because the driver holds a
// claim and a mapping and neither is free until it says so. That asymmetry is the item's own
// sentence - "coordinate safe driver stop before resource removal" - and it is why `Removed` is
// reachable only from `Stopping`.
#[allow(clippy::too_many_arguments)]
unsafe fn serve_bus_events(events: u64, nodes: &mut Vec<Node>, catalogue: &mut Catalogue, power: u64, console_input: u64, device_privilege: u64, recovery: &mut Recovery, stored_policy: &mut StoredPolicy, buf: &mut [u8]) {
	unsafe {
		// DRAINED AND NOT READ ONCE. Two devices unplugged together are two messages, and a loop that
		// took one per wake would leave the second sitting behind a channel that is readable - which
		// is a wait that wakes immediately, forever, with one device still bound to nothing.
		loop {
			let Polled::Message { len, handle } = try_recv(events, buf) else { break };
			if handle != 0 {
				close(handle);
			}
			if len < 9 {
				continue;
			}
			let kind = buf[0];
			let index = u64::from_le_bytes(buf[1..9].try_into().unwrap_or([0; 8]));
			match kind {
				abi::DEVICE_EVENT_ARRIVED if stored_policy.admits_arrival(index) => admit_arrival(index, nodes, catalogue, power, console_input, device_privilege, recovery, stored_policy),
				abi::DEVICE_EVENT_ARRIVED => {}
				abi::DEVICE_EVENT_DEPARTED => {
					stored_policy.row_emptied(index);
					begin_removal(index, nodes, stored_policy);
				}
				abi::DEVICE_EVENT_FAULTED if nodes.iter().any(|node| node.index == index) => begin_quarantine(index, nodes),
				// A DEVICE NOTHING WAS BOUND TO needs no teardown: the kernel has already stopped it mastering the bus, and
				// there is no binding whose state could say anything more - unless one is about to be made for it.
				abi::DEVICE_EVENT_FAULTED => stored_policy.note_fault(index),
				// THE EIGHT BYTES ARE AN INSTANCE'S NUMBER here, not a row: acted on by `acpi_pass` once that instance's
				// connection is held too.
				abi::DEVICE_EVENT_NAMESPACE_LOADED => {
					ACPI_REPORT.store(index, core::sync::atomic::Ordering::Release);
				}
				_ => {}
			}
		}
	}
}

// The chassis buttons, decoded by the kernel and delivered here.
//
// **THE POWER BUTTON ASKS; IT DOES NOT ACT.** This program holds the SystemPower connection because
// it mints one per keyboard driver, and it uses the same door the Power key uses: two operations, no
// arguments, and the authority to stop the machine staying with the service that answers. A shorter
// path from an interrupt to a halted machine is exactly what this tree took out of the keyboard
// driver, and it would be no better here for being one hop closer to the kernel.
//
// **THE SLEEP BUTTON IS RECEIVED AND REFUSED, WHICH IS NOT THE SAME AS IGNORED.** `system-power` has
// two operations - reboot and power off - so there is nothing for a suspend request to call, and
// suspend is a platform-lifecycle feature with its own device-quiesce, memory and wake contract. A
// button that says so once is a machine whose behaviour is discoverable; one that silently does
// nothing is a machine somebody debugs.
/// Answers whether the channel is still open. A CLOSED ONE IS NOT POLLED FOR EVER: a closed channel
/// is readable for ever, which is the spin this loop's own notes warn about twice, and a receive
/// that answers with an error rather than with emptiness is a channel this program can no longer be
/// told anything on. Either way the caller gives the handle up and says so.
//// **`print` FOR A PROGRAM THAT MAY NOT PARK, WHICH IS WHY IT IS DEFINED HERE AND NOT TAKEN FROM
/// `rt`.** `use rt::*` is a glob import and an item defined here wins over it, so every `print` in
/// this file is this one.
///
/// `rt::print` SENDS ON A CHANNEL AND WAITS FOR ROOM. Its body is `if out != 0 && send_blocking(out,
/// bytes, 0)`, and `send_blocking` is a wait with NO END. That is the shape the supervisor loop
/// below refuses in as many words, and the gate that enforces the rule reads call NAMES - so a park
/// one call deeper than `print(` was invisible to it and to every reading of this file.
///
/// AND IT IS WHAT "THE POWER BUTTON DOES NOTHING" WAS. This program's stdout is a console channel
/// handed to it at start-up; from display takeover onwards the reader of that channel is a virtual
/// terminal nobody is draining. The supervisor's next line then parks the loop with everything about
/// it alive - the process, its handles, and a chassis event sitting in a queue the next pass would
/// have drained.
///
/// SO A LINE IS SENT IF IT FITS AND WRITTEN TO THE MACHINE LOG IF IT DOES NOT. Nothing is lost and
/// nothing waits: a full console costs the line its terminal, not this program its liveness.
fn print(bytes: &[u8]) {
	let out: u64 = stdout();
	if out != 0 && matches!(try_send_outcome(out, bytes, 0), SendOutcome::Delivered) {
		return;
	}
	machine_log(bytes);
}

// **SAID TO THE MACHINE'S LOG AND NOT TO A TERMINAL, WHICH IS WHY THIS IS NOT `print`.**
///
/// `print` routes to ConsoleService the moment this program has a stdout - the comment on it says so
/// - so from display takeover onwards everything this program says goes to a virtual terminal and
/// not to the boot log. That is right for a program talking to a person and WRONG for a chassis
/// event: a press on the power button is a fact about the MACHINE, it happens when nobody is reading
/// a VT, and the only place it is any use is the log the machine keeps.
///
/// IT ALSO COST NINETEEN SCENARIO RUNS. The press was looked for in the serial log, where these
/// lines could not appear after the console came up, and every measurement taken to explain their
/// absence was measuring the wrong end of the system.
fn machine_log(bytes: &[u8]) {
	// **A FULL RING IS NOT A REASON TO LOSE A MACHINE FACT.** `debug_write` answers how many bytes
	// the kernel's serial transmit ring accepted, and during a boot burst that is regularly ZERO -
	// the ring drains on the idle pass, and a service writing from a thread that is not idling can
	// meet it full. This gave up on the first zero, so a line written at the wrong moment vanished
	// with nothing anywhere to say it had been written.
	//
	// BOUNDED, because this is still a log write on a program that may not park: yield and try
	// again, up to a number of attempts a drain cannot plausibly need, then give up. Draining is the
	// idle pass's job and a yield is what gets it there.
	let mut at: usize = 0;
	let mut attempts: u32 = 0;
	while at < bytes.len() {
		let taken = debug_write(&bytes[at..]);
		if taken == 0 {
			attempts += 1;
			if attempts >= MACHINE_LOG_ATTEMPTS {
				return;
			}
			yield_now();
			continue;
		}
		attempts = 0;
		at += taken;
	}
}

/// How many yields a machine-log write may spend waiting for the serial ring to drain.
///
/// A HUNDRED, MEASURED AGAINST WHAT IT IS WAITING FOR: the ring is drained by the idle pass, so one
/// yield is usually enough and a hundred is a boot burst's worth. It is a ceiling and not a budget -
/// a write that fits leaves on the first attempt.
const MACHINE_LOG_ATTEMPTS: u32 = 100;

fn serve_platform_events(events: u64, nodes: &[Node], power: u64, sleep_door: u64, buf: &mut [u8]) -> bool {
	// DRAINED, for the same reason the bus events are: a message left behind a readable channel is a
	// wait that wakes immediately and forever.
	loop {
		let polled = try_recv(events, buf);
		if matches!(polled, Polled::Closed) {
			return false;
		}
		let Polled::Message { len, handle } = polled else { break };
		if handle != 0 {
			close(handle);
		}
		if len < 1 {
			machine_log(b"DeviceManager: an empty platform event arrived and names no kind\n");
			continue;
		}
		match buf[0] {
			// THE BINDING THAT HOLDS THE BUTTON'S ROW IS HANDED THE PRESS, and its consumer - the power-state policy -
			// decides what it does. With none online, the press does what it did before any driver held the row.
			abi::PLATFORM_EVENT_POWER_BUTTON if hand_press(nodes, abi::PLATFORM_ROW_POWER_BUTTON) => machine_log(b"DeviceManager: the power button was pressed - handed to the driver that holds it\n"),
			abi::PLATFORM_EVENT_SLEEP_BUTTON if hand_press(nodes, abi::PLATFORM_ROW_SLEEP_BUTTON) => machine_log(b"DeviceManager: the sleep button was pressed - handed to the driver that holds it\n"),
			abi::PLATFORM_EVENT_POWER_BUTTON => {
				machine_log(b"DeviceManager: the power button was pressed - no driver holds it; asking the power service to stop the machine\n");
				// A CONNECTION PER REQUEST, AND NOT ONE HELD OPEN. This program holds the FACTORY; a
				// connection minted at boot and kept for the one moment it might be used is a live
				// authority to stop the machine sitting in a variable for the life of the system.
				match service_connect(power) {
					Some(connection) => {
						let _ = proto::system::system_power::Client::new(ipc_client::ChannelTransport { chan: connection }).power_off();
						close(connection);
					}
					None => machine_log(b"DeviceManager: the power service minted no connection - the press cannot be acted on\n"),
				}
			}
			abi::PLATFORM_EVENT_SLEEP_BUTTON => press_sleep_button(sleep_door),
			// A KIND THIS BUILD DOES NOT KNOW IS SAID AND NOT DROPPED. The kernel and this program are
			// separately built artifacts; an event nobody here understands is a version skew, and a
			// silent arm is how that becomes "the power button does nothing".
			_ => machine_log(b"DeviceManager: a platform event of a kind this build does not know arrived and is ignored\n"),
		}
	}
	true
}

// A FIXED BUTTON'S PRESS AS `PRESSED`, to the binding that holds the button's kernel-declared row - online, so its
// driver reads its control channel. False when none does, or the frame was not taken: the caller acts on the press.
fn hand_press(nodes: &[Node], identity: &[u8]) -> bool {
	let held = |node: &&Node| node.info.platform.kind == abi::ROW_KIND_PLATFORM && node.info.platform.source == abi::PLATFORM_SOURCE_KERNEL && node.info.platform.identity() == identity && node.record.state == BindingState::Online;
	let Some(node) = nodes.iter().find(held) else { return false };
	let Some(binding) = node.binding.as_ref() else { return false };
	send_frame(binding.channel, driver_protocol::Opcode::Pressed, node.id.generation, &[], 0, u32::MAX)
}

// THE FIXED SLEEP BUTTON: a suspend asked for on the door ServiceManager handed this program - to RAM where the machine
// offers it, to idle otherwise. ANSWERED AT ACCEPTANCE: this program is a participant the transaction then waits on,
// so the request cannot wait for the resume, and ServiceManager does not make it. A second press while a sleep runs is
// answered `again` at once.
fn press_sleep_button(sleep_door: u64) {
	if sleep_door == 0 {
		machine_log(b"DeviceManager: the sleep button was pressed - this boot holds no system-sleep door, so nothing is done\n");
		return;
	}
	let state = if sleep_states() & (1 << abi::SLEEP_STATE_RAM) != 0 { proto::system::SleepState::Ram } else { proto::system::SleepState::Idle };
	machine_log(b"DeviceManager: the sleep button was pressed - no driver holds it; asking ServiceManager for a suspend\n");
	let mut client = proto::system::system_sleep::Client::with_deadline(ipc_client::ChannelTransport { chan: sleep_door }, clock().saturating_add(2 * TICKS_PER_SECOND));
	match client.suspend(&state, &0, &proto::system::SleepReason::SleepButton) {
		Some(Ok(())) => {}
		Some(Err(proto::system::Error::Again)) => machine_log(b"DeviceManager: a sleep is already running - the press is answered by it\n"),
		Some(Err(_)) => machine_log(b"DeviceManager: ServiceManager refused the sleep button's suspend\n"),
		None => machine_log(b"DeviceManager: ServiceManager did not answer the sleep button's suspend\n"),
	}
}

// A device appeared: give it a node and start binding it.
//
// THE SAME PATH A BOOT DEVICE TAKES, and deliberately the same: one node, the candidate list the
// catalogue's rules produce for its identity, and `start_candidate` to walk it. A second, shorter
// path for a hot-plugged device would be a device that binds by different rules depending on when it
// was plugged in - which is exactly the class of difference nobody finds until it matters.
#[allow(clippy::too_many_arguments)]
unsafe fn admit_arrival(index: u64, nodes: &mut Vec<Node>, catalogue: &mut Catalogue, power: u64, console_input: u64, device_privilege: u64, recovery: &mut Recovery, stored_policy: &mut StoredPolicy) {
	unsafe {
		let mut info: DeviceInfo = DeviceInfo::default();
		if !device_info(index, &mut info) {
			print(b"DeviceManager: the kernel reported an arrival this program cannot read\n");
			return;
		}
		// A NODE FOR THIS INDEX MAY ALREADY EXIST, because a slot is a slot: the row is refilled and
		// the index is the one the departed device had. What that node holds is a finished binding,
		// and what the new device needs is a new one - so the old node is replaced rather than
		// revived, and its identity carries the claim generation the kernel just minted.
		if let Some(at) = nodes.iter().position(|node| node.index == index) {
			// UNLESS IT IS THE NODE OF THIS VERY DEVICE, which phase two found in the table while the news of it was still on
			// its way. It has had its one decision and is what it is.
			if !nodes[at].departed && policy::same_device(&nodes[at].info, &info) {
				return;
			}
			if !matches!(nodes[at].record.state, BindingState::Removed | BindingState::Unbound | BindingState::Failed | BindingState::Disabled) {
				print(b"DeviceManager: a device arrived at an index whose binding has not finished; it is left alone\n");
				return;
			}
			let mut before = nodes.swap_remove(at);
			stored_policy.departed(&mut before);
		}
		let candidates = registry_candidates(&info);
		if candidates.is_empty() {
			print(b"DeviceManager: a device arrived that no rule in the catalogue matches\n");
			return;
		}
		if nodes.len() >= MAX_NODES_IN_FLIGHT {
			print(b"DeviceManager: a device arrived and this machine is already supervising as many bindings as it admits\n");
			return;
		}
		let mut node = Node::new(index, &info, candidates);
		recovery.rules.govern(core::slice::from_mut(&mut node));
		if recovery.state.len() <= index as usize {
			recovery.state.resize(index as usize + 1, STATE_UNKNOWN);
		}
		// WHAT IS STORED ABOUT IT IS KNOWN BEFORE ITS FIRST BIND, or that bind waits.
		if stored_policy.admits_bind(&mut node) {
			print(b"DeviceManager: a device arrived on the bus and is being bound\n");
			let publishers = publishers_for(nodes, &node);
			start_candidate(&mut node, recovery.storage, recovery.package(), recovery.key_producer, power, console_input, device_privilege, catalogue, &publishers, &mut recovery.state);
		} else {
			print(b"DeviceManager: a device arrived on the bus; what is stored about it decides whether it is bound\n");
		}
		nodes.push(node);
	}
}

// A device left: ask its driver to stop, so the binding can land at `Removed`.
//
// A REMOVAL WHOSE TEARDOWN IS NOT CONFIRMED LANDS AT `Quarantined` AND NOT AT `Removed`, and that is
// the rule rather than an accident of this function: `Removed` says the device is gone and nothing is
// owed, which is the one thing an unconfirmed teardown cannot say. Nothing here decides that - the
// teardown resolution does, from the intent recorded now.
fn begin_removal(index: u64, nodes: &mut [Node], stored_policy: &mut StoredPolicy) {
	let Some(at) = nodes.iter().position(|node| node.index == index) else {
		// A DEVICE NOTHING WAS BOUND TO is not a problem: the inventory row is already off the bus,
		// and there is no binding to take through a teardown.
		return;
	};
	stored_policy.departed(&mut nodes[at]);
	print(b"DeviceManager: ");
	print_driver_name(nodes[at].driver_name());
	print(b"'s device was removed from the bus; stopping it\n");
	nodes[at].stop_intent = driver_binding::StopIntent::DeviceRemoved;
	if nodes[at].binding.is_none() {
		// AND NOTHING IS STARTED: a bind this node was waiting to make has no device any more.
		nodes[at].call_off();
		// NOTHING IS RUNNING, so there is nothing to ask and nothing to confirm. The binding has no
		// resources outstanding, which is the one case `Removed` may be entered without a stop - and
		// it is entered through `Stopping` all the same, because that is the only edge into it.
		if nodes[at].record.move_to(BindingState::Stopping, None) && !nodes[at].record.move_to(BindingState::Removed, None) {
			print(b"DeviceManager: an unbound device's removal could not be recorded\n");
		}
		return;
	}
	begin_device_removed_stop(&mut nodes[at]);
}

// A device reported a fatal error and the kernel has stopped it mastering the bus.
//
// THE SAME SHAPE AS A REMOVAL AND A DIFFERENT DESTINATION. The driver is asked to stop, because its
// resources are still outstanding and it is the only thing that can release them - but where the
// binding lands is `Quarantined` and not `Removed`, because the device has not gone anywhere: it is
// still in the machine, still addressable, and no longer described by anything. A retry would bind
// the same broken function, which is why the intent carries no attempts.
fn begin_quarantine(index: u64, nodes: &mut [Node]) {
	let Some(at) = nodes.iter().position(|node| node.index == index) else { return };
	print(b"DeviceManager: ");
	print_driver_name(nodes[at].driver_name());
	print(b"'s device reported a fatal error; quarantining it\n");
	nodes[at].stop_intent = driver_binding::StopIntent::DeviceFaulted;
	if nodes[at].binding.is_none() {
		// AND NOTHING IS STARTED ON IT AGAIN, whatever this node was waiting to do.
		nodes[at].call_off();
		// NOTHING IS RUNNING, so there is nothing to ask and nothing to confirm - and the binding
		// still passes through `Stopping`, because that is the only edge into `Quarantined`.
		if nodes[at].record.move_to(BindingState::Stopping, None) && !nodes[at].record.move_to(BindingState::Quarantined, None) {
			print(b"DeviceManager: an unbound device's quarantine could not be recorded\n");
		}
		return;
	}
	begin_device_faulted_stop(&mut nodes[at]);
}

// The same shape as an operator's disable and a lost dependency: withdraw, enter `Stopping`, ask,
// and bound the ask.
fn begin_device_faulted_stop(node: &mut Node) {
	if node.binding.is_none() {
		return;
	}
	if !node.record.move_to(BindingState::Stopping, None) {
		print(b"DeviceManager: a quarantine could not enter the teardown\n");
		return;
	}
	if !send_stop(node) {
		// Its channel may already be gone - a driver whose device stopped answering often exits on
		// its own - so the exit is what will end the binding, and `advance` resolves it against the
		// intent.
		print(b"DeviceManager: ");
		print_driver_name(node.driver_name());
		print(b" could not be asked to stop; its exit is what will end the binding\n");
	}
	node.stop_deadline = planned_stop_deadline(node);
}

// The same shape as an operator's disable and a lost dependency: withdraw, enter `Stopping`, ask,
// and bound the ask.
fn begin_device_removed_stop(node: &mut Node) {
	if node.binding.is_none() {
		return;
	}
	if !node.record.move_to(BindingState::Stopping, None) {
		print(b"DeviceManager: a removal could not enter the teardown\n");
		return;
	}
	if !send_stop(node) {
		// Its channel is already gone - which for a removed device is the likeliest case of all -
		// so the exit is what will end the binding, and `advance` resolves it against the intent.
		print(b"DeviceManager: ");
		print_driver_name(node.driver_name());
		print(b" could not be asked to stop; its exit is what will end the binding\n");
	}
	node.stop_deadline = planned_stop_deadline(node);
}

fn begin_dependency_stop(node: &mut Node, catalogue: &mut Catalogue) {
	if node.binding.is_none() {
		return;
	}
	// THE PROVIDER IS WITHDRAWN AND NEW CONNECTIONS REFUSED FIRST, so nothing arrives during the
	// drain. A driver asked to finish while work keeps being handed to it is a driver that
	// cannot finish - which is why the operator's disable and the shutdown both do this, and why
	// a planned stop that skipped it was the one intent of the four that let a consumer connect
	// to a driver already on its way out.
	catalogue.withdraw_binding(node.id);
	if !node.record.move_to(BindingState::Stopping, None) {
		print(b"DeviceManager: a lost dependency could not enter the teardown\n");
		return;
	}
	if !send_stop(node) {
		// Its channel is already gone, so there is nobody to ask: the exit will arrive on its
		// own and `advance` resolves it against the intent just recorded.
		print(b"DeviceManager: ");
		print_driver_name(node.driver_name());
		print(b" could not be asked to stop; its exit is what will end the binding\n");
	}
	// AND IT IS BOUNDED, WHICH IT WAS NOT (added 2026-09-04). See `Node::stop_deadline`: M3 asks
	// for a planned stop to be forced at its deadline and to say it was forced, and only the
	// shutdown path did that. The standing loop reads this field and injects `Wedged` when it
	// passes, which is the same forced teardown by the same route.
	node.stop_deadline = planned_stop_deadline(node);
}

fn begin_operator_stop(node: &mut Node, catalogue: &mut Catalogue) {
	if node.binding.is_none() {
		return;
	}
	catalogue.withdraw_binding(node.id);
	if !node.record.move_to(BindingState::Stopping, None) {
		print(b"DeviceManager: the operator's disable could not enter the teardown\n");
		return;
	}
	if !send_stop(node) {
		// Its channel is already gone, so there is nobody to ask: the exit will arrive on its
		// own and `advance` resolves it against the intent just recorded.
		print(b"DeviceManager: ");
		print_driver_name(node.driver_name());
		print(b" could not be asked to stop; its exit is what will end the binding\n");
	}
	// AND IT IS BOUNDED, WHICH IT WAS NOT (added 2026-09-04). See `Node::stop_deadline`: M3 asks
	// for a planned stop to be forced at its deadline and to say it was forced, and only the
	// shutdown path did that. The standing loop reads this field and injects `Wedged` when it
	// passes, which is the same forced teardown by the same route.
	node.stop_deadline = planned_stop_deadline(node);
}

// What a verb does to the node itself. The write has already happened; this is the half no other
// component can perform.
fn apply_policy(nodes: &mut [Node], at: usize, verb: proto::system::PolicyVerb, artifact: &str, catalogue: &mut Catalogue) {
	use proto::system::PolicyVerb;
	if verb == PolicyVerb::Disable && driver_binding::disable_action(nodes[at].record.state, nodes[at].binding.is_some(), nodes[at].teardown.is_some()) == driver_binding::DisableAction::StopTheBinding {
		// Remove admission first, then ask the affected dependency closure to drain in
		// reverse order before sending STOP to this provider. Their existing deadlines
		// and DependencyLost intents remain owned by the standing loop.
		catalogue.withdraw_binding(nodes[at].id);
		stop_nodes_that_lost_a_dependency(nodes, catalogue);
	}
	let node = &mut nodes[at];
	match verb {
		// A DISABLE ON A RUNNING BINDING GOES THROUGH THE TEARDOWN, carrying the intent so it
		// does not rebind; one on a binding that is not running has nothing to give back.
		PolicyVerb::Disable => {
			// THE DESIRE, beside the stop. What follows takes the binding down; this is what
			// stops the next one starting, and it is what a stored record restores on the next
			// boot - see `StoredPolicy` and the check in `begin_bind`.
			node.disabled_by_policy = true;
			// Disabling cancels an unstarted operator request. A claimed operator attempt
			// keeps its chain marker until teardown, so it still cannot retry automatically.
			node.retry_pending = false;
			node.restart_requested = false;
			// And a sleep's free one with it.
			node.retries.lost_at = None;
			node.retries.carried = false;
			if node.binding.is_none() && node.teardown.is_none() {
				node.retry_once = false;
			}
			node.stop_intent = driver_binding::StopIntent::OperatorDisable;
			// A RUNNING BINDING IS STOPPED, NOT RELABELLED - AND `Online` IS NOT THE ONLY ONE
			// THAT IS RUNNING (2026-09-03).
			//
			// This asked only about `Online` and moved everything else straight to `Disabled`.
			// Two reachable states are neither running-and-online nor holding nothing.
			// A node in `Binding` past `begin_bind`'s commit has a live process and a claimed
			// device on `node.binding`, so the direct move left both attached to a record that
			// says the device is disabled, with no `STOP` sent. And a teardown already under way
			// took the same direct move - legal, as `Stopping -> Disabled` is the edge for a
			// teardown that CONFIRMED - before either confirmation had arrived, after which an
			// unconfirmed resolution could no longer quarantine an already-`Disabled` record.
			//
			// The three cases are the library's, where a test can drive them - see
			// `driver_binding::disable_action`.
			match driver_binding::disable_action(node.record.state, node.binding.is_some(), node.teardown.is_some()) {
				driver_binding::DisableAction::RelandTheTeardown => {
					// THE TEARDOWN IN FLIGHT IS THE ONE THAT COMPLETES, and what changes is
					// where it lands. Queueing a second would be two teardowns for one binding.
					if let Some(teardown) = node.teardown.as_mut() {
						teardown.intent = driver_binding::StopIntent::OperatorDisable;
						teardown.landed = driver_binding::StopIntent::OperatorDisable.confirmed_lands_at(true);
						// It is not a retry any more: an operator asked for this device to stay
						// down, so nothing rebinds when the teardown answers.
						teardown.retrying = false;
					}
					print(b"DeviceManager: an operator's disable replaced the intent of a teardown already under way; it lands disabled\n");
				}
				driver_binding::DisableAction::StopTheBinding => begin_operator_stop(node, catalogue),
				driver_binding::DisableAction::RecordItDirectly => {
					if !node.record.move_to(BindingState::Disabled, None) {
						print(b"DeviceManager: the operator's disable could not be recorded on this binding\n");
					}
					// AND A BACKOFF THAT WILL NEVER BE ACTED ON IS CLEARED WITH IT (2026-09-04).
					// `Backoff -> Disabled` is one of the moves this arm makes, and the deadline
					// the node was waiting out belongs to an attempt that is not going to
					// happen. The standing loop no longer WAKES for a deadline on a node that is
					// not in `Backoff` - that is the invariant, and it is where the busy loop
					// was fixed - but leaving a stale time on a disabled node is a fact that is
					// no longer true, and `lsdev` reads these fields.
					node.retry_at = 0;
				}
			}
		}
		// ENABLE GOES TO `Unbound`, which is what INVITES the bind an enable is asking for.
		PolicyVerb::Enable => {
			// AND ENABLE IS WHAT LIFTS IT. An enable that moved the record and left the desire
			// would be a node that binds once and is refused for ever after.
			node.disabled_by_policy = false;
			// A PLANNED STOP THAT BEGAN WHILE THIS WAS BEING WRITTEN KEEPS ITS REASON AND ITS LANDING. `decide_policy`
			// refuses an enable on one that was already under way, and the dependency or the device can go in the time
			// between that and the owner's acknowledgement.
			if node.record.state == BindingState::Stopping && node.stop_intent != driver_binding::StopIntent::Fault {
				print(b"DeviceManager: the stored disable is lifted; this device is being stopped for another reason, and that stop goes on\n");
				return;
			}
			node.stop_intent = driver_binding::StopIntent::Fault;
			// AND SOMETHING HAS TO PERFORM THE BIND IT INVITES - WHEN THERE IS ONE TO PERFORM.
			//
			// `Unbound` is the state that invites a bind; nothing in the standing loop starts a
			// candidate for a node just because it is in that state, so an accepted enable
			// brought nothing back. Same mechanism the operator retry uses.
			//
			// THE MOVE'S ANSWER IS READ, WHICH IT WAS NOT. Enabling a node that is still ONLINE
			// - the ordinary case for a disable that was stored while the driver was running -
			// has no `Online -> Unbound` edge, so the record stayed where it was and the restart
			// was requested anyway. There is nothing to restart on a device that is already
			// running, and asking for one spent its candidates against a state no bind can start
			// from. The desire is lifted either way; only a node that actually reached `Unbound`
			// gets an attempt.
			if node.record.move_to(BindingState::Unbound, None) {
				// Enable lifts the policy; it does not grant more automatic attempts.
				node.finish_operator_attempt();
				node.open_chain(driver_binding::Chain::BringUp);
				// AND THE CURSOR IS REWOUND WHEN THERE IS NOTHING LEFT TO TRY, exactly as
				// `PolicyVerb::Retry` does it and for the same reason: `start_candidate` returns
				// immediately at an exhausted cursor, so an enable that only lifted the desire
				// and asked for a restart would report `Accepted` and start nothing. To the
				// operator's own preference where there is one - a stored `select` is a choice
				// about which driver, and it outlives the disable that came after it.
				if node.candidate >= node.candidates.len() {
					node.candidate = node.preferred.unwrap_or(0);
				}
				node.restart_requested = true;
			} else {
				print(b"DeviceManager: the stored disable is lifted; this device is not stopped, so nothing is restarted\n");
			}
		}
		// SELECT MOVES THE CURSOR NOW, AND THAT IS WHAT "APPLIES AT THE NEXT BIND" MEANS.
		//
		// This did nothing at all, on the reasoning that the record is stored and the stored
		// record is read at startup - which makes a selection apply at the next BOOT, not the
		// next bind; an operator who selected a driver and then stopped and started the device
		// got the registry order again, and the contract this milestone states is "the next bind".
		//
		// The cursor IS the preference - `apply_stored_selection` expresses a stored `select=` by
		// setting exactly this field - so applying it here and applying it at startup are the
		// same operation on the same state, which is what keeps the two paths from disagreeing.
		// The candidate was already validated against this node's list by `decide_policy`, which
		// refuses an artifact the image never declared for this device.
		//
		// It still does NOT disturb a running binding: moving the cursor changes which candidate
		// the NEXT bind starts from and touches neither the record nor the live driver.
		PolicyVerb::Select => match candidate_position(node, artifact.as_bytes()) {
			Some(at) => {
				node.candidate = at;
				node.preferred = Some(at);
				// AND IT SURVIVES THE END OF WHATEVER IS RUNNING - see `spend_candidate`. The
				// cursor alone could not say it had been moved on purpose.
				node.selection_pending = true;
			}
			// Unreachable through the served verb, which validated it; a caller that reaches
			// here with an unknown artifact changes nothing rather than silently rewinding.
			None => print(b"DeviceManager: the selected artifact is not a candidate for this device; the cursor is unchanged\n"),
		},
		// A RETRY GRANTS EXACTLY ONE FURTHER ATTEMPT and does not reset the automatic budget:
		// without that rule the two mechanisms meet in the table with nothing said, and whoever
		// implements it decides for themselves whether an operator can spend the budget again.
		PolicyVerb::Retry => {
			// Preserve automatic spending. The pending grant is consumed only after a claim
			// succeeds; retry_once then keeps failure from opening an automatic chain.
			node.open_chain(driver_binding::Chain::BringUp);
			// AND THE CURSOR IS REWOUND WHEN THERE IS NOTHING LEFT TO TRY, which is the case this
			// granted zero attempts in.
			//
			// `Step::NextCandidate` advances `node.candidate` past the final entry, and that is
			// how a node records "every candidate has been tried". `start_candidate` returns
			// immediately for a cursor in that state - correctly, since it is the terminal
			// condition - so a retry that only opened an incident and asked the loop to start a
			// candidate asked it to start nothing. An operator saw `Accepted` and nothing
			// happened, which is the one outcome a policy verb may not produce.
			//
			// Rewound TO THE SELECTED CANDIDATE where there is one, and to the registry order
			// otherwise (corrected 2026-08-30).
			//
			// This rewound to zero unconditionally, and said the stored preference would be
			// re-applied "on the next start" - which is the next BOOT.
			// So an operator who selected a driver, watched it exhaust its candidates and asked
			// for a retry got the registry order instead of their choice, on the one verb whose
			// whole purpose is "try again". The preference lives in `node.preferred`, which both
			// the stored-policy load and the live `select` verb set, so a retry consults the same
			// field rather than inventing which entry was meant.
			node.candidate = driver_binding::cursor_for_a_retry(node.candidate, node.candidates.len(), node.preferred);
			node.retry_once = true;
			node.retry_pending = true;
			// ASKED FOR, AND THE LOOP PERFORMS IT. A state change alone would not do: `advance`
			// is event-driven and a node sitting in `Failed` or `Backoff` raises no event, so
			// nothing would ever start the attempt. The flag is consumed once by the standing
			// loop, which calls `start_candidate` - and `Failed -> Binding` is a legal edge, so
			// the ordinary bind path performs the transition rather than this verb faking it.
			node.restart_requested = true;
		}
	}
}

impl proto::system::provider_catalogue::Service for CatalogueView<'_> {
	// EVERY DEVICE NODE'S BINDING, IN ONE READ, so `lsdev` and the System Graph render the same
	// enums rather than each deriving a state. The graph's unconditional `Running` was not a bug in
	// the graph so much as the absence of anything else to say.
	fn bindings(&mut self) -> Vec<proto::system::BindingRecord> {
		self.nodes
			.iter()
			.map(|node| (node, node.binding.as_ref().filter(|binding| binding.domain != 0).and_then(|binding| domain_stats(binding.domain))))
			.map(|(node, domain)| (node, domain, node.retries_shown()))
			.map(|(node, domain, (policy, exemption, spent, due_ms))| proto::system::BindingRecord {
				index: node.index as u32,
				bus: node.id.bus as u32,
				dev: node.id.dev as u32,
				func: node.id.func as u32,
				generation: node.id.generation,
				state: binding_state_wire(node.record.state),
				cause: failure_cause_wire(node.record.failure),
				attempts: node.record.attempts,
				// The driver chosen for it, or empty where nothing matched - which is a fact about
				// the machine and not an absence.
				artifact: alloc::string::String::from_utf8_lossy(node.driver_name()).into_owned(),
				rule: node.matched_rule,
				providers: self.catalogue.count_for_binding(node.id) as u32,
				resources: node.granted_resources,
				platform: node.id.platform,
				memory_used: domain.as_ref().map_or(0, |domain| domain.memory_used),
				memory_peak: domain.as_ref().map_or(0, |domain| domain.memory_peak),
				dma_used: domain.as_ref().map_or(0, |domain| domain.dma_used),
				policy,
				exemption,
				spent,
				due_ms,
			})
			.collect()
	}

	// A CONNECTION TO ONE PROVIDER, MINTED FOR THIS CONSUMER.
	//
	// The manager makes the pair, hands the SERVER end to the driver in a `CONNECT` frame and
	// answers with the client end. That direction is the whole reason this needs no reply from the
	// driver: capabilities already travel manager-to-driver for every resource a bind hands over, so
	// this is that mechanism rather than a new round trip with its own half-way failure.
	fn open(&mut self, provider: proto::system::ProviderInfo) -> Result<u64, proto::system::Error> {
		let wire: u16 = provider_kind_wire(provider.kind);
		// THE PROVIDER THIS NAMES, by the identity the manager minted - not by kind and not by
		// position. A consumer holding a stale `provider-info` names a slot that has been reused
		// and its generation is what says so.
		let Some(slot) = self.catalogue.entries.iter().position(|entry| entry.as_ref().is_some_and(|held| held.kind == wire && held.id.slot as u32 == provider.slot && held.id.generation == provider.provider_generation && held.id.binding.generation == provider.binding_generation)) else {
			return Err(proto::system::Error::NotFound);
		};
		// AND THE KIND CHECKED IS THE PUBLICATION'S, NOT THE ONE THE CALLER NAMED. The lookup above
		// already requires the two to agree - a `provider-info` whose kind does not match the entry
		// at that slot and generation finds nothing - so this reads the entry rather than the
		// request, which is what makes the subset a property of what was minted.
		let published: u16 = self.catalogue.entries[slot].as_ref().expect("the slot was just found").kind;
		if !self.scope.admits(published) {
			print(b"DeviceManager: a catalogue connection asked to open a provider of a kind it was not minted for; refused\n");
			return Err(proto::system::Error::Denied);
		}
		// A BUS IS NEVER OPENED WHOLE, whatever the connection's scope admits: an I2C or a GPIO controller's
		// connections are the ones this program mints scoped to one address or one line.
		if !driver_binding::openable(published) {
			print(b"DeviceManager: a catalogue connection asked to open a whole bus controller; refused - its connections are scoped to one address or line\n");
			return Err(proto::system::Error::Denied);
		}
		// WHAT ITS DRIVER DECLARED. A kind that admits one consumer is refused here, at the ask,
		// which is the difference between a consumer that knows and one that waits for ever.
		let (token, admits) = {
			let held = self.catalogue.entries[slot].as_ref().expect("the slot was just found");
			// The publisher's own declaration, from the entry it is RUNNING - see `Node::entry`
			// and the same read in `mint_connection`.
			let admits = self.nodes.iter().find(|node| node.id.same_function(held.id.binding) && node.id.generation == held.id.binding.generation).and_then(|node| node.entry()).and_then(|entry| entry.provides.iter().find(|&&(kind, _, _)| kind == held.kind)).map_or(1, |&(_, _, consumers)| consumers);
			(held.token, admits)
		};
		// EXISTING PLUS PROMISED, not just handed out - see `outstanding`. The branch below hands
		// out the offered channel, which is already inside this number and does not add to it.
		if self.catalogue.entries[slot].as_ref().is_some_and(|held| outstanding(held) > admits || (held.handle == 0 && held.consumers >= admits)) {
			print(b"DeviceManager: a provider was asked for one more consumer than its driver declares it admits; refused\n");
			return Err(proto::system::Error::Denied);
		}
		// THE OFFERED CHANNEL IS THE FIRST CONNECTION, AND THIS IS WHERE IT IS HANDED OUT.
		//
		// A publication carries the endpoint the driver made itself, and it sat in the entry
		// reachable only through the private `Catalogue::take` - the hand-written routing this
		// milestone exists to delete. So the PUBLIC factory could not deliver the first
		// connection for the default single-consumer provider at all: minting a second one for a
		// driver that declares it serves one is exactly what the bound above refuses, and the
		// one it may serve was being held back.
		//
		// Moved rather than duplicated, like `take`: a duplicate shares the driver's reply queue
		// with whoever holds the original, which is the failure the per-consumer factory exists
		// to prevent.
		if let Some(held) = self.catalogue.entries[slot].as_mut()
			&& held.handle != 0
		{
			let offered = held.handle;
			held.handle = 0;
			held.consumers += 1;
			return Ok(offered);
		}
		// THE BINDING THAT PUBLISHED IT has to still be the one that is bound: a `CONNECT` sent
		// on a channel whose generation has moved on is a frame the driver drops, and answering
		// with a client end nobody will ever serve is the failure this refuses instead.
		let binding = self.catalogue.entries[slot].as_ref().map(|held| held.id.binding).expect("the slot was just found");
		let Some((control, generation)) = self.nodes.iter().find(|node| node.id.same_function(binding) && node.id.generation == binding.generation).and_then(|node| node.binding.as_ref().map(|live| (live.channel, node.id.generation))) else {
			return Err(proto::system::Error::NotFound);
		};
		// NOT `channel` - that is the driver's control channel, shadowed just above. The pair.
		let Some((server, client)) = channel() else { return Err(proto::system::Error::Exhausted) };
		let mut payload = [0u8; driver_protocol::OFFER_PAYLOAD_LEN];
		payload[..2].copy_from_slice(&token.to_le_bytes());
		// THE WHOLE ENDPOINT, unattenuated: a server end with rights taken off it is one the
		// driver cannot answer on, which is the same as not sending it.
		if !send_frame(control, driver_protocol::Opcode::Connect, generation, &payload[..2], server, u32::MAX) {
			close(server);
			close(client);
			return Err(proto::system::Error::Closed);
		}
		if let Some(held) = self.catalogue.entries[slot].as_mut() {
			held.consumers += 1;
		}
		Ok(client)
	}

	fn subscribe(&mut self, kind: proto::system::ProviderKind) -> Vec<proto::system::ProviderInfo> {
		let wire: u16 = provider_kind_wire(kind);
		self.catalogue.entries.iter().filter_map(|entry| entry.as_ref()).filter(|provider| provider.kind == wire).map(|provider| proto::system::ProviderInfo { kind, bus: provider.id.binding.bus as u32, dev: provider.id.binding.dev as u32, func: provider.id.binding.func as u32, binding_generation: provider.id.binding.generation, slot: provider.id.slot as u32, provider_generation: provider.id.generation, live: true, name: alloc::string::String::from_utf8_lossy(provider.name()).into_owned().into(), platform: provider.id.binding.platform }).collect()
	}
}

// ------------------------------------------------------- the operator's four verbs
//
// DEVICEMANAGER OWNS THE DECISION; CONFIGSERVICE HOLDS THE BYTES. That division is the whole of the
// authority question here, and it is not made true by saying it: `ConfigService::set` accepts any
// key from any client holding a connection, and `CAP_CONFIG` is granted to three services today.
// Any of them could store a WELL-FORMED disable and the load-time re-check would pass it, because
// that check catches STALENESS and never asks who wrote the record.
//
// So the four verbs live on one narrow endpoint of this program's, and the key prefix they persist
// under is writable by this program alone - `ConfigService::remove` refuses anything outside it.
// Holding `CAP_CONFIG`, or holding the read-only binding snapshot, gets a component no closer. What
// becomes of a verb between being asked and being written down is `StoredPolicy`'s.

// What the operator asked, applied to one node.
struct PolicyDecision {
	outcome: proto::system::PolicyOutcome,
	// The record to write, or None. `enable` writes nothing - it REMOVES, which is a different
	// operation and the reason `ConfigService` grew one.
	store: Option<alloc::string::String>,
	remove: bool,
	// WHICH RECORD, because `disable` and `select` are two independent preferences (2026-09-03).
	//
	// Both used to write the one `device.policy.<bdf>` scalar, so each overwrote the other: a
	// selection made while a device was disabled dropped the disable at the next load, a disable
	// after a selection dropped the preference, and `enable` - which removes the disable - took any
	// selection stored in the same slot with it. The contract says both persist independently, and
	// `apply_policy`'s own comment promises a selection outlives a later disable.
	slot: PolicySlot,
}

// The two records a device's policy has. Both live under the reserved prefix `remove` is restricted
// to, so no new authority is needed for the second.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PolicySlot {
	Disable,
	Select,
}

// WHICH CANDIDATE AN ARTIFACT NAMES ON THIS NODE, through the library's narrowing rule.
//
// The names are collected onto the stack because `driver_binding::selected_candidate` takes a slice
// of them and a node's candidates are a slice of entries. A node's list is a FILTERED SUBSET of
// `DRIVER_REGISTRY`, so the registry's own length bounds it - a compile-time constant, which is what
// makes this allocation-free and gives it no failure path.
fn candidate_position(node: &Node, artifact: &[u8]) -> Option<usize> {
	let mut names: [&[u8]; DRIVER_REGISTRY.len()] = [b""; DRIVER_REGISTRY.len()];
	let count = node.candidates.len().min(DRIVER_REGISTRY.len());
	for (at, entry) in node.candidates.iter().take(count).enumerate() {
		names[at] = entry.name;
	}
	driver_binding::selected_candidate(&names[..count], artifact)
}

// Decide what a verb does to this node, WITHOUT applying it.
//
// Separated so the decision can be read on its own: what a verb means is a question about the
// binding's state, and what it costs is a question about ConfigService.
fn decide_policy(node: &Node, verb: proto::system::PolicyVerb, artifact: &str, protected: bool) -> PolicyDecision {
	use proto::system::{PolicyOutcome, PolicyVerb};
	let none = |outcome: PolicyOutcome| PolicyDecision { outcome, store: None, remove: false, slot: PolicySlot::Disable };
	// THE DEVICE THE SYSTEM VOLUME IS ON IS OUT. Its policy would live on the volume it may be needed
	// to mount, which is a dependency the wrong way round.
	if protected {
		return none(PolicyOutcome::Refused);
	}
	match verb {
		PolicyVerb::Retry => {
			// THE RULE IS THE LIBRARY'S (2026-09-02) - see `driver_binding::decide_retry`. Which
			// states admit a retry is arithmetic about a binding's lifecycle, and it lived here,
			// where no host test could reach it; what stays is the mapping onto this protocol's
			// outcomes, which is a table and not a decision.
			//
			// QUARANTINE IS OUT OF REACH OF THIS ONE, for this boot. Its resources are charged and
			// out of circulation precisely because nothing confirmed the device was quiet, and an
			// operator saying so does not make it so.
			//
			// AND THERE HAS TO BE SOMETHING TO RETRY (added 2026-08-31).
			//
			// Quarantine was the only state this refused, so `retry` was accepted on a node that is
			// ONLINE, still BINDING, in the middle of a teardown, waiting on a dependency or
			// operator-disabled - none of which is a binding that failed. On an online node it opened
			// a fresh incident, rewound the cursor and asked the loop to start a candidate for a
			// device that already has a driver running; on a disabled one it argued with the verb
			// that actually applies, which is `enable`.
			//
			// The three states where a retry means something are the ones where an attempt has ENDED
			// without a binding: `Failed`, `Backoff`, and `Unbound` with the candidates exhausted.
			// `busy` is the answer for the rest - the same "not now, and here is why" the enable path
			// gives - because the operator's next move is to look at the state rather than to try a
			// different verb.
			match driver_binding::decide_retry(node.record.state, protected) {
				// AN ACTION, NOT A STORED PREFERENCE. Nothing is written.
				driver_binding::RetryVerdict::Grant => none(PolicyOutcome::Accepted),
				driver_binding::RetryVerdict::Quarantined => none(PolicyOutcome::Quarantined),
				driver_binding::RetryVerdict::Busy => none(PolicyOutcome::Busy),
				driver_binding::RetryVerdict::Refused => none(PolicyOutcome::Refused),
			}
		}
		PolicyVerb::Enable => {
			// AN ENABLE WHILE A DISABLE'S TEARDOWN IS STILL IN FLIGHT IS BUSY. Cancelling the intent
			// would mean a device that was never observed to be disabled at all, which is worse to
			// explain than a refusal that says why.
			// AND THAT IS TRUE OF EVERY PLANNED STOP, NOT ONLY THE OPERATOR'S (corrected 2026-09-04).
			// This asked for `OperatorDisable` alone, so an `enable` on a node stopping because a
			// dependency went away was ACCEPTED - and `apply_policy` then overwrote the intent with
			// `Fault` before its `Stopping -> Unbound` move failed, which is an edge the table does
			// not have. The damage is done by then: `drain_channel` admits a `STOPPED` frame only
			// while the intent is not `Fault`, so the driver's correct answer to a stop this manager
			// asked for was REFUSED as unsolicited, and a planned dependency stop was converted into
			// a fault path that loses its `DependencyPending` landing. What the verb may remove is a
			// stored disable; it may not reach into a teardown that is already running.
			if node.record.state == BindingState::Stopping && node.stop_intent != driver_binding::StopIntent::Fault {
				return none(PolicyOutcome::Busy);
			}
			// NOT A THIRD STORED STATE: the REMOVAL of the disable record, so a device that was
			// never disabled and one that was enabled again are the same device.
			PolicyDecision { outcome: PolicyOutcome::Accepted, store: None, remove: true, slot: PolicySlot::Disable }
		}
		PolicyVerb::Disable => PolicyDecision { outcome: PolicyOutcome::Accepted, store: Some(alloc::string::String::from("disabled")), remove: false, slot: PolicySlot::Disable },
		PolicyVerb::Select => {
			// POLICY NARROWS AND NEVER WIDENS. An artifact the registry did not declare for THIS
			// device is refused rather than obeyed - the whole point of bounding a preference by the
			// candidate list is that an operator cannot name a driver the image never offered.
			if candidate_position(node, artifact.as_bytes()).is_none() {
				return none(PolicyOutcome::NotACandidate);
			}
			// AND IT APPLIES AT THE NEXT BIND, never to the binding that is running: rebinding a
			// live device because a preference changed would take a working driver away at a moment
			// nobody chose. The operator who wants that has `disable` followed by `enable`.
			let mut record = alloc::string::String::from("select=");
			record.push_str(artifact);
			PolicyDecision { outcome: PolicyOutcome::Accepted, store: Some(record), remove: false, slot: PolicySlot::Select }
		}
	}
}

// WHAT A DEVICE'S RECORDS ARE KEPT UNDER, which is its identity across boots: a PCI function's BDF, and a platform
// device's stable identity name (`platform.dt:/soc/serial@10000000`) - never its platform number, which is the
// row this boot's table happened to give it.
fn device_name(node: &Node) -> alloc::string::String {
	let mut name = alloc::string::String::new();
	if node.id.platform.is_some() {
		name.push_str("platform.");
		name.push_str(&alloc::string::String::from_utf8_lossy(node.info.platform.identity()));
		return name;
	}
	let mut number = [0u8; 20];
	for (at, part) in [node.id.bus as u64, node.id.dev as u64, node.id.func as u64].into_iter().enumerate() {
		if at > 0 {
			name.push('.');
		}
		let n = decimal(part, &mut number);
		name.push_str(core::str::from_utf8(&number[..n]).unwrap_or("0"));
	}
	name
}

// The typed state a binding state is. One mapping, in the one place the two vocabularies meet, so a
// divergence is a compile error rather than a surface quietly reporting the wrong thing.
fn binding_state_wire(state: BindingState) -> proto::system::BindingState {
	match state {
		BindingState::Unbound => proto::system::BindingState::Unbound,
		BindingState::DependencyPending => proto::system::BindingState::DependencyPending,
		BindingState::Binding => proto::system::BindingState::Binding,
		BindingState::Online => proto::system::BindingState::Online,
		BindingState::Stopping => proto::system::BindingState::Stopping,
		BindingState::Backoff => proto::system::BindingState::Backoff,
		BindingState::Failed => proto::system::BindingState::Failed,
		BindingState::Quarantined => proto::system::BindingState::Quarantined,
		BindingState::Disabled => proto::system::BindingState::Disabled,
		BindingState::Removed => proto::system::BindingState::Removed,
		BindingState::Suspended => proto::system::BindingState::Suspended,
	}
}

// The same for the cause. `None` is what a binding that has not failed says - an absent field would
// be one every reader has to guess about.
fn failure_cause_wire(cause: Option<FailureCause>) -> proto::system::FailureCause {
	match cause {
		None => proto::system::FailureCause::None,
		Some(FailureCause::DriverMissing) => proto::system::FailureCause::DriverMissing,
		Some(FailureCause::ProtocolMismatch) => proto::system::FailureCause::ProtocolMismatch,
		Some(FailureCause::ClaimRefused) => proto::system::FailureCause::ClaimRefused,
		Some(FailureCause::IommuRequired) => proto::system::FailureCause::IommuRequired,
		Some(FailureCause::ResourceExhausted) => proto::system::FailureCause::ResourceExhausted,
		Some(FailureCause::SpawnFailed) => proto::system::FailureCause::SpawnFailed,
		Some(FailureCause::HandshakeTimeout) => proto::system::FailureCause::HandshakeTimeout,
		Some(FailureCause::DriverExited) => proto::system::FailureCause::DriverExited,
		Some(FailureCause::DriverReported(_)) => proto::system::FailureCause::DriverReportedFailure,
		Some(FailureCause::TeardownUnconfirmed) => proto::system::FailureCause::TeardownUnconfirmed,
		Some(FailureCause::Hung) => proto::system::FailureCause::Hung,
		Some(FailureCause::Stopped) => proto::system::FailureCause::Stopped,
		Some(FailureCause::ConnectionRefused) => proto::system::FailureCause::ConnectionRefused,
	}
}

// The wire number the driver protocol gives a typed kind. The two sets are the same set spelled
// twice - once in the IDL for clients and once in `driver_protocol` for the wire - and this is the
// one place they meet, so a divergence is a compile error here rather than a provider nobody finds.
// The other direction, for a frame that describes a provider the catalogue holds by its wire kind.
// A kind the wire does not name cannot be in the catalogue - `publish_all` refuses one the entry
// does not declare, and the registry's kinds are these - so the fallback is unreachable and is
// `Block` rather than a panic in a supervisor.
fn provider_kind_from_wire(kind: u16) -> proto::system::ProviderKind {
	use driver_protocol::provider;
	match kind {
		provider::NET => proto::system::ProviderKind::Net,
		provider::DISPLAY => proto::system::ProviderKind::Display,
		provider::AUDIO => proto::system::ProviderKind::Audio,
		provider::INPUT => proto::system::ProviderKind::Input,
		provider::USB_BUS => proto::system::ProviderKind::UsbBus,
		provider::POINTER => proto::system::ProviderKind::Pointer,
		provider::CONSOLE_BYTES => proto::system::ProviderKind::ConsoleBytes,
		provider::LOCAL_STREAM => proto::system::ProviderKind::LocalStream,
		provider::TOUCH => proto::system::ProviderKind::Touch,
		provider::BLUETOOTH_HCI => proto::system::ProviderKind::BluetoothHci,
		provider::POWER_SOURCE => proto::system::ProviderKind::PowerSource,
		provider::FIXTURE_CONTROL => proto::system::ProviderKind::FixtureControl,
		provider::SMARTCARD_READER => proto::system::ProviderKind::SmartcardReader,
		provider::MODEM => proto::system::ProviderKind::Modem,
		provider::CAMERA => proto::system::ProviderKind::Camera,
		provider::MIDI => proto::system::ProviderKind::Midi,
		provider::PRINTER => proto::system::ProviderKind::Printer,
		provider::PTP_TRANSPORT => proto::system::ProviderKind::PtpTransport,
		provider::ADMIN_EXECUTOR => proto::system::ProviderKind::AdminExecutor,
		provider::GAMEPAD => proto::system::ProviderKind::Gamepad,
		provider::I2C_BUS => proto::system::ProviderKind::I2cBus,
		provider::GPIO_LINES => proto::system::ProviderKind::GpioLines,
		provider::TPM => proto::system::ProviderKind::Tpm,
		provider::WATCHDOG => proto::system::ProviderKind::Watchdog,
		provider::IPMI => proto::system::ProviderKind::Ipmi,
		provider::TYPEC_CONNECTOR => proto::system::ProviderKind::TypecConnector,
		provider::PLATFORM_SWITCH => proto::system::ProviderKind::PlatformSwitch,
		provider::THERMAL_ZONE => proto::system::ProviderKind::ThermalZone,
		provider::COOLING_DEVICE => proto::system::ProviderKind::CoolingDevice,
		provider::BACKLIGHT => proto::system::ProviderKind::Backlight,
		provider::AMBIENT_LIGHT => proto::system::ProviderKind::AmbientLight,
		provider::CRYPTO => proto::system::ProviderKind::Crypto,
		provider::HOST_SHARE => proto::system::ProviderKind::HostShare,
		provider::MEMORY_BALLOON => proto::system::ProviderKind::MemoryBalloon,
		provider::MEMORY_HOTPLUG => proto::system::ProviderKind::MemoryHotplug,
		_ => proto::system::ProviderKind::Block,
	}
}

fn provider_kind_wire(kind: proto::system::ProviderKind) -> u16 {
	match kind {
		proto::system::ProviderKind::Block => driver_protocol::provider::BLOCK,
		proto::system::ProviderKind::Net => driver_protocol::provider::NET,
		proto::system::ProviderKind::Display => driver_protocol::provider::DISPLAY,
		proto::system::ProviderKind::Audio => driver_protocol::provider::AUDIO,
		proto::system::ProviderKind::Input => driver_protocol::provider::INPUT,
		proto::system::ProviderKind::UsbBus => driver_protocol::provider::USB_BUS,
		proto::system::ProviderKind::Pointer => driver_protocol::provider::POINTER,
		proto::system::ProviderKind::ConsoleBytes => driver_protocol::provider::CONSOLE_BYTES,
		proto::system::ProviderKind::LocalStream => driver_protocol::provider::LOCAL_STREAM,
		proto::system::ProviderKind::Touch => driver_protocol::provider::TOUCH,
		proto::system::ProviderKind::BluetoothHci => driver_protocol::provider::BLUETOOTH_HCI,
		proto::system::ProviderKind::PowerSource => driver_protocol::provider::POWER_SOURCE,
		proto::system::ProviderKind::FixtureControl => driver_protocol::provider::FIXTURE_CONTROL,
		proto::system::ProviderKind::SmartcardReader => driver_protocol::provider::SMARTCARD_READER,
		proto::system::ProviderKind::Modem => driver_protocol::provider::MODEM,
		proto::system::ProviderKind::Camera => driver_protocol::provider::CAMERA,
		proto::system::ProviderKind::Midi => driver_protocol::provider::MIDI,
		proto::system::ProviderKind::Printer => driver_protocol::provider::PRINTER,
		proto::system::ProviderKind::PtpTransport => driver_protocol::provider::PTP_TRANSPORT,
		proto::system::ProviderKind::AdminExecutor => driver_protocol::provider::ADMIN_EXECUTOR,
		proto::system::ProviderKind::Gamepad => driver_protocol::provider::GAMEPAD,
		proto::system::ProviderKind::I2cBus => driver_protocol::provider::I2C_BUS,
		proto::system::ProviderKind::GpioLines => driver_protocol::provider::GPIO_LINES,
		proto::system::ProviderKind::Tpm => driver_protocol::provider::TPM,
		proto::system::ProviderKind::Watchdog => driver_protocol::provider::WATCHDOG,
		proto::system::ProviderKind::Ipmi => driver_protocol::provider::IPMI,
		proto::system::ProviderKind::TypecConnector => driver_protocol::provider::TYPEC_CONNECTOR,
		proto::system::ProviderKind::PlatformSwitch => driver_protocol::provider::PLATFORM_SWITCH,
		proto::system::ProviderKind::ThermalZone => driver_protocol::provider::THERMAL_ZONE,
		proto::system::ProviderKind::CoolingDevice => driver_protocol::provider::COOLING_DEVICE,
		proto::system::ProviderKind::Backlight => driver_protocol::provider::BACKLIGHT,
		proto::system::ProviderKind::AmbientLight => driver_protocol::provider::AMBIENT_LIGHT,
		proto::system::ProviderKind::Crypto => driver_protocol::provider::CRYPTO,
		proto::system::ProviderKind::HostShare => driver_protocol::provider::HOST_SHARE,
		proto::system::ProviderKind::MemoryBalloon => driver_protocol::provider::MEMORY_BALLOON,
		proto::system::ProviderKind::MemoryHotplug => driver_protocol::provider::MEMORY_HOTPLUG,
	}
}

// Answer one catalogue request. Non-blocking by construction: the caller only reaches this when the
// channel is ready, and one request is one reply.
// Answer one operator request. The endpoint is narrow by design and single-client: exactly one
// connection is minted for the operator path, so there is nothing here to multiplex.
// Answers false when the peer has gone, which is what lets the standing loop give the slot back -
// see `CatalogueClients::retire`. It returned nothing, so a policy client that exited was waited on
// for the rest of the boot exactly as a catalogue client was.
//
// AN ANSWER THAT NEEDS WHAT IS STORED IS NOT GIVEN HERE. The request is kept with the connection it came on and the
// correlation it carried, and its reply is sent on the pass that learns it - see `StoredPolicy::ask`.
fn serve_policy_once(service: u64, is_root: bool, clients: &mut CatalogueClients, nodes: &[Node], stored_policy: &mut StoredPolicy, buf: &mut [u8]) -> bool {
	// THE SAME SHAPE AS THE CATALOGUE'S, AND THE SAME FIX - see `serve_catalogue_once`. This one has
	// not been caught parking, which is not a reason to leave it able to.
	let (len, handles) = match try_recv_caps(service, buf) {
		PolledCaps::Message { len, handles } => (len, handles),
		PolledCaps::Empty => return true,
		PolledCaps::Closed => return false,
	};
	for &handle in handles.as_slice() {
		close(handle);
	}
	// THE ROOT MINTS CONNECTIONS HERE TOO. Same shape as the catalogue, and for the same reason:
	// `service_connect` is how every consumer in this tree reaches a service, and it sends the
	// reserved CONNECT opcode and WAITS. PermissionManager is the only consumer here, and it
	// asked before anything else could - so an endpoint that could not answer hung the boot.
	if len >= 2 {
		let op: u16 = u16::from_le_bytes([buf[0], buf[1]]);
		if op == HEARTBEAT_OP {
			return reply_or_retire(service, b"PONG", 0);
		}
		if op == CONNECT_OP && is_root {
			// INVENTORY, AND NEVER CONSULTED. This table is `CatalogueClients` because it is the
			// same fixed-slot shape, but the connections it holds serve the OPERATOR endpoint and
			// no catalogue operation reaches them - so the scope stored beside them is the one that
			// grants nothing, which is what a field nobody reads should hold.
			match channel_pair_for_catalogue(clients, Scope::inventory()) {
				Some(theirs) => {
					reply_or_retire(service, &[], theirs);
				}
				None => {
					reply_or_retire(service, &[], 0);
				}
			}
			return true;
		}
	}
	let mut view = PolicyView { nodes, asked: None };
	let mut reply = [0u8; 1024];
	let mut request_handles = wire::Handles::new();
	let mut reply_handles = wire::Handles::new();
	let request: Vec<u8> = buf[..len].to_vec();
	if let Some(written) = proto::system::device_policy_admin::dispatch(&mut view, &request, &mut request_handles, &mut reply, &mut reply_handles) {
		if let Some(asked) = view.asked {
			// The correlation is the four bytes after the operation, which the dispatcher has just read.
			let correlation = request.get(2..6).and_then(|bytes| bytes.try_into().ok()).map_or(0, u32::from_le_bytes);
			stored_policy.ask(service_logic::device_policy::Caller { channel: service, correlation }, asked);
			return true;
		}
		if !reply_or_retire(service, &reply[..written], 0) {
			return false;
		}
	}
	true
}

// How many clients may hold a connection to the catalogue at once.
//
// A BOUND, because a server that mints a channel per request without one is a server a client can
// exhaust. `lsdev` and the System Graph are two; the rest is headroom.
//
// THIRTY-TWO, AND EIGHT WAS ALREADY THE WHOLE BUDGET (2026-09-22). Nine manifest rows mint a
// catalogue connection today - audio, display, input, network, PermissionManager, StorageService's
// USB half, the two inventory readers and the development agent - so a boot that started all of
// them was at the ceiling with nothing left for a restart, and the log line this refusal prints was
// observed during bring-up. The services arriving above this one each need theirs, and a bound that
// a normal boot reaches is a bound that describes the image rather than protecting it.
//
// SIXTY-FOUR (2026-09-29), WITH THE MANIFEST'S OWN: the BMC service's role took the manifest's combined demand -
// every minting role, a replacement for each one a restart replaces, and the development agent's - to 34.
const MAX_CATALOGUE_CLIENTS: usize = 64;

/// How long this program may sleep while it holds a channel the kernel pushes platform events to.
///
/// ONE SECOND, IN THE TICK EVERY DEADLINE HERE IS IN. A hundred ticks is a second on this timer, and
/// a person pressing the power button cannot tell a second from none. It is a CEILING on the sleep
/// and not a poll interval: anything that wakes this loop sooner drains the channel on the way past.
const PLATFORM_POLL_TICKS: u64 = 100;

// The client connections minted from the catalogue's root, and the root itself at index 0.
//
// AND WHAT EACH OF THEM MAY REACH, BESIDE IT. A minted connection carries a kind subset, and the
// subset is the SERVER'S record of what it minted - stored here, beside the channel it was minted
// with - rather than anything the caller names in a request. See `service_logic::catalogue_scope`.
struct CatalogueClients {
	channels: [u64; MAX_CATALOGUE_CLIENTS],
	// Indexed exactly like `channels`, and moved with it by `retire`: a scope that stayed behind
	// when its channel was replaced would be the previous holder's authority handed to the next.
	scopes: [u64; MAX_CATALOGUE_CLIENTS],
	count: usize,
}

impl CatalogueClients {
	const fn new() -> Self {
		Self { channels: [0; MAX_CATALOGUE_CLIENTS], scopes: [0; MAX_CATALOGUE_CLIENTS], count: 0 }
	}

	fn live(&self) -> &[u64] {
		&self.channels[..self.count]
	}

	// What the connection in this slot may reach. A slot past the live count has no scope rather
	// than a stale one, which is what `inventory` says here.
	fn scope_at(&self, at: usize) -> Scope {
		if at >= self.count { Scope::inventory() } else { Scope::from_bits(self.scopes[at]) }
	}

	// GIVE ONE BACK. The slot is capacity for a LIVE client, not a lifetime allocation.
	//
	// This structure was append-only, and a channel whose peer has closed is PERMANENTLY READABLE -
	// that is what `Channel::is_readable` answers for a gone peer, so `recv` reports the closure
	// rather than blocking. The standing loop puts every client in its one `wait_any`, so a consumer
	// that exited left a handle that woke the loop on every pass, forever: DeviceManager spun
	// answering nothing, and the teardown and catalogue handles behind it in the wait set were
	// starved by a dead one in front. The eight slots were also spent for the life of the boot, so
	// eight consumer restarts exhausted a bound meant to describe how many may hold a connection AT
	// ONCE.
	//
	// The last live entry moves into the gap: the array is a set, the standing loop rebuilds its
	// wait set from `live()` on every pass, and nothing indexes across a call to this.
	fn retire(&mut self, at: usize) {
		if at >= self.count {
			return;
		}
		close(self.channels[at]);
		self.count -= 1;
		self.channels[at] = self.channels[self.count];
		self.channels[self.count] = 0;
		// THE SCOPE MOVES WITH THE CHANNEL. The last entry fills the gap, and a scope left where it
		// was would belong to a channel that is no longer there - so the connection that moved into
		// the slot would be checked against somebody else's subset.
		self.scopes[at] = self.scopes[self.count];
		self.scopes[self.count] = 0;
	}
}

// Answer one catalogue request on `channel`.
//
// THE ROOT MINTS CONNECTIONS AND THE CONNECTIONS CARRY REQUESTS, which is the shape every other
// multi-client server in this tree has. It was a single typed dispatch, and `service_connect` -
// which is how every consumer reaches a service here - sends the reserved CONNECT opcode and waits:
// so the first thing that ever asked for the catalogue hung the boot, because nothing answered it.
/// A REPLY THAT NEVER PARKS THIS PROGRAM. `send_blocking` waits, with no deadline, until the peer's
/// queue has room - which for a per-client connection means one client that stopped reading takes
/// the whole supervisor down with it: no catalogue, no device policy, no bus events, no teardowns
/// and no chassis events, for as long as that client lives.
///
/// A STALLED CLIENT IS A GONE CLIENT, as far as a reply is concerned. It answers `false`, the caller
/// retires the connection, and the slot goes back - which is what this loop already does with a
/// closed one, for the same reason and by the same route.
fn reply_or_retire(channel: u64, bytes: &[u8], xfer: u64) -> bool {
	matches!(try_send_outcome(channel, bytes, xfer), SendOutcome::Delivered)
}

fn serve_catalogue_once(channel: u64, is_root: bool, scope: Scope, clients: &mut CatalogueClients, catalogue: &mut Catalogue, nodes: &[Node], buf: &mut [u8]) -> bool {
	// **TAKEN, NOT WAITED FOR - SEE THE NOTE ON `supervise`.** `recv_caps_blocking` parks on ONE
	// handle with no deadline, which is a second wait in front of the one wait; the loop's own note
	// forbids that in as many words. `wait_any` says this handle is READY, so the ordinary answer is
	// a message and the empty one costs a pass - and a pass is what keeps every other handle served.
	//
	// THIS IS THE ONE THAT FIRED. Counting this loop's passes: sixteen during bring-up, the last of
	// them beside the catalogue's own "as many clients as it will hold", and then none at all -
	// through a chassis power button press sixty seconds later that the kernel had enqueued, on the
	// right object, and said so.
	let (len, handles) = match try_recv_caps(channel, buf) {
		PolledCaps::Message { len, handles } => (len, handles),
		// NOTHING THERE IS NOT A CLOSED PEER. Answering `false` would retire a live connection.
		PolledCaps::Empty => return true,
		PolledCaps::Closed => return false,
	};
	for &handle in handles.as_slice() {
		close(handle);
	}
	if len >= 2 {
		let op: u16 = u16::from_le_bytes([buf[0], buf[1]]);
		if op == HEARTBEAT_OP {
			return reply_or_retire(channel, b"PONG", 0);
		}
		if op == CONNECT_OP && is_root {
			// AN INVENTORY CONNECTION, AND THIS IS WHERE THE UNRESTRICTED ONE USED TO COME FROM.
			//
			// The reserved CONNECT opcode answered with a connection that could subscribe to every
			// kind and open any provider of any of them, because there was no way to mint a smaller
			// one. So a consumer that only ever reads the binding snapshot - `lsdev`'s service and
			// the System Graph both do - held authority over every device on the machine, and the
			// only thing standing between that authority and use was the client's own restraint.
			//
			// A KIND-SCOPED CONNECTION COMES FROM THE ADMIN ROOT, which the supervisor holds and a
			// service never does. What is left here is what this path was actually being used for:
			// the read-only inventory, which opens nothing.
			match channel_pair_for_catalogue(clients, Scope::inventory()) {
				Some(theirs) => {
					if !reply_or_retire(channel, &[], theirs) {
						close(theirs);
						clients.retire(clients.count - 1);
					}
				}
				None => {
					reply_or_retire(channel, &[], 0);
				}
			}
			return true;
		}
	}
	let request: Vec<u8> = buf[..len].to_vec();
	let mut request_handles = wire::Handles::new();
	// A SUBSCRIPTION IS NOT A CALL, and the generated dispatcher says so by answering `None` for
	// it: a stream operation replies with an ENDPOINT and then writes frames on it. Nothing
	// called this path, so `subscribe` - the milestone's Goal - could not be reached through the
	// server at all, and the `None` fell through to a reply that was never sent.
	if len >= 2 && u16::from_le_bytes([buf[0], buf[1]]) == proto::system::provider_catalogue::OP_SUBSCRIBE {
		open_subscription(channel, scope, catalogue, nodes, &request, &mut request_handles);
		return true;
	}
	let mut view = CatalogueView { catalogue, nodes, scope };
	// THE WHOLE TABLE FITS, with every row at its longest: a snapshot that did not would be answered by nothing at all,
	// and its reader would wait. On the heap - the other two operations need a fraction of a page.
	let snapshot = len >= 2 && u16::from_le_bytes([buf[0], buf[1]]) == proto::system::provider_catalogue::OP_BINDINGS;
	let mut reply: Vec<u8> = alloc::vec![0u8; if snapshot { restarts::SNAPSHOT_BYTES } else { 4096 }];
	let mut reply_handles = wire::Handles::new();
	let written = proto::system::provider_catalogue::dispatch(&mut view, &request, &mut request_handles, &mut reply, &mut reply_handles);
	if snapshot && written.is_none() {
		// NO ANSWER IS COMING, so the connection goes: its reader sees it close instead of waiting for ever.
		print(b"DeviceManager: a binding snapshot could not be answered, so its reader's connection is closed\n");
		return false;
	}
	if let Some(written) = written {
		// WITH WHATEVER THE REPLY CARRIES, and that is not a refinement (2026-08-31).
		//
		// `open` answers with a CONNECTION - a discriminant, the handle's index, and the handle
		// itself - and this sent the bytes with a zero transfer, so the index arrived and the
		// capability did not. The client decodes `take_handle` off a reply that has none and
		// answers `None`, which reads as "the catalogue did not answer" - and the operation this
		// milestone exists for could not work at all. Nothing had called it in production, so
		// nothing had found out: AudioService is the first consumer to `open`.
		if send_caps_blocking(channel, &reply[..written], reply_handles.as_slice()) {
			return true;
		}
	}
	// Failed transfers leave the handles live here, and Handles does not own them. Closing
	// an undelivered provider connection lets its driver report Disconnect and refund the
	// concurrent allowance through the same path as an ordinary consumer departure.
	for &handle in reply_handles.as_slice() {
		close(handle);
	}
	true
}

// OPEN ONE SUBSCRIPTION: the snapshot and the live stream, in one operation.
//
// The reply on the service channel carries the correlation id and the CONSUMER end; every
// `provider-info` then travels as its own framed message on the producer end, which this program
// keeps. Closing the producer is what tells a consumer the stream has ended - so it is kept for the
// life of the subscription rather than closed after the snapshot, which is the difference between
// this and a one-shot `tail`.
fn open_subscription(service: u64, scope: Scope, catalogue: &mut Catalogue, nodes: &[Node], request: &[u8], request_handles: &mut wire::Handles) {
	// THE KIND, READ FROM THE REQUEST, AND CHECKED BEFORE THE SNAPSHOT IS TAKEN. `subscribe_open`
	// hands back the snapshot rather than the argument, and a live stream has to know which kind it
	// is watching to know which frames are its own - so the kind is decoded here, from the same
	// bytes, and a kind this connection was not minted for never reaches the snapshot at all.
	//
	// A REFUSAL IS AN ANSWERED CALL WITH NO ENDPOINT IN IT. The reply carries the correlation and
	// nothing else, which the generated client reads as the `None` its callers already handle -
	// every one of them writes `unwrap_or(0)` - rather than as a call that was never answered. A
	// denied consumer that waits forever for a reply is a denial nobody can debug.
	let Some(kind) = subscribed_kind(request) else { return };
	if !scope.admits(kind) {
		// WITH THE KIND IN IT. A refusal that does not say what was refused is a line somebody has
		// to reproduce under a debugger to act on, and the number is what names the manifest row
		// that forgot a kind.
		// SIZED FOR THE WHOLE LINE. At 96 this overflowed - the two literals are 113 bytes between
		// them before a digit is written - and an index past a fixed array panics, which took
		// DeviceManager down mid-bring-up and read as a boot that stopped for no reason.
		let mut line = [0u8; 160];
		let mut n = 0;
		for byte in b"DeviceManager: a catalogue connection asked to subscribe to provider kind " {
			line[n] = *byte;
			n += 1;
		}
		let mut number = [0u8; 20];
		let digits = decimal(kind as u64, &mut number);
		line[n..n + digits].copy_from_slice(&number[..digits]);
		n += digits;
		for byte in b", which it was not minted for; refused (its subset is " {
			line[n] = *byte;
			n += 1;
		}
		// AND WHAT IT WAS MINTED FOR, BESIDE IT. Zero is the inventory connection - the one the
		// catalogue's own root answers CONNECT with - and any other number is a manifest row whose
		// kind list is missing one. The two are different mistakes in different files, and a
		// refusal that does not separate them sends the reader to the wrong one.
		let digits = decimal(scope.bits(), &mut number);
		line[n..n + digits].copy_from_slice(&number[..digits]);
		n += digits;
		for byte in b")\n" {
			line[n] = *byte;
			n += 1;
		}
		print(&line[..n]);
		let mut view = CatalogueView { catalogue, nodes, scope };
		if let Some((corr, _)) = proto::system::provider_catalogue::subscribe_open(&mut view, request, request_handles) {
			let _ = send_with_room(service, &corr.to_le_bytes(), 0);
		}
		return;
	}
	let corr: u32 = {
		let mut view = CatalogueView { catalogue, nodes, scope };
		let Some((corr, _)) = proto::system::provider_catalogue::subscribe_open(&mut view, request, request_handles) else { return };
		corr
	};
	// The consumer cannot drain until its endpoint is transferred. Size for the complete
	// snapshot plus a normal queue's worth of live events, rather than the default 64 total.
	let depth = catalogue.count_of(kind).saturating_add(64) as u64;
	let Some((producer, consumer)) = channel_with_depth(depth) else { return };
	// Queue the snapshot before releasing its endpoint: bootstrap consumers poll immediately
	// when the reply arrives. A refused registration closes the producer, so still return the
	// consumer in that case and let the caller observe the closed stream.
	let _ = catalogue.subscribe_stream(kind, producer);
	if !send_with_room(service, &corr.to_le_bytes(), consumer) {
		// A failed transfer leaves this handle ours. Closing it also makes a registered stream
		// reapable, so a caller that disappeared cannot occupy a subscriber slot.
		close(consumer);
		catalogue.reap_dead_subscribers();
	}
}

// The `provider-kind` a subscribe request names: opcode, correlation, then the kind - decoded by the
// generated reader rather than by this file knowing the encoding, which is the mistake that put four
// hand-parsed offsets in a supervisor once already.
fn subscribed_kind(request: &[u8]) -> Option<u16> {
	if request.len() < 2 + 4 {
		return None;
	}
	Some(provider_kind_wire(proto::system::ProviderKind::decode(&request[2 + 4..])?))
}

// WHAT THE DEVELOPMENT AGENT'S CONNECTION MAY REACH: the console byte streams it attaches to, and
// nothing else. It is the one consumer this program mints for itself rather than through the
// supervisor, so its subset is written here for the same reason every other one is written in a
// manifest row - beside the thing that decides it.
#[cfg(feature = "development")]
fn dev_agent_scope() -> Scope {
	Scope::of(&[provider_kind_wire(proto::system::ProviderKind::ConsoleBytes)]).unwrap_or_else(|_| Scope::inventory())
}

// Answer one request on the catalogue's ADMIN root: mint a kind-scoped consumer connection.
//
// THE SUPERVISOR IS THE ONLY CALLER, because the supervisor is the only program that knows which
// service was declared to need which kinds - that is what a manifest row is. Nothing here checks
// WHO is asking, and nothing needs to: the root is a capability, it is delivered to one service by
// the bootstrap, and a program that does not hold it cannot reach this code at all.
fn serve_catalogue_admin_once(channel: u64, clients: &mut CatalogueClients, buf: &mut [u8]) -> bool {
	let (len, handles) = match try_recv_caps(channel, buf) {
		PolledCaps::Message { len, handles } => (len, handles),
		PolledCaps::Empty => return true,
		PolledCaps::Closed => return false,
	};
	for &handle in handles.as_slice() {
		close(handle);
	}
	if len >= 2 {
		let op: u16 = u16::from_le_bytes([buf[0], buf[1]]);
		if op == HEARTBEAT_OP {
			return reply_or_retire(channel, b"PONG", 0);
		}
	}
	let request: Vec<u8> = buf[..len].to_vec();
	let mut request_handles = wire::Handles::new();
	let mut view = CatalogueAdminView { clients };
	let mut reply = [0u8; 256];
	let mut reply_handles = wire::Handles::new();
	if let Some(written) = proto::system::provider_catalogue_admin::dispatch(&mut view, &request, &mut request_handles, &mut reply, &mut reply_handles)
		&& send_caps_blocking(channel, &reply[..written], reply_handles.as_slice())
	{
		return true;
	}
	// An undelivered reply leaves the minted connection live here and unreachable by anybody, so it
	// is closed and its slot given back rather than held for the life of the boot.
	for &handle in reply_handles.as_slice() {
		close(handle);
		if clients.count > 0 {
			clients.retire(clients.count - 1);
		}
	}
	true
}

// The admin root's view: the client table, and nothing else. It holds no catalogue and no nodes
// because minting is not a question about what is published.
struct CatalogueAdminView<'a> {
	clients: &'a mut CatalogueClients,
}

impl proto::system::provider_catalogue_admin::Service for CatalogueAdminView<'_> {
	fn open_consumer(&mut self, kinds: Vec<proto::system::ProviderKind>) -> Result<u64, proto::system::Error> {
		let wire: Vec<u16> = kinds.iter().map(|kind| provider_kind_wire(*kind)).collect();
		// THE SUBSET IS VALIDATED WHERE IT IS MINTED AND NOT WHERE IT IS USED. An empty set is a
		// declaration error - see `catalogue_scope::Refusal::EmptySet` - and answering it with a
		// channel that refuses every request would turn it into a consumer that appears to be up.
		let scope = match Scope::of(&wire) {
			Ok(scope) => scope,
			Err(_) => {
				print(b"DeviceManager: a catalogue consumer was asked for with a kind set this vocabulary cannot express; refused\n");
				return Err(proto::system::Error::Invalid);
			}
		};
		match channel_pair_for_catalogue(self.clients, scope) {
			Some(theirs) => Ok(theirs),
			None => Err(proto::system::Error::Exhausted),
		}
	}
}

// Mint one client connection with the scope it may reach, keeping the server end. None once the
// bound is reached, which the caller answers with a zero handle rather than by growing.
fn channel_pair_for_catalogue(clients: &mut CatalogueClients, scope: Scope) -> Option<u64> {
	if clients.count >= MAX_CATALOGUE_CLIENTS {
		print(b"DeviceManager: the provider catalogue has as many clients as it will hold; refusing another\n");
		return None;
	}
	let (mine, theirs) = channel()?;
	clients.channels[clients.count] = mine;
	// BEFORE THE COUNT MOVES, so a slot is never live with the previous holder's scope in it.
	clients.scopes[clients.count] = scope.bits();
	clients.count += 1;
	Some(theirs)
}

// What the claim's state says a bind may do right now.
enum ClaimReadiness {
	// Observed `Free`. Bind.
	Bindable,
	// `Releasing`, and its deadline has not passed. Come back; do NOT acquire.
	WaitAndSeeAgain,
	// Nothing further will happen on this node.
	Terminal(FailureCause),
}

// Read the claim before binding, and answer what may be done about it.
//
// | state read | what this answers |
// | `Free` | bind normally |
// | `Releasing` | come back, bounded by the claim's OWN deadline - which the kernel minted at the release, because the manager that would have supplied one may be the one that died |
// | `Releasing` still, at that deadline | do NOT acquire: `Quarantined` with `teardown-unconfirmed`, which is the conservative answer and the true one - nothing observed the device go quiet |
// | `Quarantined` | adopt it; it is already terminal |
// | `Claimed` | an invariant violation, reported as one - a correct `domain_kill` cannot leave it here, and a manager that quietly rebound over it would be handing out a device somebody still holds |
fn observe_claim(node: &mut Node, device_privilege: u64, driver_name: &[u8]) -> ClaimReadiness {
	// The claim syscall retains final authority when the advisory snapshot is unavailable.
	let Some(snapshot) = device_claim_snapshot(node.index, device_privilege) else {
		return ClaimReadiness::Bindable;
	};
	observe_claim_snapshot(node, &snapshot, driver_name)
}

// Adopt the same kernel facts before acquisition and after an acquisition that returned no grant.
fn observe_claim_snapshot(node: &mut Node, snapshot: &abi::DeviceClaimSnapshot, driver_name: &[u8]) -> ClaimReadiness {
	// WHAT THE CLAIM ALREADY HOLDS, ADOPTED. `granted_resources` counts the RESOURCE frames this
	// manager sent during the CURRENT bind, so a node reconstructed by a NEW manager - which is
	// the case M6 is about - started at zero and reported a binding charged with nothing while
	// the kernel held its MMIO window, its vectors and its IOMMU grants. The kernel counts them
	// from its own records; this is the manager taking the count it did not make.
	let held = snapshot.mmio_windows + snapshot.irq_vectors + snapshot.iommu_grants;
	if held > node.granted_resources {
		node.granted_resources = held;
	}
	// AND A QUARANTINED GRANT IS SAID OUT LOUD, because it is the one holding a reconstructed
	// node cannot act on. `iommu_grants` counts live and quarantined mappings together - a
	// quarantined one is charged exactly like a live one - so a manager adopting a binding could
	// see a charge and not that part of it is out of circulation for the life of the boot.
	if snapshot.iommu_quarantined > 0 {
		print(b"DeviceManager: ");
		print_driver_name(driver_name);
		print(b" holds an IOMMU mapping the device never confirmed it stopped resolving; that address space stays out of circulation for this boot\n");
	}
	match snapshot.state {
		CLAIM_STATE_FREE => ClaimReadiness::Bindable,
		CLAIM_STATE_RELEASING => {
			// The kernel latches the deadline itself, inside the same read - so a `Releasing`
			// that comes back here still has time left, and one that ran out came back
			// `Quarantined` instead. There is no arithmetic to repeat and no second authority.
			print(b"DeviceManager: ");
			print_driver_name(driver_name);
			print(b"'s device is still being torn down by whoever held it last; not acquiring it yet\n");
			ClaimReadiness::WaitAndSeeAgain
		}
		CLAIM_STATE_QUARANTINED => {
			print(b"DeviceManager: ");
			print_driver_name(driver_name);
			print(b"'s device is quarantined - nothing observed it go quiet, and it is not claimed again this boot\n");
			// ADOPTED, AND THE MOVE IS CHECKED. This was `move_to(..)` with the result discarded,
			// and the edge did not exist - so the refusal was silent and `give_up` then recorded
			// `Failed` for an attempt that had taken no claim. `Binding -> Quarantined` is now in
			// the table, and a refusal here would be a bug worth seeing rather than a state
			// quietly replaced by a worse description of it.
			if node.record.state != BindingState::Quarantined && !node.record.move_to(BindingState::Quarantined, Some(FailureCause::TeardownUnconfirmed)) {
				print(b"DeviceManager: the binding record refused to adopt the device's quarantine\n");
			}
			node.record.generation = snapshot.generation;
			node.id = node.id.rebound(snapshot.generation);
			ClaimReadiness::Terminal(FailureCause::TeardownUnconfirmed)
		}
		// A CORRECT `domain_kill` CANNOT LEAVE IT HERE. Reported as the invariant violation it
		// is rather than bound over: a manager that quietly rebound would be handing out a
		// device somebody still holds.
		_ => {
			print(b"DeviceManager: ");
			print_driver_name(driver_name);
			print(b"'s device reads as CLAIMED and this manager holds no claim on it - that is an invariant violation, not a device to rebind over\n");
			ClaimReadiness::Terminal(FailureCause::ClaimRefused)
		}
	}
}

// STOP EVERY BOUND DRIVER, DEPENDENTS FIRST.
//
// A CONTROLLER BEING STOPPED STOPS ITS CHILDREN FIRST, which here means: a node that REQUIRES a
// provider kind goes down before whatever publishes that kind. Stopping the provider first would
// leave its consumer holding a channel whose server has gone, mid-request, and then ask it politely
// to finish - which is the forced path with a courteous name.
//
// NOT BUS REMOVAL. The scan runs once and no removal event exists, so the only ways a controller
// goes away are a shutdown and a teardown, and both are asked for from inside.
// HOW FAR EACH NODE STANDS FROM A LEAF PROVIDER, following the kinds it requires to the nodes that
// publish them.
//
// REVERSE DEPENDENCY ORDER IS DEPTH AND NOT A COUNT. Ordering by how many direct requirements a node
// declares holds only for chains one deep: in A requires a kind B provides, and B requires a kind C
// provides, A and B BOTH declare one requirement, their tie falls to enumeration order, and B can be
// stopped before its own dependent A. The manifest validator accepts such chains - it refuses cycles
// and orphans - so this is an ordinary supported registry, not an exotic one.
//
// A cycle cannot appear (refused at registry-build time), so the relaxation terminates; `nodes.len()`
// passes is the worst case for a chain that happens to be enumerated backwards, and every pass is
// over a handful of entries.
//
// THE ENTRY EACH NODE IS RUNNING, not the cursor - see `Node::entry`. Reading the cursor builds the
// graph out of whichever candidate an operator had SELECTED for the next bind, so a `select` on a
// device that stays online could order a teardown by a driver that is not running.
//
// SHARED, because two callers order by this rule and the milestone states it once: the shutdown, and
// the dependency-lost stop that has to take dependents down before what they depend on.
fn dependency_depths(nodes: &[Node]) -> Vec<usize> {
	let mut depth: Vec<usize> = alloc::vec![0; nodes.len()];
	for _ in 0..nodes.len() {
		let mut moved = false;
		for at in 0..nodes.len() {
			let mut want = 0usize;
			// A CHILD STANDS ONE LEVEL ABOVE EACH CONTROLLER ITS CONNECTIONS ARE ON.
			for need in &nodes[at].needs {
				for other in 0..nodes.len() {
					if other != at && nodes[other].id.same_function(need.controller) {
						want = want.max(depth[other] + 1);
					}
				}
			}
			let Some(entry) = nodes[at].entry() else {
				if want != depth[at] {
					depth[at] = want;
					moved = true;
				}
				continue;
			};
			for kind in entry.requires {
				// Whoever publishes that kind: this node stands one level above the deepest of them.
				// A requirement nothing in this image provides cannot occur - the manifest validator
				// refuses it - and if it somehow did, it contributes nothing, which leaves the node a
				// leaf rather than inventing a level for it.
				for other in 0..nodes.len() {
					if other == at {
						continue;
					}
					// The same rule on the PROVIDER side: who publishes a kind is a fact about the
					// driver that is running, not about the one selected next.
					let Some(provider) = nodes[other].entry() else { continue };
					if provider.provides.iter().any(|(declared, _, _)| declared == kind) {
						want = want.max(depth[other] + 1);
					}
				}
			}
			if want != depth[at] {
				depth[at] = want;
				moved = true;
			}
		}
		if !moved {
			break;
		}
	}
	depth
}

fn stop_all(nodes: &mut [Node], catalogue: &mut Catalogue, intent: driver_binding::StopIntent, buf: &mut [u8]) {
	catalogue.close_subscriptions();
	// One overall stop allowance plus one teardown allowance. Per-node deadlines can
	// shorten this bound, but a large boot window or many devices cannot multiply it.
	let deadline = clock().saturating_add(driver_protocol::MAX_HEARTBEAT_DEADLINE as u64 + TEARDOWN_FALLBACK_TICKS);
	let depth = dependency_depths(nodes);
	let mut order: Vec<usize> = (0..nodes.len()).collect();
	order.sort_by_key(|&at| (core::cmp::Reverse(depth[at]), at));
	for at in order {
		let node = &mut nodes[at];
		let step = driver_binding::shutdown_step(node.record.state, node.binding.is_some(), node.teardown.is_some());
		if step == driver_binding::ShutdownStep::Nothing {
			continue;
		}
		if step == driver_binding::ShutdownStep::AskItToStop {
			node.stop_intent = intent;
			catalogue.withdraw_binding(node.id);
			if !node.record.move_to(BindingState::Stopping, None) {
				print(b"DeviceManager: refused the transition for a shutdown stop\n");
			}
			node.stop_deadline = clock().saturating_add(driver_protocol::MAX_HEARTBEAT_DEADLINE as u64).min(deadline);
			if node.binding.is_some() && !send_stop(node) {
				node.push(BindingEvent::Closed { generation: node.id.generation });
			}
		}
		settle_shutdown_node(node, catalogue, buf, deadline);
	}
	print(b"DeviceManager: every shutdown teardown classified\n");
}

// Drive the same queue and Pending ledger used by normal supervision, including a stop or
// teardown that was already in flight. A ready index of zero is the first handle, not timeout.
fn settle_shutdown_node(node: &mut Node, catalogue: &mut Catalogue, buf: &mut [u8], deadline: u64) {
	let name = node.driver_name();
	// THE EARLIER OF THE TWO BOUNDS, BEFORE THE FIRST FRAME IS READ, so one that came between them is judged by the bound
	// this shutdown has and not by the longer one the stop was opened with. A binding with no bound of its own has the
	// shutdown's.
	if node.binding.is_some() {
		node.stop_deadline = if node.stop_deadline == 0 { deadline } else { node.stop_deadline.min(deadline) };
	}
	loop {
		let now = clock();
		if let Some(teardown) = node.teardown.as_mut() {
			teardown.deadline = teardown.deadline.min(deadline);
			// Read ready confirmations before classifying expiry, including an already-ready
			// process when shutdown reaches the final node at its overall deadline.
			let (process, claim) = (teardown.pending.process, teardown.pending.claim);
			if process != 0 && wait(process, now.max(1)) == 0 {
				node.push(BindingEvent::Exited { generation: node.id.generation });
			}
			if claim != 0 {
				if let Ok(info) = device_claim_info(claim) {
					if info.settled != 0 {
						node.push(BindingEvent::ClaimSettled { generation: node.id.generation, state: info.state });
					}
				}
			}
		} else {
			drain_channel(node, buf);
		}
		let _ = advance(node, name, catalogue);
		if node.binding.is_none() && node.teardown.is_none() {
			return;
		}
		if let Some(teardown) = &node.teardown {
			let mut handles = [0; 2];
			let mut count = 0;
			if teardown.pending.process != 0 && !teardown.pending.exited {
				handles[count] = teardown.pending.process;
				count += 1;
			}
			if teardown.pending.claim != 0 && teardown.pending.state.is_none() {
				handles[count] = teardown.pending.claim;
				count += 1;
			}
			if count != 0 {
				wait_any(&handles[..count], teardown.deadline.min(deadline));
			}
			continue;
		}
		// WHAT IS LEFT ON THE CHANNEL FIRST. A pass that stopped short proved nothing, and the slice is judged by what the
		// next one finds.
		if node.exchange.unfinished {
			continue;
		}
		// THE BOUND ENDS THE WAIT AND NOT THE STOP: whether the driver was silent until then is for the pass above to say.
		if let Some(binding) = &node.binding {
			let handles = [binding.channel, node.awaited_process()];
			let count: usize = if handles[1] == 0 { 1 } else { 2 };
			if wait_any(&handles[..count], node.stop_deadline) == 1 {
				node_woke(node, WAIT_EXIT, handles[1], buf);
			}
		}
	}
}

// PING WHAT IS DUE, AND DECLARE WEDGED WHAT DID NOT ANSWER.
//
// Called from the stand loop's every pass, whether it woke on a channel or on the deadline: an
// expiry that only fires when nothing else happens is a watchdog a busy machine switches off.
//
// Answers the soonest tick any supervised node needs the wait back at, or 0 for "nothing to wake
// for" - which the wait reads as no timeout, correctly, because there is then nothing to time out.
fn tick_heartbeats(nodes: &mut [Node], buf: &mut [u8]) -> u64 {
	let mut soonest: u64 = 0;
	for node in nodes.iter_mut() {
		// THE ANSWER IS READ WHERE THE QUESTION IS ASKED.
		//
		// A node that is already `Online` is not in the bring-up wait set - that set is for
		// bindings in flight - so nothing was reading its channel, and its `PONG` sat there
		// unread while the manager decided it had not answered. Every driver in the machine was
		// declared wedged at sequence 1, which is the shape of a supervisor listening on the
		// wrong end rather than of a driver that stopped.
		//
		// AND THE DRAIN IS NOT GATED ON `Online`, WHICH IT WAS - the same mistake, one state
		// along (fixed 2026-09-02). An operator's disable moves the node to `Stopping` and THEN
		// asks the driver to stop, so from the moment the question is asked the node is no
		// longer `Online` and nothing read its channel again. The `STOPPED` frame the driver
		// sends in answer sat there unread for ever: the node stayed `Stopping`, no rollback
		// ran, the claim's resources stayed charged, and the device could never be enabled
		// again. Measured on a live machine - `state=stopping, resources=2` for as long as it
		// was watched - and it means no operator disable had ever completed. `beat.supervised()`
		// gated it too, and for the same reason it must not: a driver that answers `STOPPED` is
		// answering whether or not anything is asking it for a heartbeat.
		//
		// So the CHANNEL is read whenever there is a binding to read from, and only the
		// HEARTBEAT below is gated on the state that heartbeats belong to.
		if node.binding.is_some() {
			drain_channel(node, buf);
		}
		let now: u64 = clock();
		if !node.beat.supervised() || node.record.state != BindingState::Online {
			continue;
		}
		let Some(binding) = &node.binding else { continue };
		let (channel, generation): (u64, u64) = (binding.channel, node.id.generation);
		match node.beat.tick(now) {
			driver_binding::Beat::Idle => {}
			// NOT ANSWERED INSIDE THE DEADLINE ITS ENTRY DECLARED. Queued as an event so it
			// runs through the same state machine as a crash - the teardown is the same
			// transaction and the same counter, and only the reason differs.
			driver_binding::Beat::Wedged => {
				if node.push(BindingEvent::Wedged { generation }) {
					node.beat.expiry_queued();
				}
			}
			driver_binding::Beat::Ask(sequence) => {
				let mut payload = [0u8; driver_protocol::SEQUENCE_PAYLOAD_LEN];
				driver_protocol::encode_sequence(sequence, &mut payload);
				// THE PING DOES NOT WAIT FOR ROOM (2026-10-06). It went out through `send_with_room`, whose second
				// is right for a frame that must arrive and wrong for this one: a driver that has stopped reading
				// has its queue full of the pings it never answered - sixty-four, the channel's depth, sixty-four
				// periods after it stopped - and from then on EVERY PASS waited out that second for it, so every
				// other driver's answer was read after its own deadline. Measured with one virtio-input driver
				// parked in a send: every other driver marked suspect, "stopped answering" and "answered a ping
				// nobody asked" for each of them every second, for as long as the one stayed parked. A full
				// queue is that driver's silence and not a reason to wait: the ping counts as asked, its deadline
				// runs, and it is marked exactly as it would be for a ping it read and did not answer.
				//
				// ASKED ALL THE SAME, AND NOT DELIVERED, WHICH IS KEPT APART: nothing that driver says can be the answer to
				// a ping it was never sent, so a stalled one leaves no tick for a `PONG` to be measured from.
				let sent: u64 = clock();
				match offer_frame(channel, driver_protocol::Opcode::Ping, generation, &payload) {
					SendOutcome::Delivered => node.beat.asked(now, Some(sent)),
					SendOutcome::Stalled => node.beat.asked(now, None),
					// The channel is gone, which is a driver that ended rather than one that is
					// slow. The exit event will arrive on its own; this only stops asking.
					SendOutcome::Failed => node.beat.unsendable(now),
				}
			}
		}
		let wake = node.beat.wake_at();
		if wake != 0 && (soonest == 0 || wake < soonest) {
			soonest = wake;
		}
	}
	soonest
}

// WHAT IS PUBLISHED, COUNTED PER KIND.
//
// The four named locals could report up to four block providers and had no way to say there were
// five. This counts what the catalogue holds, so a machine with more disks than the old code had
// variables says so instead of quietly binding the ones that fit.
fn report_catalogue(catalogue: &Catalogue, phase: &[u8]) {
	let mut line = [0u8; 96];
	let mut at: usize = 0;
	for (label, kind) in [
		(b"block".as_slice(), driver_protocol::provider::BLOCK),
		(b"net", driver_protocol::provider::NET),
		(b"display", driver_protocol::provider::DISPLAY),
		(b"audio", driver_protocol::provider::AUDIO),
		(b"input", driver_protocol::provider::INPUT),
		(b"usb-bus", driver_protocol::provider::USB_BUS),
		// THE TWO THAT WERE MISSING, and the omission is what this loop exists to stop: the line
		// says what is published, so a kind it does not list reads as a kind nothing published. A
		// multiport virtio-serial device publishes one byte stream per open generic port, and the
		// pointer has been published since xHCI grew one.
		(b"pointer", driver_protocol::provider::POINTER),
		(b"console-bytes", driver_protocol::provider::CONSOLE_BYTES),
		(b"local-stream", driver_protocol::provider::LOCAL_STREAM),
	] {
		let count = catalogue.count_of(kind);
		if count == 0 || at + label.len() + 4 >= line.len() {
			continue;
		}
		if at > 0 {
			line[at] = b',';
			line[at + 1] = b' ';
			at += 2;
		}
		line[at] = b'0' + (count.min(9) as u8);
		line[at + 1] = b' ';
		at += 2;
		line[at..at + label.len()].copy_from_slice(label);
		at += label.len();
	}
	if at == 0 {
		return;
	}
	// WHICH BRING-UP THIS IS. Both phases report, and the line was the same string for both -
	// so a machine whose second phase publishes nothing new printed one fact twice with nothing
	// saying they were different moments.
	print(b"DeviceManager: providers published ");
	print(phase);
	print(b" - ");
	print(&line[..at]);
	print(b"\n");
}

// Say where the system volume is, so a log answers which device refuses policy and why.
fn report_system_root(root: driver_binding::SystemRoot) {
	match root {
		driver_binding::SystemRoot::Unknown => print(b"DeviceManager: the message naming the system volume's disk names none; every device that may hold it stays protected\n"),
		driver_binding::SystemRoot::Memory => print(b"DeviceManager: the system volume is in memory; no disk is protected\n"),
		driver_binding::SystemRoot::Disk(id) => {
			let mut number = [0u8; 20];
			let mut place: Vec<u8> = Vec::new();
			if let Some(platform) = id.platform {
				let n = decimal(platform as u64, &mut number);
				place.extend_from_slice(b"platform device ");
				place.extend_from_slice(&number[..n]);
			} else {
				for (at, part) in [id.bus, id.dev, id.func].into_iter().enumerate() {
					if at > 0 {
						place.push(b'.');
					}
					let n = decimal(part as u64, &mut number);
					place.extend_from_slice(&number[..n]);
				}
			}
			say_line(&[b"the system volume is on ", &place, b"; that device refuses policy"]);
		}
	}
}

// Print a one-line summary of how many devices are online (their driver bound and
// reported in) out of those with a driver to bind - the device-state DeviceManager
// tracks. Devices with no userspace driver yet stay unknown and are not counted.
fn report_state(state: &[u8]) {
	let mut online: u32 = 0;
	let mut tracked: u32 = 0;
	let mut unbound: u32 = 0;
	let mut missing: u32 = 0;
	for &s in state {
		match s {
			STATE_UNKNOWN => {}
			STATE_UNBOUND => unbound += 1,
			STATE_DRIVER_MISSING => {
				missing += 1;
				tracked += 1;
			}
			STATE_ONLINE => {
				online += 1;
				tracked += 1;
			}
			_ => tracked += 1,
		}
	}
	print(b"DeviceManager: ");
	print_count(online);
	print(b" of ");
	print_count(tracked);
	print(b" device(s) online");
	// SAID, not counted into the same number. An unsupported device is not a failure and a
	// missing artifact is not an unsupported device; folding either into "online out of
	// tracked" is what made both invisible.
	if unbound > 0 {
		print(b", ");
		print_count(unbound);
		print(b" unbound");
	}
	if missing > 0 {
		print(b", ");
		print_count(missing);
		print(b" driver-missing");
	}
	print(b"\n");
}

// Print a small non-negative count in decimal (one or two digits suffice for the
// handful of devices QEMU exposes).
fn print_count(n: u32) {
	if n >= 10 {
		print(&[b'0' + (n / 10) as u8]);
	}
	print(&[b'0' + (n % 10) as u8]);
}

// THE DRIVER REGISTRY, generated from the manifest. See `build.rs`.
//
// It replaces `driver_for(&DeviceInfo)`, which was seven `match` arms of virtio type numbers plus
// one hardcoded PCI address for the development console - driver selection written in Rust rather
// than declared, so adding a driver meant editing this file, and nothing could check that the
// image's drivers and the code's list agreed. `system-manifest` refuses a duplicate identity, an
// ambiguous equal-priority match, an empty rule set, a rule naming something discovery cannot
// answer, and a driver pinned into `init.pkg` that provides no disk, all before this table is emitted.

// ONE RULE IS A CONJUNCTION: every predicate that is present must hold, and `None` means "do not
// ask" rather than "must be absent". A driver's rule list is the disjunction.
//
// Both halves are needed and the tree proved it: the development console is selected by its virtio
// type AND its pinned address, which a set of single-question rules could only OR together - and
// OR-ing them would bind any device at that address to the console driver.
#[derive(Clone, Copy)]
struct Address {
	bus: u8,
	dev: u8,
	func: u8,
}

#[derive(Clone, Copy)]
struct Rule {
	// THE TRANSPORT AND THE VIRTIO TYPE, which cite one specification between them. It was a single
	// `device_type`, and that conflated the virtio specification's own numbers with a LiberSystem
	// constant invented for the xHCI row - so a rule could not say "a virtio-pci function whose
	// virtio type is 1" and had to say "device type 1" instead.
	transport: Option<u8>,
	virtio_type: Option<u32>,
	// The standards identity, which discovery now carries. It was declarable and never satisfied
	// while `DeviceInfo` had no class byte; the kernel had resolved all three for every function
	// since the first PCI scan and kept them for `lspci` alone.
	pci_class: Option<u8>,
	pci_subclass: Option<u8>,
	pci_interface: Option<u8>,
	// The part. Never a rule on its own - `system-manifest` refuses one - only a narrowing on a rule
	// that already names what the device IS.
	pci_vendor: Option<u16>,
	pci_product: Option<u16>,
	pci_address: Option<Address>,
	// The one id a platform rule names.
	platform: Option<driver_binding::PlatformId>,
}

impl Rule {
	// THE DECISION ITSELF IS `driver_binding::Match`, which is host-tested. This is the conversion
	// from the generated registry's shape to it and nothing more: a second copy of the predicate
	// here would be a second thing to keep in step, and the one that is not tested is the one that
	// drifts. See the note beside `Match` for why the conjunction could not be checked before.
	fn matches(self, info: &DeviceInfo) -> bool {
		self.as_match().matches(&discovered(info))
	}

	fn as_match(self) -> driver_binding::Match {
		driver_binding::Match { transport: self.transport, virtio_type: self.virtio_type, class: self.pci_class, subclass: self.pci_subclass, prog_if: self.pci_interface, vendor: self.pci_vendor, product: self.pci_product, address: self.pci_address.map(|address| (address.bus, address.dev, address.func)), platform: self.platform }
	}
}

// WHAT THE MATCHER READS OF A ROW: a PCI function's identity, or the ids a platform device answers to.
fn discovered(info: &DeviceInfo) -> driver_binding::Discovered {
	let mut found = driver_binding::Discovered { transport: info.transport, virtio_type: info.device_type, class: info.class, subclass: info.subclass, prog_if: info.prog_if, vendor: info.vendor, product: info.product, bus: info.bus, dev: info.dev, func: info.func, ..driver_binding::Discovered::default() };
	for id in info.platform.match_ids() {
		found.add_platform_id(id.kind, id.text());
	}
	found
}

struct Entry {
	name: &'static [u8],
	// The staged file, which is what the loader asks for - not derived from the name, because the
	// two differ for a pinned driver and deriving it is how they drift.
	artifact: &'static [u8],
	// WHETHER IT IS IN `init.pkg`: such a driver binds in phase one, because the system volume may be on
	// a disk it provides, and everything else waits for that volume. A fact about the driver - what an
	// operator may do to one device is `SystemRoot`'s.
	bootstrap: bool,
	// How specific the match is, as a rank: generic 0, exact 1, quirk 2. Only compared, never
	// named - the names are the manifest's and `system-manifest` is what checks them.
	priority: u8,
	// The provider kinds this entry needs published before it can bind. A driver launched without
	// them is not one that failed - it is one that was tried too early.
	requires: &'static [u16],
	// Which kinds it may publish and at most how many. A BOUND, so a driver cannot publish a kind
	// it never declared: a compromised one advertising itself as a disk is what this closes.
	// `system-manifest` refuses a requirement nothing produces and a cycle, at registry-build time.
	// Kind, at most how many of them, and HOW MANY CONSUMERS ONE ADMITS. The third is what a
	// per-consumer connection needs: a kind that admits one says so here, and the second `open` is
	// refused rather than handed an endpoint nobody serves.
	provides: &'static [(u16, u16, u16)],
	// How long this driver may take to answer a `PING`, in ticks. `None` is "not heartbeat-
	// supervised", which is the honest state for a driver that stands on its channel and does
	// nothing else - and the registry refuses 0, because `wait_any` reads that as no timeout at all.
	heartbeat_deadline: Option<u32>,
	// How long this driver may take to answer `SUSPEND` and `RESUME`, in ticks before the port's scale. `None` is a
	// driver that does not carry the sleep exchange, and while one of its bindings is online every sleep is refused
	// before anything is frozen, naming it.
	suspend_deadline: Option<u32>,
	rules: &'static [Rule],
}

include!(concat!(env!("OUT_DIR"), "/driver_registry.rs"));

// The registry entry that binds `info`, or None when nothing in the image does.
//
// EVERY candidate is collected and the most specific wins, rather than the first that matches -
// "never choose by enumeration order" is the milestone's rule and a first-match loop is exactly
// that. A tie cannot happen: `system-manifest` refuses two entries whose rules overlap at one
// priority, which is decidable because the rule set is closed. The assertion here is what keeps
// that proof honest if the check is ever weakened.
fn registry_entry(info: &DeviceInfo) -> Option<&'static Entry> {
	registry_candidates(info).first().copied()
}

// Every entry that matches `info`, most specific first.
//
// The ORDER is the arbitration and the LIST is the fallback. A bind that fails may try the next
// compatible candidate - but only after the first attempt's resources are gone, which the caller
// enforces by unmapping and closing before it comes back here. Trying them in parallel, or trying
// the next while the first still holds the device, is how two drivers come to own one controller.
//
// Nothing is launched to find out whether it fits: the choice is made from metadata alone, which is
// the item's "probe metadata before process creation rather than launching every possible driver to
// see which one succeeds".
//
// A tie is refused rather than broken. `system-manifest` proves at registry-build time that two
// entries cannot overlap at one priority, so this cannot fire - and it stays here because a proof
// that nothing checks is a comment.
fn registry_candidates(info: &DeviceInfo) -> Vec<&'static Entry> {
	// A PLATFORM DEVICE THAT IS NOT CLAIMABLE HAS NO CANDIDATE, whatever a rule would say of its ids: the kernel
	// drives it, the firmware owns it, or it is a reservation and no device at all. Listed, never bound - and
	// never attempted, since the kernel refuses the claim by name and an attempt would be an incident for a
	// device nothing was ever going to drive.
	if info.platform.kind == ROW_KIND_PLATFORM && info.platform.state != PLATFORM_STATE_CLAIMABLE {
		return Vec::new();
	}
	let mut candidates: Vec<&'static Entry> = DRIVER_REGISTRY.iter().filter(|entry| entry.rules.iter().any(|rule| rule.matches(info))).collect();
	candidates.sort_by(|left, right| right.priority.cmp(&left.priority));
	for pair in candidates.windows(2) {
		if pair[0].priority == pair[1].priority {
			print(b"DeviceManager: two registry entries match one device at the same priority; leaving it unbound\n");
			return Vec::new();
		}
	}
	candidates
}
