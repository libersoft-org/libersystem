#![no_std]
#![no_main]
#![cfg_attr(target_arch = "x86_64", feature(abi_x86_interrupt))]
// `Arc::try_new`, for `heap::try_arc`. Almost every kernel object is an `Arc` and almost every one
// of them is built on a syscall path, so "an allocation ring 3 can trigger must be able to refuse"
// is not a rule this kernel can keep without it.
#![feature(allocator_api)]
#![cfg_attr(test, feature(custom_test_frameworks))]
#![cfg_attr(test, test_runner(crate::tests::test_runner))]
#![cfg_attr(test, reexport_test_harness_main = "test_main")]

extern crate alloc;

mod arch;
mod console;
mod console_input;
mod declared;
mod device;
mod dma_policy;
mod elf;
// The machine's entropy pool, and who is allowed to add to it. See the module.
mod entropy;
mod extable;
mod fault;
mod firmware;
#[cfg(test)]
mod graph;
mod idle;
mod iommu;
mod loader;
mod mem;
mod memlayout;
mod object;
mod panic;
mod pkg;
// The frame account's record buffer: attached only on a `development-trace` boot. See the module.
mod perf;
// Fixed-hardware platform events (the power button), and the channel they are delivered on.
mod platform_event;
mod power;
mod processor;
mod product;
mod sched;
mod sleep;
mod smp;
mod sync;
mod syscall;
#[cfg(test)]
mod tests;

use core::sync::atomic::{AtomicPtr, Ordering};

use bootproto::BootInfo;

// The boot information the loader hands the kernel: the memory map, HHDM offset,
// framebuffer, loaded packages, and ACPI RSDP. Published once at kmain entry and
// read-only afterwards, so the boot-time init steps reach it without threading a
// pointer through every call.
static BOOT_INFO: AtomicPtr<BootInfo> = AtomicPtr::new(core::ptr::null_mut());

// The published BootInfo. Only valid after kmain has stored the loader's pointer.
pub(crate) fn boot_info() -> &'static BootInfo {
	let ptr = BOOT_INFO.load(Ordering::Acquire);
	debug_assert!(!ptr.is_null(), "boot info read before it was published");
	unsafe { &*ptr }
}

// Publish a kernel-constructed BootInfo. aarch64 and riscv64 boot directly (no
// bootloader hand-off), so they build their own BootInfo from their boot state and the
// embedded packages and publish it here before driving the userspace boot chain.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) fn publish_boot_info(bi: &'static BootInfo) {
	BOOT_INFO.store(bi as *const BootInfo as *mut BootInfo, Ordering::Release);
}

// print macros (architecture-independent, target arch::serial::SerialWriter)
#[macro_export]
macro_rules! serial_print {
    ($($arg:tt)*) => {
        $crate::_print(core::format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! serial_println {
    () => {
        $crate::_print(core::format_args!("\n"))
    };
    // ONE call, not two. Printing the line and then the newline separately hands another core a
    // gap between them, and a log where the newlines belong to the wrong lines is the same defect
    // as a garbled line. Nesting `format_args!` costs nothing: no intermediate string exists.
    ($($arg:tt)*) => {{
        $crate::_print(core::format_args!("{}\n", core::format_args!($($arg)*)));
    }};
}

// Serializes a whole log LINE between cores, which is what "the corrupted serial output on
// aarch64" turned out to be.
//
// `core::write!` calls `write_str` once per FORMATTING FRAGMENT, so `serial_println!("a={a} b={b}")`
// reaches the port as five separate writes. Nothing stood between them, so two cores printing at
// once produced a line belonging to neither - `caught_before=1837` where the counter was in single
// digits, and `child=<mixed>100000001`. Those were read as memory corruption for four measured
// cycles of this milestone; they are two cores' digits landing in one line, and nothing was wrong
// with the values at all.
//
// It is worst on the device-tree targets because their consoles are polled and take NO lock -
// aarch64's PL011 and riscv64's NS16550 mix at BYTE granularity - while x86_64 locks its TX ring
// per slice and could only ever mix at a fragment boundary. That difference is exactly the shape of
// the evidence: x86_64 never showed it, and both emulated targets did.
//
// Here rather than in each backend because the fragments are what has to be held together, and only
// this side can see them.
static PRINT: crate::sync::SpinLock<()> = crate::sync::SpinLock::new(());

// How long a core waits for the print lock before writing anyway.
//
// A CONSOLE THAT CAN DEADLOCK IS WORSE THAN ONE THAT CAN INTERLEAVE, and this kernel has the
// failure to prove it: a core that halts, panics or faults while holding this lock would silence
// every other core forever, turning a diagnosable panic into the silent hang that has cost this
// milestone the most. The same bound covers re-entry - a fault handler printing from inside a print
// on this very core cannot be granted a lock this core already holds, and must not wait for it.
// Past the bound the line goes out unserialized, which is the behaviour that existed before.
const PRINT_SPINS: u32 = 200_000;

// Take the print lock if it comes free within the bound, otherwise `None` and the caller prints
// anyway. `try_lock` in a loop rather than `lock`, because `lock` cannot give up.
fn print_lock() -> Option<crate::sync::SpinLockGuard<'static, ()>> {
	for _ in 0..PRINT_SPINS {
		// Test before test-and-set: `try_lock` masks and restores interrupts on every failed
		// attempt, which is far too much to pay two hundred thousand times while another core
		// finishes a line.
		if !PRINT.is_locked() {
			if let Some(guard) = PRINT.try_lock() {
				return Some(guard);
			}
		}
		core::hint::spin_loop();
	}
	None
}

// Write formatted output to the serial port (always) and mirror it to the
// framebuffer console (if one is initialized). Backs serial_print!/serial_println!
// so every log line reaches both sinks. Hidden from docs; call via the macros.
#[doc(hidden)]
pub fn _print(args: core::fmt::Arguments<'_>) {
	use core::fmt::Write as _;
	let _guard = print_lock();
	let _ = core::write!(arch::serial::SerialWriter, "{}", args);
	console::write_fmt(args);
}

// Write a raw byte slice to the serial port (always) and mirror it to the framebuffer
// console (if one is initialized), without the per-char format_args _print does. Backs
// the bulk SYS_DEBUG_WRITE path so the console service flushes a screenful of
// serial-mirror output in one syscall instead of one (formatted) syscall per byte.
// Returns how many bytes the serial transmit ring accepted, so a caller carrying a
// backlog knows where to resume instead of losing the tail.
#[doc(hidden)]
pub fn _print_bytes(bytes: &[u8]) -> usize {
	// The same lock as `_print`, so a screenful pushed through SYS_DEBUG_WRITE does not land in the
	// middle of a kernel log line - the two sinks are the same wire.
	let _guard = print_lock();
	let n = arch::serial::write_bytes(bytes);
	console::write_bytes(&bytes[..n]);
	n
}

// Single-byte twin of _print_bytes, for the legacy single-byte SYS_DEBUG_WRITE form.
#[doc(hidden)]
pub fn _print_byte(byte: u8) {
	_print_bytes(&[byte]);
}

// kernel entry point (ELF entry, see ENTRY(kmain) in the linker script)
//
// x86_64 ONLY, AND SAID SO IN THE TYPE-CHECKED TREE. This is the UEFI loader hand-off: the loader
// builds page tables and a `BootInfo` and jumps here. The other two ports enter their own prologue -
// `aarch64::boot::aarch64_main`, `riscv64::boot::riscv64_main` - and bring up their console, page
// tables, per-CPU register, interrupt controller, timer, syscall vector and secondary cores there.
// While this function compiled everywhere, every step it calls was a symbol the other backends had
// to define, and they defined them as `todo!()` bodies nothing could reach. A reader - and a static
// scan - could only read that as an unfinished port.
#[cfg(target_arch = "x86_64")]
#[unsafe(no_mangle)]
unsafe extern "C" fn kmain(boot_info_ptr: *const BootInfo) -> ! {
	arch::serial::init();
	BOOT_INFO.store(boot_info_ptr as *mut BootInfo, Ordering::Release);
	let bi = boot_info();
	assert!(bi.magic == bootproto::MAGIC, "boot protocol magic mismatch: the loader and kernel disagree");
	assert!(bi.version == bootproto::VERSION, "boot protocol version mismatch: rebuild the loader and kernel together");
	// WHAT THE LOADER HANDED OVER, printed once, by the receiver. A boot that promoted nothing looks
	// exactly like one that promoted the first disk that answered unless somebody says which
	// happened.
	//
	// UNDER A PREFIX THIS PROGRAM OWNS. It said `loader:`, and the loader had just written seventeen
	// lines under that prefix - so grepping it returned two programs' accounts interleaved, and the
	// one line reporting what arrived over the boot protocol was indistinguishable from the loader's
	// own account of choosing it. Which program is speaking is the first thing a prefix is for.
	adopt_root_selection(bi.root);
	serial_println!("{} kernel is starting ...", product::NAME);
	arch::init();
	// Named after `arch::init` rather than before it, because that is where a backend learns
	// where to ask. x86 reads the profile off a fixed I/O port and could answer at any moment,
	// but aarch64 and riscv64 read it over MMIO at an address the device tree names, and the
	// tree is parsed in `init` - asking earlier there is asking address zero.
	//
	// An ordinary boot prints nothing here, so a development instance is never mistaken for one
	// and no production boot carries the line.
	if let Some(profile) = arch::boot_profile() {
		serial_println!("{} boot profile: {}", product::NAME, profile);
	}
	init_memory();
	init_framebuffer();
	arch::init_interrupts();
	arch::init_tsc();
	arch::enable_interrupts();
	arch::init_syscalls();
	init_smp();
	// The application processors are up (their trampoline ran below 1 MiB on the
	// loader's identity map); drop that identity map now, before any kernel-context
	// user mapping, so a 2 MiB identity page cannot shadow a 4 KiB user page.
	arch::paging::remove_bootstrap_identity();
	sched::init();
	// WHERE EXTENDED CONFIG SPACE IS, BEFORE ANYTHING READS IT. See `init_extended_config`. A test
	// build has no MCFG of its own to find and its PCI fixtures are fake, so it does not run this;
	// neither do the two ports that reach config space through a device-tree ECAM window already.
	#[cfg(all(not(test), target_arch = "x86_64"))]
	init_extended_config(bi);
	// ON AN ACPI MACHINE, NATIVE HOT-PLUG AND ERROR REPORTING WAIT FOR `_OSC` - decided before the first scan arms any.
	firmware::init();
	device::init();
	// THE BOOT'S DMA MODE, FROM THE LOADER'S HAND-OFF, BEFORE POLICY INIT. UEFI admission consumes
	// the validated `BootInfo` extension and nothing else; on this port the loader relayed the
	// harness `fw_cfg` input, which reading does not consume, so the kernel revalidates all eight
	// bytes and requires them to name the hand-off - and refuses a signed hand-off with a `fw_cfg`
	// record beside it as an independent producer. An absent or invalid hand-off is ABSENT, and
	// absent refuses every claim; nothing here recovers by reading the input as if this were a
	// direct boot, because it is not one.
	adopt_dma_mode_from_loader(bi);
	// AFTER `device::init` RETURNS, not inside it. The bring-up reads the device table, and
	// `device::init` is holding that table's lock while it fills it - a spin lock taken twice on one
	// core is a boot that stops with no message at all, which is exactly what this did.
	dma_policy::init();

	#[cfg(test)]
	test_main();

	#[cfg(not(test))]
	boot_main();

	arch::halt_loop()
}

// The x86_64 relay check: the loader's `BootInfo` words against the `fw_cfg` record it relayed.
#[cfg(target_arch = "x86_64")]
fn adopt_dma_mode_from_loader(bi: &BootInfo) {
	let input = arch::dma_mode_carrier();
	match bootproto::dma_mode::relay_check(bi.dma_mode, bi.dma_provenance, input) {
		Ok(handoff) => dma_policy::adopt(Some(handoff), "the loader's BootInfo, fw_cfg relay checked"),
		Err(refusal) => {
			serial_println!("dma: the loader's hand-off is REFUSED - {}", refusal.message());
			dma_policy::adopt(None, "the loader's BootInfo");
		}
	}
}

// THE DEVICE-TREE PORTS' ADOPTION, from whichever entry contract this boot arrived by.
//
// `loader` is the loader's hand-off when the boot argument was a `BootInfo` - the UEFI entry - and
// `None` on a direct entry. The two are different producers and the entry path decides which one
// admission listens to; neither falls back to the other:
//
//   UEFI    admission consumes the loader's validated extension. A tree carrying the boot-policy
//           node beside it is an independent producer and refuses, even if its value agrees; a
//           missing or invalid extension refuses without reading the tree as a direct boot.
//   direct  admission consumes the tree's record, validated by the shared codec. There is no
//           loader to have relayed anything.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) fn adopt_dma_mode(loader: Option<(u32, u32)>, tree: bootproto::dma_mode::Carrier, tree_has_record: bool) {
	match loader {
		Some((mode, provenance)) => {
			if tree_has_record {
				serial_println!("dma: the loader handed over a DMA mode AND the device tree carries the boot-policy node - two producers, REFUSED");
				dma_policy::adopt(None, "the loader's BootInfo");
				return;
			}
			match bootproto::dma_mode::Handoff::from_words(mode, provenance) {
				Some(handoff) => dma_policy::adopt(Some(handoff), "the loader's BootInfo"),
				None => {
					serial_println!("dma: the loader's BootInfo carries no valid DMA mode - REFUSED, and the device tree is not consulted on a UEFI entry");
					dma_policy::adopt(None, "the loader's BootInfo");
				}
			}
		}
		None => match tree {
			bootproto::dma_mode::Carrier::Valid(mode) => dma_policy::adopt(Some(bootproto::dma_mode::Handoff::Harness(mode)), "the device tree's boot-policy record"),
			bootproto::dma_mode::Carrier::Absent => {
				serial_println!("dma: the device tree carries no boot-policy record - REFUSED");
				dma_policy::adopt(None, "the device tree");
			}
			bootproto::dma_mode::Carrier::Malformed(reason) => {
				serial_println!("dma: the device tree's boot-policy record is malformed ({reason:?}) - REFUSED, nothing in it is interpreted");
				dma_policy::adopt(None, "the device tree");
			}
		},
	}
}

// The DMA-mode words for a kernel-constructed `BootInfo`: what admission adopted, for reporting.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) fn adopted_dma_mode_words() -> (u32, u32) {
	dma_policy::handoff().map_or((bootproto::dma_mode::MODE_ABSENT, bootproto::dma_mode::PROVENANCE_ABSENT), |handoff| handoff.words())
}

// Bring up physical frames, paging and the kernel heap from the loader's boot
// info. Runs before the test/boot split so `alloc` is available in tests.
// Reached from `kmain` alone: the other two prologues carve their own memory from the device tree
// before they have a `BootInfo` to read.
#[cfg(target_arch = "x86_64")]
fn init_memory() {
	let bi = boot_info();
	let regions = unsafe { core::slice::from_raw_parts(bi.memmap as *const bootproto::MemRegion, bi.memmap_len as usize) };
	mem::init(regions, bi.hhdm_offset);
}

// Bring up the framebuffer console from the loader's boot framebuffer, so the
// kernel log is mirrored to the screen alongside serial. A no-op (serial only) if
// the bootloader provided no framebuffer. Runs before the test/boot split so the
// console is up for both paths; it allocates its grid model (the shared `term`
// stack), so it must run after init_memory brings up the heap.
#[cfg(target_arch = "x86_64")]
fn init_framebuffer() {
	let bi = boot_info();
	if bi.fb_present == 0 {
		return;
	}
	let fb = &bi.framebuffer;
	if !describable(fb) {
		return;
	}
	console::init(console::FbInfo { addr: fb.addr as *mut u8, width: fb.width as usize, height: fb.height as usize, pitch: fb.pitch as usize, bytes_per_pixel: fb.bytes_per_pixel as usize, red_shift: fb.red_shift, red_size: fb.red_size, green_shift: fb.green_shift, green_size: fb.green_size, blue_shift: fb.blue_shift, blue_size: fb.blue_size });
}

// WHETHER THE BOOT SURFACE THE LOADER DESCRIBED IS ONE THIS SYSTEM CAN DRAW INTO.
//
// THE KERNEL IS THIS DESCRIPTOR'S READER AND NOT ITS AUTHOR. `BootInfo` is a wire between two
// SEPARATELY BUILT artifacts, so every number in it is firmware's or the loader's and none of it is
// this build's. It used to be taken as given: the element size was divided by eight unchecked, and
// the pitch was multiplied into a mapping without ever being compared to the row it claims to hold.
//
// WHAT IS ASKED IS WHAT THE GEOMETRY HAS TO SATISFY FOR A ROW TO MEAN ANYTHING: a non-zero extent, an
// element size a pixel can actually be, and a pitch that holds a whole row of it. A pitch one byte
// short of a row is not a smaller picture - it is every row after the first read at the wrong offset,
// which is a diagonal smear.
//
// REFUSED RATHER THAN REPAIRED. A surface this cannot describe is answered the way a machine with no
// video mode is answered: serial only.
fn describable(fb: &bootproto::Framebuffer) -> bool {
	if fb.width == 0 || fb.height == 0 || fb.bytes_per_pixel == 0 || fb.bytes_per_pixel > 16 {
		return false;
	}
	let Some(row) = (fb.width as u64).checked_mul(fb.bytes_per_pixel as u64) else { return false };
	fb.pitch as u64 >= row
}

// The boot framebuffer's virtual base + geometry, for the framebuffer_map syscall to
// hand the display to a userspace ConsoleService. Reads the loader's boot info
// (it is 'static), or None if there is no framebuffer (headless / no video mode).
pub fn framebuffer_geometry() -> Option<(u64, abi::Framebuffer)> {
	let bi = boot_info();
	if bi.fb_present == 0 {
		return None;
	}
	let fb = &bi.framebuffer;
	if !describable(fb) {
		return None;
	}
	// THE MEMORY TYPE `sys_framebuffer_map` WILL USE, stated where the geometry is. It maps
	// `PRESENT | WRITABLE | NO_EXECUTE` with no memory-type bits, which is write-back on x86_64 and
	// Normal write-back under this kernel's aarch64 MAIR - and correct on every machine this system
	// runs on, because in QEMU a boot surface is ordinary RAM. What was missing was SAYING so: a
	// cache policy that is not stated cannot be checked, and a consumer deciding whether it may read
	// the surface back had nothing to ask.
	let geom = abi::Framebuffer { width: fb.width, height: fb.height, pitch: fb.pitch, bytes_per_pixel: fb.bytes_per_pixel, red_shift: fb.red_shift, red_size: fb.red_size, green_shift: fb.green_shift, green_size: fb.green_size, blue_shift: fb.blue_shift, blue_size: fb.blue_size, _pad: [0; 2], memory_type: abi::FRAMEBUFFER_WRITE_BACK, decoder: 0, decoder_present: 0 };
	Some((fb.addr, geom))
}

// Wake the application processors and wait for every core to report in. Runs
// before the test/boot split so SMP is up for both paths.
//
// The x86 wake sequence, so x86_64 only: it enumerates local APICs from the ACPI MADT and drives
// INIT-SIPI-SIPI through a real-mode trampoline. aarch64 wakes its secondaries with PSCI `CPU_ON`
// and riscv64 with SBI HSM `hart_start`, each from its own prologue.
#[cfg(target_arch = "x86_64")]
fn init_smp() {
	smp::init(boot_info());
	#[cfg(all(test, target_arch = "x86_64"))]
	serial_println!("smp: {} of {} cores online", smp::online_count(), smp::cpu_count());
}

// x86_64's own boot tail: it calls the portable `boot_userspace` that the other two prologues call
// directly. See `arch/mod.rs` for which half of the boot is shared and which is each port's own.
#[cfg(all(not(test), target_arch = "x86_64"))]
fn boot_main() {
	serial_println!("arch: {}", arch::NAME);
	// Said at BOOT, once, where an operator will see it - not left for whoever eventually derives a
	// key from a number the clock could have told them.
	//
	// A machine with no hardware random source cannot answer `SYS_RANDOM_GET` at all: it refuses,
	// rather than handing out a formula under a name that promises a key. Everything still runs -
	// nothing in this system needs a secret yet - and the day something does, this line is what
	// says the machine cannot provide one.
	if !arch::random::secure_available() {
		serial_println!("random: WARNING: no hardware random source on this machine - SYS_RANDOM_GET will refuse, and nothing here can produce a key or a token");
	}
	serial_println!("smp: {} of {} cores online", smp::online_count(), smp::cpu_count());
	// WHICH MOMENT THIS IS, AND WHAT HAPPENED SINCE THE OTHER ONE. `memory: buddy allocator up`
	// prints a free count too, so the report carried two nearly-equal numbers with nothing saying
	// they were different moments - which reads as a rounding error rather than as a measurement.
	// The difference is what the kernel spent bringing itself up, and it is the interesting half.
	let free_now = mem::frame::free_count();
	let at_start = mem::frame::free_at_start();
	serial_println!("memory: {free_now} frames free after early boot ({} taken since the allocator came up)", at_start.saturating_sub(free_now));
	// The pages this boot has handed back and been unable to record. Zero here on any healthy
	// machine, and the point is that it is PRINTED rather than only counted: the run table is
	// bounded, so under fragmentation a free can be dropped, and the machine then gets slowly
	// smaller with nothing adding it up. The symptom otherwise arrives weeks later as an
	// allocation failure with no cause attached. Printed unconditionally so a boot log always
	// carries the baseline, which is what makes a later non-zero one worth reading.
	// RETIRED AND LOST ARE DIFFERENT NEWS, so they are reported apart.
	//
	// A retired page is one this kernel deliberately took out of circulation - a shootdown that did
	// not complete, a span outside the buddy's extent - and marked as such: the machine knows it is
	// not using it. A lost page is that plus anything else that left circulation without a record.
	// A machine accumulating retirements is reporting a SHOOTDOWN problem, and losing the page is
	// only its receipt; one number for both said "memory problem" for either.
	serial_println!("memory: {} page(s) retired for good, {} page(s) lost in all, {} free(s) refused", mem::frame::retired_pages(), mem::frame::lost_pages(), mem::frame::refused_frees());
	// Perf-trace anchor: publish the calibrated TSC frequency so the host trace tool can convert the
	// ring-3 `\x1ePERF` cycle markers to wall-clock time.
	//
	// ONLY WHERE SOMETHING READS IT. This was printed on every boot, so the one line in the report
	// addressed to a program rather than to a person was shown to every person who ever booted this
	// system - uppercase, unformatted, and meaningless to them. The trace tool runs the guest with
	// the development profile named over fw_cfg, which is exactly the condition "a harness is
	// watching", and the same condition the boot line above uses.
	// ONLY WHERE A TOOL IS ACTUALLY READING IT. `is_some()` was true for the ordinary development
	// profile, which is what a PERSON boots for an interactive instance - so the one line in the
	// report addressed to a program was shown to every operator who ever used that profile,
	// uppercase and meaningless to them. `perf-trace.py` boots `development-trace`; nothing else does.
	announce_measurement();
	// WHAT IS ACTUALLY TRUE AT THIS POINT. The line said "entering the userspace shell" and was
	// followed by every driver binding, every service starting and the product banner before a
	// prompt appeared - so the one line a reader takes as "the boot finished" was printed in the
	// middle of it. The kernel IS up here, which is the fact worth a line; the shell says so itself
	// when it is.
	//
	// `boot OK` is kept verbatim at the front: `screenshot.sh` waits for it and `perf-trace.py`
	// anchors on it, and both are looking for exactly this moment.
	serial_println!("boot OK - kernel is up, starting userspace");
	// THE ACPI SCI IS ARMED HERE, in this port's prologue, because it is the machine and not the
	// policy: a device-tree machine describes its power button as a node with its own interrupt,
	// which is a different mechanism with a different owner. This is the FIXED-HARDWARE path and it
	// exists on x86 alone. (The console UART's receive interrupt is armed by every port, in the boot
	// tail - see `arm_console_interrupt`.)
	#[cfg(target_arch = "x86_64")]
	arch::sci::init(boot_info().rsdp);
	// THREE THOUSAND TICKS - THIRTY SECONDS - AND THE NUMBER IS A MEASUREMENT.
	//
	// It was 300, inherited from what `console_shell_loop` used to wait on this port before the wait
	// moved inside the supervised attempt, and it had never been exercised: the settle drain never
	// returned, so no boot ever reached the readiness check and no window was ever consulted. With
	// the drain bounded and readiness polled, the default machine - virtio-blk x4, net, console,
	// input x2, gpu, sound, xhci, behind an enforcing virtio-iommu - SETTLES IN 1085 TICKS on
	// x86_64 under KVM, measured 2026-08-29. The old budget was a third of what this machine needs.
	//
	// 3000 is that measurement with room for a host under load; it is also DeviceManager's bind
	// budget, which is the same window seen from userspace, and which was equally short.
	boot_userspace(3000);
	serial_println!("halting");
}

// THE HINT, AND THE EMPTY LINE THAT MAKES THE SHELL PRINT ITS FIRST PROMPT - ONCE A BOOT, from whichever of the two
// places watching for the shell sees it listening first.
//
// ONCE, AND IN ONE PLACE. The idle hook below and `console_shell_loop` each sent their own newline, so the shell
// answered with two prompts for one: the second came right after the first command was typed, and whatever drives the
// console by its prompt - the gates' console driver, a person's script - typed every later line one command early,
// into the command still running. The hint goes with the nudge so the line a driver waits on still comes first.
#[cfg(not(test))]
fn greet_shell() {
	use core::sync::atomic::{AtomicBool, Ordering};
	static GREETED: AtomicBool = AtomicBool::new(false);
	if console_input::shell_listening() && !GREETED.swap(true, Ordering::Relaxed) {
		serial_println!("shell attached - type 'help', or 'exit' to halt");
		console_input::feed_serial(b'\n');
	}
}

// ONE RECEIVED BYTE, READ AND QUEUED AS ONE STEP, with interrupts masked between the two: the console line's handler
// does the same pair on this core, and one taken between this read and this queueing would put the rest of a burst
// ahead of the byte read here. What `feed_serial` answered, or None when nothing was waiting.
#[cfg(not(test))]
fn take_serial_byte() -> Option<bool> {
	let enabled = arch::interrupts_enabled();
	arch::disable_interrupts();
	let fed = arch::serial::read_byte().map(console_input::feed_serial);
	if enabled {
		arch::enable_interrupts();
	}
	fed
}

// Pump the serial UART into the console input and nudge the shell's first prompt.
// Registered as the scheduler's idle hook (sched::set_idle_hook) so it runs on the
// BSP's idle spin: a polling driver (virtio-gpu's display-resize timer) keeps the BSP
// in run_until_idle so it never reaches console_shell_loop's own pump, yet serial
// input must stay live. The first prompt is `greet_shell`'s (the keyboard path nudges
// the same way on its first key).
#[cfg(not(test))]
fn serial_console_pump() {
	// THE CONTROL PLANE HAS NO OWNER, SO THE MACHINE DOES NOT KEEP RUNNING AS THOUGH IT HAS ONE.
	//
	// Checked here because this hook runs on every idle pass whatever the shell is doing, and a
	// dead SystemManager is not something to discover the next time somebody types. There is no
	// in-place resurrection: bringing back a manager whose branch is still full of the processes
	// it owned would be a second manager beside an orphan, which is worse than a reboot.
	if resident_manager_lost() {
		serial_println!("recovery: SystemManager ended after the system was up - the control plane has no owner, rebooting");
		power::reset();
	}
	greet_shell();
	// Drain the whole serial RX FIFO each wake: the BSP now halts between idle passes
	// (~100 Hz timer wakes) instead of busy-spinning, so polling one byte per pass could
	// let a fast paste overrun the 16-byte UART FIFO. Reading until empty keeps serial
	// input lossless at the lower poll rate.
	while take_serial_byte().is_some() {}
	// AND WHATEVER A BURST LEFT WAITING. A console channel has a bounded queue, so input that arrives
	// faster than the shell reads it is held in the kernel rather than dropped; this is the pass that
	// empties it once the shell has caught up, and without it a held byte would wait for the next
	// byte to arrive before being delivered.
	console_input::drain();
	// AND THE BUS, WHICH CHANGES SHAPE WHILE THE MACHINE RUNS. See `settle_hot_plug`.
	settle_hot_plug();
	// AND WHAT THE BUS REPORTED ABOUT ITSELF. See `settle_pci_faults`.
	settle_pci_faults();
	// AND THE CHASSIS BUTTONS, WHOSE HANDLER DELIBERATELY DOES NOTHING BUT SET A BIT. Sending on a
	// channel takes locks an ordinary thread can be holding when a hardware interrupt arrives, so
	// the ACPI SCI handler records the press and this pass delivers it. See `platform_event`.
	platform_event::deliver();
	// AND THE GENERAL-PURPOSE EVENTS THE SAME HANDLER LATCHED, for the ACPI service. See `firmware::deliver`.
	firmware::deliver();
}

// THE TICK AT WHICH A BOOT THAT WENT UP WITHOUT A SHELL SAYS WHAT IS PARKED, if it still has none; zero for no watch.
//
// THE FOURTH AARCH64 STALL (2026-11-12) said nothing about itself. Its chain reported up to DeviceService, the next
// service never printed a line, the window closed without a shell - and because the chain HAD spoken, the window's
// list of parked threads stayed quiet, as `supervise` keeps it for a console that merely attaches late. The guest then
// said nothing in the twenty-three minutes its gate still waited. A console that attaches late attaches within moments
// of the window; a boot that has none a whole window later is a chain that stopped, and the list is what says where.
// `supervise` sets the watch when it returns up without a shell after a chain that spoke, and clears it when a shell
// is listening; `console_shell_loop` asks `watch_for_a_shell` on every pass and halts no later than the tick it names.
static SHELL_WATCH: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// The watch at `now`: the tick it is due at while it still waits, or None once nothing is left to wait for - a shell is
// listening (the watch is dropped), what is parked has been listed (once), or there was no watch.
fn watch_for_a_shell(now: u64) -> Option<u64> {
	let due = SHELL_WATCH.load(Ordering::Relaxed);
	if due == 0 {
		return None;
	}
	if console_input::shell_listening() {
		SHELL_WATCH.store(0, Ordering::Relaxed);
		return None;
	}
	if now < due {
		return Some(due);
	}
	SHELL_WATCH.store(0, Ordering::Relaxed);
	serial_println!("recovery: still no interactive shell a whole boot window after the window closed - what every parked thread waits on:");
	// The cores first: a few lines whatever the boot, so the list after them is what a full console ring would cut.
	sched::dump_cores("no shell a whole window after the boot window");
	// Then the threads neither list can name - created and never let run.
	sched::dump_unstarted("no shell a whole window after the boot window");
	sched::dump_blocked("no shell a whole window after the boot window");
	// And every process by its Domain - last, so a ring that cuts a long list cuts this one.
	sched::dump_processes("no shell a whole window after the boot window");
	None
}

// Drive the interactive userspace shell. The boot chain has already started it as
// its last component and the shell has registered a console channel; this pumps
// serial keystrokes to it a byte at a time, running the cooperative schedule after
// each so the shell (and any service it calls) makes progress. Returns when the
// shell exits (the user typed `exit`) or never attached.
#[cfg(not(test))]
pub(crate) fn console_shell_loop() {
	// NO WAIT HERE ANY MORE. This used to pump the schedule for three hundred rounds waiting for
	// ConsoleService to register its channel - after the recovery ladder had already reported the
	// boot a success, so a chain that never came up was a boot the kernel had called good and then
	// printed "no interactive shell attached" over. The wait belongs to the attempt, and
	// `supervise` does not return true until the shell is listening.
	// Nudge the shell to print its first prompt, then pump both input sources until
	// it exits. Each round forwards any waiting serial byte and runs the cooperative
	// schedule, so threads a device interrupt woke also make progress: the
	// virtio-input keyboard driver feeds console input from its own IRQ handler, so
	// the shell must be pumped whenever an interrupt arrives, not only when a serial
	// byte does. Polling serial (rather than blocking on it) keeps that interrupt
	// path live while no one is typing on the wire.
	// AND THE HINT, WHERE THE SHELL ACTUALLY IS. It used to ride on the kernel's `boot OK` line,
	// thirty lines and a whole userspace bring-up before anything could read a command.
	// A SHELL THAT HAS NOT ATTACHED YET IS NOT A SHELL THAT EXITED.
	//
	// This was `while shell_listening()`, which could not be reached with nothing attached because
	// `supervise` only ever returned true once a shell was listening. It can be now: a window that
	// closes over a LIVE control plane is a boot that is up, and on a slow machine the console
	// attaches after it. With the old condition that machine printed "shell attached", found
	// nothing, returned, and the kernel halted a system that was still bringing itself up -
	// stopping the boot at the window instead of merely declining to call it settled.
	//
	// So the loop ends on a shell that ATTACHED AND THEN WENT AWAY, which is what "the user typed
	// exit" means. Until one attaches it keeps the machine running, and picks it up when it does.
	let mut ever_attached = false;
	loop {
		let listening = console_input::shell_listening();
		if listening && !ever_attached {
			ever_attached = true;
			// AND THE HINT WHEN THERE IS SOMETHING TO HINT AT, with the nudge that makes the shell
			// print its first prompt - unless the idle hook got there first.
			greet_shell();
		}
		if !listening && ever_attached {
			break;
		}
		if listening && take_serial_byte() == Some(false) {
			break;
		}
		// A BOOT STILL WITHOUT A SHELL A WHOLE WINDOW AFTER ITS WINDOW LISTS WHAT IS PARKED - see `SHELL_WATCH`. Asked
		// on every pass, and the halt below wakes no later than the tick it names.
		let watch: Option<u64> = watch_for_a_shell(arch::apic::ticks());
		// BOUNDED, AND THE BOUND IS WHAT MAKES THE HOUSEKEEPING BELOW REACHABLE (added 2026-09-02).
		//
		// This called the unbounded `run_until_idle`, whose body is `while !run_queue.is_empty() {
		// reschedule }`: a thread that yields and requeues itself keeps that queue non-empty for
		// ever, so a CPU-bound workload never returned here and the IOMMU drain below - the ONE
		// production path that services a fault while the binding that raised it is still running -
		// was not reached at all. "It runs when cpu 0 settles" is a real bound only if cpu 0 is
		// allowed to settle, and a busy machine is exactly the case where a faulting endpoint
		// mastering the bus matters most.
		//
		// `run_until_idle_until` is the same drain with an ABSOLUTE TICK deadline that is checked
		// BETWEEN reschedules, so the cap holds against that workload rather than only against a
		// queue that empties. One tick is the slice, because `service_faults_if_due` admits one
		// drain per tick across the whole machine and a shorter slice would buy nothing.
		let settled: bool = sched::run_until_idle_until(arch::apic::ticks().saturating_add(1));
		// Either the system settled - only no-deadline and periodic waits remain - or the slice ran
		// out with work still ready. Both owe the machine the housekeeping below; only the first may
		// halt, and the halt is what keeps a settled BSP from spinning and flooding KVM with the
		// serial poll's port-I/O VM-exits (see run_until_idle).
		arch::serial::drain_tx();
		// AND THE IOMMU'S FAULT QUEUE IS SERVICED HERE, ON THE ONE CORE THAT REACHES THIS LOOP.
		//
		// This lived in `cpu_idle_loop` and could not run: that loop is entered only by SECONDARY
		// cores - `smp::start`, riscv64's `smp`, aarch64's `psci` are its three callers - while the
		// BSP settles here, in `run_until_idle` plus a halt. Once `service_faults_if_due` was gated
		// to cpu 0, to stop every hart touching its shared words during a spawn storm, the two facts
		// met and the drain became unreachable on every machine: gated to a core that never called
		// it. A one-core system had no periodic drain either way.
		//
		// Here, both hold. Cpu 0 is the only core doing the work, so no other hart pays for the
		// check, and cpu 0 actually arrives - AT LEAST ONCE PER TICK, whatever the machine is doing,
		// which is what bounds how long a fault raised by a live binding can sit in the controller's
		// queue. That bound is the drain slice above and not a settle: "once per settle" was the
		// claim before it, and a settle is a thing a busy machine never does. It is beside
		// `drain_tx` because it is the same kind of thing: work the BSP owes the rest of the machine
		// before it goes back round.
		crate::iommu::service_faults_if_due();
		// AND THE IDLE HOOK, ON EVERY PASS: what it polls - the housekeeping among it - is what the
		// housekeeping bound wakes this core for, so it has to run on the wake that bound produces.
		sched::run_idle_hook_now();
		// AND THE HALT IS ONLY FOR A SETTLED MACHINE. A drain cut short by the deadline above left
		// runnable threads on the queue, and halting on top of them would park work that is ready to
		// run until the next interrupt - trading the defect this bound fixes for a worse one. The
		// loop re-enters instead, which is the same thing it does after any other unfinished pass.
		// No bound of its own but the shell watch's: the boot processor wakes for the earliest deadline,
		// the housekeeping bound and held input or output, and an interrupt ends it before any of them.
		if settled {
			crate::idle::halt(watch, sched::runnable);
		}
	}
}

// A loaded package's bytes, located among the loader's modules by name. Returns
// None if the loader passed no module with the given name. The module memory is
// mapped in the HHDM and is 'static for the kernel.
fn module_bytes(name: &str) -> Option<&'static [u8]> {
	let bi = boot_info();
	let modules = unsafe { core::slice::from_raw_parts(bi.modules as *const bootproto::Module, bi.modules_len as usize) };
	for m in modules {
		let end = m.name.iter().position(|&b| b == 0).unwrap_or(m.name.len());
		if &m.name[..end] == name.as_bytes() {
			// A MODULE WITH NO BYTES IS NOT A MODULE. A named entry of length zero is a slot that
			// was filled in because the array had room, not something that was handed over - and
			// every caller here treats `Some` as "this arrived". The live-volume lookup below is
			// the one that showed it: an empty `system-volume.img` entry sent the storage bootstrap
			// down the LIVEVOL path with nothing to mount, and the boot chain stopped after seven
			// of its twenty-three services.
			if m.size == 0 {
				return None;
			}
			return Some(unsafe { core::slice::from_raw_parts(m.addr as *const u8, m.size as usize) });
		}
	}
	None
}

// The init package bytes (the first userspace programs the kernel ELF-loads).
fn init_package_bytes() -> Option<&'static [u8]> {
	module_bytes(product::INIT_PACKAGE)
}

// The ramdisk volume package bytes.
fn volume_package_bytes() -> Option<&'static [u8]> {
	module_bytes(product::VOLUME_PACKAGE)
}

// Load SystemManager from the init package into a new ring-3 process, handing it
// one end of a fresh channel as its bootstrap capability and, over that channel,
// the init package itself as a shared buffer so it can spawn the services it
// supervises. Returns the kernel-held peer endpoint (on which the boot chain's
// reports arrive) and the SystemManager process's koid (which the recovery
// supervisor watches for a fault). Shared by the boot path and the test.
// THE RESIDENT MANAGER, WATCHED AFTER THE SYSTEM IS UP.
//
// The recovery ladder below supervises SystemManager only until the system comes up: `supervise`
// returns on the first round that completes without a fault and stops looking. That was right while
// SystemManager relayed the boot reports and exited, because after that there was nothing to watch.
// It stays resident now and owns the control-plane branch, so its LATER death leaves that branch
// with no owner - and nothing would have noticed.
//
// The crash channel alone is not enough either: it reports FAULTS, and a manager that returns
// cleanly is just as gone. So the process itself is watched, and any ending - fault or clean exit -
// after the system is up reaches the same place a lost control plane has to reach.
static RESIDENT_MANAGER: crate::sync::SpinLock<Option<alloc::sync::Arc<object::process::Process>>> = crate::sync::SpinLock::new(None);

// Set once the pre-online ladder has finished and the system is up. BEFORE this point a
// SystemManager that ends is the ladder's business and a restart is the right answer; after it,
// the same ending means the control plane is ownerless and the only honest answer is a reboot. One
// flag separates the two, and nothing clears it.
#[cfg(not(test))]
static SYSTEM_IS_UP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

// Whether the control plane has lost its owner.
//
// TAKEN AS ARGUMENTS RATHER THAN READ FROM STATICS, so the decision can be tested with a process
// that really has ended instead of by reasoning about it. The three cases it separates are the
// whole of the rule:
//
//   before the system is up   the pre-online ladder owns the outcome, and a manager that ends
//                             there is restarted rather than mourned
//   after, still alive        nothing to do
//   after, ended              the branch below has no owner and the machine reboots
//
// "Ended" and not "faulted": a manager that returns or calls `exit` cleanly is exactly as gone as
// one that faulted, and the crash channel only reports the second.
pub(crate) fn control_plane_lost(system_up: bool, manager: Option<&alloc::sync::Arc<object::process::Process>>) -> bool {
	system_up && manager.is_some_and(|process| process.is_terminated())
}

#[cfg(not(test))]
fn resident_manager_lost() -> bool {
	let manager = RESIDENT_MANAGER.lock();
	control_plane_lost(SYSTEM_IS_UP.load(core::sync::atomic::Ordering::Relaxed), manager.as_ref())
}

// `boot_deadline` is the absolute tick at which THIS attempt's window closes, and `window_ticks` the
// length it was computed from. Both cross the hand-off: see the `BOOTWIN` message at the end.
fn spawn_system_manager(boot_deadline: u64, window_ticks: u64) -> Result<(alloc::sync::Arc<object::channel::Channel>, alloc::sync::Arc<object::process::Process>), &'static str> {
	use alloc::sync::Arc;
	use object::KernelObject;
	use object::channel::Message;
	use object::handle::Capability;
	use object::memory_object::MemoryObject;
	use object::privilege::{Privilege, PrivilegeKind};
	use object::rights::Rights;

	let bytes = init_package_bytes().ok_or("init package module not found")?;
	let package = pkg::Package::parse(bytes).ok_or("init package is malformed")?;
	let elf_image = package.lookup(b"system_manager.lsexe").ok_or("system_manager.lsexe missing from init package")?;
	let (kernel_ep, user_ep) = object::channel::Channel::create();
	let process = loader::spawn_elf_process(sched::root_domain(), elf_image, user_ep, Rights::ALL).map_err(|_| "failed to load SystemManager")?;
	// The one process nothing else can name. The loader takes a name from a staged image's
	// identity note, and the static init-package programs carry none; every other one of them
	// is launched through ProcessService, which labels it from the package entry it was looked
	// up by. This one the kernel launches itself, so the kernel labels it.
	process.header().set_name("system_manager");
	// Kept so the ending can be seen. Replaced on each attempt of the pre-online ladder, so what is
	// watched afterwards is the instance that actually came up.
	*RESIDENT_MANAGER.lock() = Some(process.clone());
	// AND ITS ENDING WAKES THE BOOT PROCESSOR, whose idle hook is what notices a lost control plane - and
	// which no longer takes a tick it would otherwise have noticed it on.
	idle::watch_process(process.header().koid());

	// Hand SystemManager the init package as a read-only shared buffer: the kernel
	// copies the package bytes into a MemoryObject and sends "PACKAGE" + length
	// with that capability, so SystemManager can find and spawn ServiceManager and
	// then delegate the package onward to it (TRANSFER) to start the rest. DUPLICATE
	// lets ServiceManager share it further (with DeviceManager, which spawns drivers
	// from it) without giving up its own handle.
	let package_obj = MemoryObject::create(bytes.len()).ok_or("no memory for the init package")?;
	copy_into_object(&package_obj, bytes);
	// ALLOC-OK: boot, handing SystemManager its bootstrap; nothing else is running
	let mut msg = alloc::vec::Vec::with_capacity(7 + 8);
	// ALLOC-OK: the boot chain's own hand-off message, built before userspace exists.
	msg.extend_from_slice(b"PACKAGE");
	// ALLOC-OK: the boot chain's own hand-off message, built before userspace exists.
	msg.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
	let cap = Capability::new(package_obj as Arc<dyn KernelObject>, Rights::READ | Rights::MAP | Rights::TRANSFER | Rights::DUPLICATE);
	// ALLOC-OK: boot, as above
	kernel_ep.send(Message::new(msg, alloc::vec![cap])).map_err(|_| "failed to hand SystemManager the init package")?;

	// Hand SystemManager the ramdisk volume the same way, so it can be delegated
	// down to the StorageService the boot chain brings up. "RAMDISK" + length with a
	// read-only buffer capability the StorageService will map and serve files from.
	// A LIVE medium carries a whole filesystem here instead of an archive: the loader read
	// `system-volume.img` off the boot medium and handed it over as a module, and the running
	// system copies it into memory because the medium it booted from cannot be written. The tag
	// says which of the two arrived, so the storage service knows whether to unpack an archive or
	// mount a volume.
	//
	// AND ONLY WHEN THE LOADER DID NOT CHOOSE A DISK. A medium that carries an image can be booted
	// beside the disk it is paired with, and then the loader's choice is that disk - the verified
	// paired block volume wins when it is used, and `adopt_root_selection` has already said so on
	// the console. Handing the image over anyway made the running system a copy in memory on a boot
	// whose loader had chosen the disk: `ROOTSEL` named the disk, the storage service was given the
	// image first, and nothing written survived a reboot.
	let block_root = ROOT_SELECTION.lock().is_some_and(|root| root.kind == bootproto::ROOT_BLOCK);
	let (volume, tag): (&[u8], &[u8]) = match module_bytes(crate::product::SYSTEM_VOLUME).filter(|_| !block_root) {
		Some(image) => (image, b"LIVEVOL"),
		// An INSTALLED system has neither: its volume is a partition the storage service mounts
		// off the disk, so there is no archive to seed from and no image to copy. The message is
		// still sent, empty, because this bootstrap carries its length implicitly at both ends and
		// every message after it is positional - leaving it out stops the chain at SystemManager's
		// next read. ServiceManager drops this capability on the disk path in any case.
		//
		// Refusing here instead is what broke the disk image: it boots its kernel and its
		// bootstrap set from the volume, which is exactly what this milestone set out to do, and
		// then died for the absence of the artifact that work removed.
		None => (volume_package_bytes().unwrap_or(&[]), b"RAMDISK"),
	};
	let ramdisk = MemoryObject::create(volume.len().max(1)).ok_or("no memory for the ramdisk")?;
	copy_into_object(&ramdisk, volume);
	// ALLOC-OK: boot, as above
	let mut rdmsg = alloc::vec::Vec::with_capacity(7 + 8);
	// ALLOC-OK: the boot chain's own hand-off message, built before userspace exists.
	rdmsg.extend_from_slice(tag);
	// ALLOC-OK: the boot chain's own hand-off message, built before userspace exists.
	rdmsg.extend_from_slice(&(volume.len() as u64).to_le_bytes());
	let rdcap = Capability::new(ramdisk as Arc<dyn KernelObject>, Rights::READ | Rights::MAP | Rights::TRANSFER);
	// ALLOC-OK: boot, as above
	kernel_ep.send(Message::new(rdmsg, alloc::vec![rdcap])).map_err(|_| "failed to hand SystemManager the ramdisk")?;

	// Hand SystemManager the power capability: a handle to the root Domain carrying MANAGE,
	// which is what `SYS_SYSTEM_POWER` checks. Stopping the machine used to need no capability
	// at all, so every process in the system had it; it now travels the boot chain like any
	// other authority - and travels exactly one hop, to the one process that keeps it.
	//
	// MANAGE ALONE, AND THAT IS THE WHOLE GRANT. It carried TRANSFER and DUPLICATE while it was
	// delegated onward - ServiceManager to DeviceManager to two keyboard drivers - and since M11
	// it is not delegated at all: SystemManager stays resident and holds it, and what goes down
	// the chain in its place is a client of the narrow SystemPower service, which can ask for a
	// reboot and can do nothing else. Rights nobody exercises are rights that only widen what a
	// mistake can reach.
	//
	// Sent AFTER the ramdisk because that is the order SystemManager reads its handoffs in,
	// and a bootstrap read consumes whatever arrived: out of order, its RAMDISK read takes
	// this message instead and the whole boot chain stops before the first service starts.
	let power_cap = Capability::new(sched::root_domain() as Arc<dyn KernelObject>, Rights::MANAGE);
	// ALLOC-OK: boot, as above
	// ALLOC-OK: boot, before userspace exists - a four-byte tag on the handover path.
	kernel_ep.send(Message::new(b"POWER".to_vec(), alloc::vec![power_cap])).map_err(|_| "failed to hand SystemManager the power capability")?;

	// Tell the boot chain which kind of boot this is: "MODE" + one byte, 1 in a test
	// build and 0 in a production one. ServiceManager runs its bring-up self-tests
	// (the stop-path exercise and the canary crash / hang drills) only in a test boot,
	// so a production system never deliberately faults a process or stops a service.
	let mode: u8 = if cfg!(test) { 1 } else { 0 };
	// ALLOC-OK: boot, as above
	kernel_ep.send(Message::new(alloc::vec![b'M', b'O', b'D', b'E', mode], alloc::vec::Vec::new())).map_err(|_| "failed to hand SystemManager the boot mode")?;

	// Hand SystemManager the three console/display capabilities, in ONE message carrying three
	// capabilities rather than three messages - the bootstrap is a strictly ordered sequence and
	// every hop has to read it in the same order, so each message added is a place the chain can
	// be got wrong. The order inside the message is the order every hop unpacks them:
	// DisplayController, ConsoleInputSource, ConsoleSink, DeviceManager.
	//
	// Like the power capability above, this process holds them only to pass them on. They are
	// minted exactly here and nowhere else - no syscall creates one - so the three that exist
	// after this line are the four that will ever exist.
	// ALLOC-OK: boot, minting the four privilege capabilities before userspace exists.
	let privileges: alloc::vec::Vec<Capability> = [PrivilegeKind::DisplayController, PrivilegeKind::ConsoleInputSource, PrivilegeKind::ConsoleSink, PrivilegeKind::DeviceManager].into_iter().map(|kind| Capability::new(Privilege::create(kind).expect("the four privilege capabilities, minted at boot before any userspace allocation") as Arc<dyn KernelObject>, Rights::TRANSFER | Rights::DUPLICATE)).collect();
	// ALLOC-OK: boot, before userspace exists - a tag on the same handover path.
	kernel_ep.send(Message::new(b"CONSOLECAPS".to_vec(), privileges)).map_err(|_| "failed to hand SystemManager the console capabilities")?;

	// THE BOOT WINDOW, IN THE ONE UNIT BOTH SIDES SPEAK.
	//
	// Userspace has to bound its own bring-up work - a driver that never answers must not be given
	// the whole boot - and until this message existed it had no way to know how long the boot was
	// allowed to take. The two units tried before this one both failed for the same reason: the
	// enforcer could not observe them. Seconds are not a fixed number of settle passes, and the
	// settle count itself was a local loop variable inside `supervise` that no syscall exposes.
	// Monotonic ticks are what `wait_any` already takes and what `clock()` already returns.
	//
	// TWO NUMBERS, NOT ONE, AND THE SECOND IS NOT REDUNDANT. The deadline is when THIS boot's window
	// closes and is what the first bind must respect, because that one really does compete with the
	// boot. The length is what a recovery an hour from now needs: a deadline that has passed is not
	// a budget, and `deadline - now` read at the moment of arrival measures what was LEFT of the
	// window rather than what the window is. A driver crashing after an hour of service would
	// otherwise be rebound against arithmetic about a boot that finished long ago.
	//
	// Last in the sequence, like every addition to this bootstrap: it is read positionally at every
	// hop, so anything inserted in the middle shifts every read after it and stops the chain where
	// it stands.
	// ALLOC-OK: boot, the last message of the hand-off, before userspace exists.
	let mut window_msg = alloc::vec::Vec::with_capacity(7 + 16);
	// ALLOC-OK: as above
	window_msg.extend_from_slice(b"BOOTWIN");
	// ALLOC-OK: as above
	window_msg.extend_from_slice(&boot_deadline.to_le_bytes());
	// ALLOC-OK: as above
	window_msg.extend_from_slice(&window_ticks.to_le_bytes());
	kernel_ep.send(Message::new(window_msg, alloc::vec::Vec::new())).map_err(|_| "failed to hand SystemManager the boot window")?;

	// WHICH VOLUME THE LOADER CHOSE, carried to whoever mounts one.
	//
	// A format cannot answer this. Two LiberFS volumes are told apart by uuid and by nothing else,
	// and two FAT volumes - a removable medium and a USB stick - are indistinguishable from their
	// BPBs, so a probe by format collapses roles and picks by arrival order again. The loader
	// verified an identity and this is it, unchanged.
	//
	// `ROOTSEL` + kind u32 + module u32 + uuid[16]. Last in the sequence, like every addition.
	let root = ROOT_SELECTION.lock().unwrap_or(bootproto::RootSelection { kind: bootproto::ROOT_NONE, module: 0, uuid: [0; 16] });
	// ALLOC-OK: boot, the last message of the hand-off, before userspace exists.
	let mut root_msg = alloc::vec::Vec::with_capacity(7 + 24);
	// ALLOC-OK: as above
	root_msg.extend_from_slice(b"ROOTSEL");
	// ALLOC-OK: as above
	root_msg.extend_from_slice(&root.kind.to_le_bytes());
	// ALLOC-OK: as above
	root_msg.extend_from_slice(&root.module.to_le_bytes());
	// ALLOC-OK: as above
	root_msg.extend_from_slice(&root.uuid);
	kernel_ep.send(Message::new(root_msg, alloc::vec::Vec::new())).map_err(|_| "failed to hand SystemManager the root selection")?;

	// THE FIRMWARE INTERPRETER'S PRIVILEGE, the fifth and last minted: what the ACPI service runs AML under - every
	// table read, region mapping, mediated access and report it makes is checked against it. Its own message
	// because `CONSOLECAPS` carries the most capabilities one message can, and last in the sequence like every
	// addition. ServiceManager keeps it and duplicates its copy for each start of the one service given it.
	// ALLOC-OK: boot, before userspace exists.
	let firmware = Capability::new(Privilege::create(PrivilegeKind::FirmwareInterpreter).expect("the firmware privilege, minted at boot before any userspace allocation") as Arc<dyn KernelObject>, Rights::TRANSFER | Rights::DUPLICATE);
	// ALLOC-OK: as above
	kernel_ep.send(Message::new(b"FIRMWARE".to_vec(), alloc::vec![firmware])).map_err(|_| "failed to hand SystemManager the firmware privilege")?;
	// THE CLOCK SOURCE'S PRIVILEGE, the sixth: what a Time and Alarm Device's driver hands the kernel the wall clock
	// under. Last, like every addition; ServiceManager hands it to DeviceManager, which duplicates it for that binding.
	// ALLOC-OK: boot, before userspace exists.
	let clock_source = Capability::new(Privilege::create(PrivilegeKind::ClockSource).expect("the clock-source privilege, minted at boot before any userspace allocation") as Arc<dyn KernelObject>, Rights::TRANSFER | Rights::DUPLICATE);
	// ALLOC-OK: as above
	kernel_ep.send(Message::new(b"CLOCKSRC".to_vec(), alloc::vec![clock_source])).map_err(|_| "failed to hand SystemManager the clock-source privilege")?;
	// THE HIBERNATION PRIVILEGE, the seventh: what the image component reads a snapshot and replaces memory under - the
	// widest authority there is, and one component's alone. Last; ServiceManager keeps it and duplicates it for each start
	// of that service.
	// ALLOC-OK: boot, before userspace exists.
	let hibernation = Capability::new(Privilege::create(PrivilegeKind::Hibernation).expect("the hibernation privilege, minted at boot before any userspace allocation") as Arc<dyn KernelObject>, Rights::TRANSFER | Rights::DUPLICATE);
	// ALLOC-OK: as above
	kernel_ep.send(Message::new(b"HIBERNATE".to_vec(), alloc::vec![hibernation])).map_err(|_| "failed to hand SystemManager the hibernation privilege")?;
	// PROCESSOR POWER'S TWO, the eighth and the ninth: what ProcessorPowerService installs the processors' tables under,
	// and what a service bounds every core's idle states under (AudioService, for playback). Last; ServiceManager keeps
	// both and duplicates each for its service's every start.
	// ALLOC-OK: boot, before userspace exists.
	let processor_power = Capability::new(Privilege::create(PrivilegeKind::ProcessorPower).expect("the processor-power privilege, minted at boot before any userspace allocation") as Arc<dyn KernelObject>, Rights::TRANSFER | Rights::DUPLICATE);
	// ALLOC-OK: as above
	kernel_ep.send(Message::new(b"PROCPOWER".to_vec(), alloc::vec![processor_power])).map_err(|_| "failed to hand SystemManager the processor-power privilege")?;
	// ALLOC-OK: boot, before userspace exists.
	let idle_latency = Capability::new(Privilege::create(PrivilegeKind::IdleLatency).expect("the idle-latency privilege, minted at boot before any userspace allocation") as Arc<dyn KernelObject>, Rights::TRANSFER | Rights::DUPLICATE);
	// ALLOC-OK: as above
	kernel_ep.send(Message::new(b"IDLELATENCY".to_vec(), alloc::vec![idle_latency])).map_err(|_| "failed to hand SystemManager the idle-latency privilege")?;
	Ok((kernel_ep, process))
}

// How long one drain of the settle loop may run before readiness is asked again.
//
// Small enough that "is a shell listening" is a poll rather than a single question at the end of the
// window, large enough that the answer is not being asked more often than the chain can change it.
// One tick is 10 ms on every target this kernel runs on.
const SETTLE_SLICE: u64 = 10;

// The end of the next slice, never past the window's own deadline.
fn settle_slice(deadline: u64) -> u64 {
	core::cmp::min(deadline, arch::apic::ticks().saturating_add(SETTLE_SLICE))
}

// DRIVE A SLICE, SERVICING THE FAULT QUEUE ONCE PER TICK INSIDE IT.
//
// The bring-up drains used to call `run_until_idle_until(settle_slice(..))` and service faults after
// it returned, which is once per SLICE - ten ticks - and M5's bound is once per TICK under any load.
// A continuously runnable workload keeps the scheduler inside one slice for the whole of it, so the
// bound the console loop already holds did not hold during bring-up, which is exactly when a driver
// first programs its device.
//
// The slice is unchanged as the READINESS cadence - the caller still asks its question every ten
// ticks - and what changes is that the drain inside it is now a tick at a time with the drain of the
// controller's queue between them. A pass that settles halts rather than spinning the rest of the
// slice out, which is what the console loop does and for the same reason.
fn drive_slice(bound: u64) {
	while arch::apic::ticks() < bound {
		let settled: bool = sched::run_until_idle_until(arch::apic::ticks().saturating_add(1));
		crate::iommu::service_faults_if_due();
		// Settled: a one-shot for the end of this slice, or earlier for whatever the boot processor wakes
		// for anyway.
		if settled {
			crate::idle::halt(Some(bound), sched::runnable);
		}
	}
}

// Drain the crash-notify channel and report whether the process `koid` faulted.
// Each record fault::notify_crash sends is [koid u64 LE][kind u64 LE].
fn crash_seen(crash_rx: &object::channel::Channel, koid: u64) -> bool {
	let mut found = false;
	while let Ok(message) = crash_rx.recv() {
		if message.bytes.len() >= 8 {
			let crashed = u64::from_le_bytes([message.bytes[0], message.bytes[1], message.bytes[2], message.bytes[3], message.bytes[4], message.bytes[5], message.bytes[6], message.bytes[7]]);
			if crashed == koid {
				found = true;
			}
		}
	}
	found
}

// How many child Domains the root Domain has.
//
// THE POINT WHERE THE RETRY LADDER STOPS APPLYING is a CHANGE in this number. SystemManager creates
// one child Domain and spawns ServiceManager into it, early - so a manager that faults after that
// leaves a branch full of running processes with no owner. Starting a replacement beside it would
// be two managers over one tree, which is worse than starting again, and the supervisor contract says so in
// as many words: the pre-online ladder applies only BEFORE the control-plane Domain exists.
//
// Counted rather than tested for emptiness, and compared against what was there when the ladder
// began, so the rule says "the last attempt built a branch" and not "somebody, at some point, made
// a Domain". Read-only on purpose: the kernel decides to escalate; it does not go tidying userspace
// up, and the branch's owner is the one that tears it down.
fn root_child_domains() -> usize {
	let mut total: usize = 0;
	let mut at: usize = 0;
	loop {
		let mut batch: [Option<alloc::sync::Arc<object::domain::Domain>>; 8] = [const { None }; _];
		let (written, next) = sched::root_domain().children_from(at, &mut batch);
		total += written;
		if written == 0 && next == at {
			return total;
		}
		at = next;
	}
}

// Supervise a critical process (SystemManager) through the recovery ladder: each round, `spawn` it
// (returning its report endpoint and its process, or None if it could not be spawned), then drive
// the system until the interactive shell is listening. Returns true as soon as a round gets that
// far, or false once every attempt - the original plus `max_restarts` recovery restarts - has
// failed, at which point the caller escalates (reboot as the last resort). This is the kernel's one
// minimal rescue mechanism, the single exception to "the kernel is pure mechanism".
//
// A ROUND ENDS WHEN THE SHELL IS LISTENING, not when one pass of the scheduler left the manager
// standing. All three ports used to wait for readiness AFTER the ladder had already returned
// success - x86_64 inside `console_shell_loop`, the other two in a loop of their own - so a boot
// whose chain never came up was a boot the ladder had called good, and the two hand-rolled tails
// printed "settled" over it. Inside the attempt the three outcomes are distinct and each is honest:
// the shell attaches and the round succeeded; the manager faults or ends while the wait runs and
// the ladder retries; the budget runs out and the round FAILED, which is not a boot that settled.
//
// `window_ticks` is a caller's number because the machines differ by an order of magnitude: riscv64
// under TCG needs far longer than x86_64 does. A number that differs by target is a parameter, not a
// reason for three functions.
//
// IT IS A DURATION IN TICKS AND IT USED TO BE A COUNT OF LOOP PASSES, and the difference is what
// makes it usable outside this function. `for _ in 0..settle_rounds { run_until_idle(); .. }` is a
// local counter: a round is not a fixed amount of time - `idle_halt()` wakes on any interrupt - so
// "300 rounds is about N seconds" stopped being true on a busier machine, and nothing outside this
// loop could read it, convert it or wait on it. A budget in a unit the enforcer cannot observe is
// not a budget, and userspace's whole loop is already built on absolute tick deadlines.
//
// EACH ATTEMPT COMPUTES ONE ABSOLUTE DEADLINE and the loop ends on it. That value is the one thing
// called "the boot window" on both sides of the hand-off; publishing a second one beside this loop
// would leave two authorities over it, disagreeing the first time a round took longer than the last.
// `spawn` is handed this attempt's absolute deadline and the window it was computed from, because
// the boot budget has to cross the hand-off with the bootstrap and there is no later message to put
// it in - see `spawn_system_manager`.
fn supervise(crash_rx: &object::channel::Channel, max_restarts: u32, window_ticks: u64, mut spawn: impl FnMut(u64, u64) -> Option<(alloc::sync::Arc<object::channel::Channel>, alloc::sync::Arc<object::process::Process>)>) -> bool {
	use object::KernelObject;
	let branches_before: usize = root_child_domains();
	for attempt in 0..=max_restarts {
		// A RETRY IS ONLY HONEST WHILE THERE IS NOTHING TO RETRY BESIDE. See above: once the last
		// attempt built the control-plane branch, the ladder is over and the caller reboots.
		if attempt > 0 && root_child_domains() > branches_before {
			serial_println!("recovery: a control-plane branch is already running - not starting a second SystemManager beside it");
			return false;
		}
		// NO PROCESS IS A SPAWN THAT DID NOT HAPPEN, not a process that behaved.
		//
		// This read `koid == 0 || !crash_seen(..)` and returned true for both, so the one gate the
		// recovery ladder has reported SUCCESS when nothing had been started - and the boot then
		// carried on as though userspace were up. A failed spawn is a failed attempt: retry it like
		// a crash, and let the ladder run out if it keeps failing.
		// THE WINDOW OPENS BEFORE THE SPAWN, NOT AFTER IT.
		//
		// `started` used to be taken after the process was loaded and its first drain had run, so
		// the budget excluded the part of the boot this function is most responsible for. It also
		// meant the deadline did not exist yet when the bootstrap was assembled - and the bootstrap
		// is where it has to be published, because DeviceManager cannot derive a bind budget from a
		// number the kernel keeps to itself.
		//
		// ONE VALUE, TWO READERS. The loop below ends on this deadline and the hand-off carries the
		// same one. Computing it twice - once here and once for userspace - is two authorities over
		// one window that agree only until a round runs long.
		let started = arch::apic::ticks();
		let deadline = started.saturating_add(window_ticks);
		let Some((reports, process)) = spawn(deadline, window_ticks) else {
			serial_println!("recovery: SystemManager did not start (attempt {} of {})", attempt + 1, max_restarts + 1);
			continue;
		};
		let koid = process.header().koid();
		// BOUNDED BY THIS ATTEMPT'S WINDOW, like the wait below - and this is where the boot was
		// being lost.
		//
		// `run_until_idle` returns only when nothing is runnable AND nothing is waiting on a
		// deadline. The service set never reaches that state: virtio-gpu polls its display size on
		// a short repeating timer, which is stated twelve lines into `boot_userspace` and was not
		// carried here. So this drain never returned, on any default boot. The whole system ran
		// INSIDE it - drivers bound, DHCP completed, the shell printed its prompt - while the loop
		// below, which asks whether a shell is listening and decides the boot has settled, was
		// never reached at all. Nothing after it ran either: no readiness, no `SYSTEM_IS_UP`, and no
		// `dma_policy::report`, which is the isolation summary M0159's gate requires of an ordinary
		// boot and the reason it could not find one.
		//
		// A machine that works is not the same as a boot that settled, and this is the difference.
		//
		// AND A SLICE, NOT THE WHOLE WINDOW. Bounding it by `deadline` fixes the hang and replaces
		// it with a second one exactly as fatal: this drain returns only when the deadline has
		// passed, and the wait below is `while ticks < deadline`, so the readiness check would never
		// be reached either - the boot would end having never once asked whether a shell was
		// listening. The drain is asked for a slice; the loop below asks for the rest, a slice at a
		// time, and looks in between.
		// AND THE FAULT QUEUE IS SERVICED DURING BRING-UP TOO (added 2026-09-03, made per-tick
		// 2026-09-03).
		//
		// The one-tick bound this drain gives a live fault was written into the CONSOLE loop, which
		// is entered only after userspace has come up. Everything before it - drivers binding,
		// services starting, a recovery round - ran through the two drains in this function and
		// serviced nothing, so a protected endpoint that faulted while it was starting kept
		// mastering the bus for the whole boot window rather than for at most a tick. Servicing
		// AFTER the slice made that "once per ten ticks", which is not the bound M5 states; see
		// `drive_slice`.
		drive_slice(settle_slice(deadline));
		if crash_seen(crash_rx, koid) {
			serial_println!("recovery: SystemManager (koid {}) faulted - starting a recovery SystemManager (attempt {} of {})", koid, attempt + 1, max_restarts + 1);
			continue;
		}
		// ENDED IS AS GONE AS FAULTED, and the crash channel only reports the second.
		//
		// Since M11 SystemManager is RESIDENT: it owns the control-plane branch for the life of the
		// system and is not supposed to end at all. A round that leaves it terminated is therefore
		// a failed round, not a quiet success - and reported as success it would put the machine
		// into exactly the state the resident-manager watch exists to catch, one step earlier and
		// with nothing watching yet.
		if process.is_terminated() {
			serial_println!("recovery: SystemManager (koid {}) ended before the system was up (attempt {} of {})", koid, attempt + 1, max_restarts + 1);
			continue;
		}
		// DRIVE THE CHAIN UNTIL THE SHELL IS LISTENING. The reports are drained as they arrive,
		// because the endpoint is bounded and a full one would block the manager that is writing to
		// it - so this is the boot log and the backpressure relief in one loop.
		let mut listening = false;
		let mut gone = false;
		// WHETHER THE CHAIN SAID ANYTHING AT ALL in this window - see the silent-window dump below.
		let mut heard = false;
		loop {
			// BOUNDED, and bounded by a SLICE rather than by the window.
			//
			// A thread that yields and requeues itself keeps this core's run queue non-empty for as
			// long as it likes, so the unbounded form never comes back to look at the deadline -
			// which is the shape of a boot that is failing to settle. But `run_until_idle_until`
			// returns only when its bound has PASSED, so handing it the window's own deadline means
			// exactly one look, taken after the window is over. Every service in this chain parks on
			// a timer, so that is what happens on every real boot: the drain consumed the whole
			// budget and the question below was asked once, too late to answer yes.
			//
			// A slice is what makes this a poll. It costs one extra look every `SETTLE_SLICE` ticks
			// and it is the difference between a readiness check and a formality.
			// The same, on the slice this loop polls with: bring-up is where a driver first
			// programs its device, so it is where a fault first arrives.
			drive_slice(settle_slice(deadline));
			while let Ok(message) = reports.recv() {
				heard = true;
				serial_println!("userspace: {}", core::str::from_utf8(&message.bytes).unwrap_or("<bad>"));
			}
			if console_input::shell_listening() {
				listening = true;
				break;
			}
			// THE MANAGER IS CHECKED ACROSS THE WAIT, not only before it. Bringing the chain up is
			// where it does its work, so it is also where it faults - and a fault noticed only at
			// the end of the budget is a retry that waited for nothing.
			if crash_seen(crash_rx, koid) || process.is_terminated() {
				gone = true;
				break;
			}
			if arch::apic::ticks() >= deadline {
				break;
			}
			// ONE SLICE AT MOST, AND NEVER PAST THE WINDOW: the readiness question is asked again then.
			crate::idle::halt(Some(settle_slice(deadline)), sched::runnable);
		}
		if listening {
			// WHAT THE WINDOW ACTUALLY COST, printed every boot rather than measured once.
			//
			// The three targets' budgets are numbers somebody has to choose, and a number chosen
			// once from a single measurement decays the moment a machine or an emulator changes.
			// This is the measurement, in the log, on every boot: a budget being approached is
			// visible before it is exceeded.
			serial_println!("recovery: the chain settled in {} of {} tick(s) of this target's boot window", arch::apic::ticks().saturating_sub(started), window_ticks);
			// A shell is listening: there is nothing left to watch for.
			SHELL_WATCH.store(0, Ordering::Relaxed);
			return true;
		}
		if gone {
			serial_println!("recovery: SystemManager (koid {}) is gone while the chain was coming up (attempt {} of {})", koid, attempt + 1, max_restarts + 1);
			continue;
		}
		serial_println!("recovery: no interactive shell within this target's boot window of {} tick(s)", window_ticks);
		// A CHAIN THAT NEVER SPOKE IS ITS OWN CASE, and the only evidence of it is what was parked.
		//
		// A window that closes without a shell is common and mostly harmless: a CD-ROM volume, a
		// console that attaches late, a loaded host - and in every one of those the chain has said
		// plenty, starting with the log service. A window in which it said NOTHING is a boot that
		// stopped before its first service, and on 2026-11-08 one did - the only one in every boot
		// log kept - on an aarch64 guest that sixty-one targeted boots afterwards could not stop
		// again. Its log had nothing after the kernel's own lines, so nothing could be said about
		// where it stopped.
		//
		// So the scheduler's list of parked threads, with their processes' names, is printed HERE
		// and only here: no other boot changes, and the next one that stops this way says where.
		if !heard {
			serial_println!("recovery: and the chain reported nothing in the whole window - what every parked thread waits on:");
			// The cores first - see `watch_for_a_shell`.
			sched::dump_cores("the boot chain was silent for its whole window");
			sched::dump_unstarted("the boot chain was silent for its whole window");
			sched::dump_blocked("the boot chain was silent for its whole window");
			sched::dump_processes("the boot chain was silent for its whole window");
		}
		// A LIVE CONTROL PLANE IS NOT A FAILED BOOT, and treating it as one reboots a working
		// machine.
		//
		// The window closing without a shell means one of two things, and only one of them is a
		// failure. If SystemManager faulted or ended, the branch above has it. If it is still
		// running - which is what the retry ladder itself discovers one line later, when the next
		// attempt refuses to start a second manager beside the branch that is already there - then
		// the system came up and the console has not attached YET: a machine whose volume is a
		// CD-ROM, an emulated target, a host under load. Retrying that spawns nothing, exhausts the
		// ladder, and calls `arch::reset()` on a system that was working.
		//
		// So the boot is up, said as the weaker claim it is. The isolation report and the resident-
		// manager watch belong to a machine that is running, and a shell that attaches after this
		// point still works - `console_shell_loop` is what feeds it.
		// THE ISOLATION REPORT IS NOT GATED ON THIS, AND MUST NOT BE. Reaching this line says the
		// machine is up, not that DeviceManager has finished binding - so the summary that follows
		// can be taken while a driver is still on its way to the bus. That is a real gap and it is
		// closed where it lives, in `dma_policy`: a summary already printed retracts itself the
		// moment a later device is admitted untranslated. Gating the return on a readiness message
		// instead was tried twice and is wrong both ways round - it reboots a working machine whose
		// console never attaches, and the only channel that could carry the message is a POSITIONAL
		// handshake whose ninth reader does not exist.
		if !process.is_terminated() && !crash_seen(crash_rx, koid) {
			serial_println!("recovery: SystemManager (koid {}) is running, so the system is up without an attached shell", koid);
			// AND WATCHED FOR ONE WHOLE WINDOW MORE, if the chain had spoken - see `watch_for_a_shell`. A chain
			// that said nothing has had its list above.
			SHELL_WATCH.store(if heard { deadline.saturating_add(window_ticks) } else { 0 }, Ordering::Relaxed);
			return true;
		}
		serial_println!("recovery: and SystemManager is gone with it (attempt {} of {})", attempt + 1, max_restarts + 1);
	}
	false
}

// ROUTE EVERY HOT-PLUG PORT'S INTERRUPT, so a device plugged into a live machine is NOTICED.
//
// THE PORT ASSERTS AND THE SLOT SAYS WHAT HAPPENED, which is why this is two steps and not one: a
// root port raises its legacy INTx when a slot's status changes, and WHICH change it was is in the
// slot's own registers. The handler below reads them; this is what makes it run.
//
// INTx AND NOT MSI, deliberately. Every other interrupt this kernel takes is per-device MSI-X,
// because a driver owns the device and a shared line is a storm nobody can attribute. A root port
// has no driver and no MSI-X table of its own to program, and its event rate is bounded by how fast
// a person can plug things in - so the legacy line is the right one, and the interrupt-disable bit
// this kernel sets on every endpoint is cleared here for exactly these functions.
// WHERE EXTENDED CONFIG SPACE IS, ON THE ONE ARCHITECTURE THAT HAS TO BE TOLD.
//
// The other two ports reach config space through an ECAM window already and can read a function's
// whole four kilobytes; x86_64 reaches it through the legacy port pair, which carries eight bits of
// register number and stops at 0xFF. Every PCIe EXTENDED capability begins at 0x100 - Advanced Error
// Reporting is the first of them - so surfacing an AER record here needs the memory-mapped window,
// and where that window is is a thing only firmware knows: ACPI's MCFG table is where it says so.
//
// BEFORE ANY PROCESS ADDRESS SPACE EXISTS, which is why it is called here and not from the first
// reader. The scratch mapping it makes has to sit in the kernel half every address space shares, and
// a page-table chain materialised later reaches only the address space that made it.
//
// AND A MACHINE WITH NO MCFG IS NOT A FAILURE. It is a machine whose extended capabilities this
// kernel cannot read, which is SAID once at boot - a reader that guessed a base would be reading
// whatever the map holds there and reporting it as an error status.
#[cfg(all(not(test), target_arch = "x86_64"))]
fn init_extended_config(bi: &'static BootInfo) {
	{
		if bi.rsdp == 0 {
			serial_println!("pci: no ACPI RSDP, so no MCFG and no extended config space");
			return;
		}
		let Some(mcfg) = smp::acpi_table(bi.rsdp, b"MCFG") else {
			serial_println!("pci: the firmware published no MCFG, so extended config space is unavailable");
			return;
		};
		// The 36-byte ACPI header, then eight reserved bytes, then 16-byte allocation entries.
		const HEADER: usize = 36 + 8;
		const ENTRY: usize = 16;
		let mut at = HEADER;
		while at + ENTRY <= mcfg.len() {
			let entry = &mcfg[at..at + ENTRY];
			let base = u64::from_le_bytes(entry[0..8].try_into().unwrap_or([0; 8]));
			let segment = u16::from_le_bytes(entry[8..10].try_into().unwrap_or([0; 2]));
			let (first, last) = (entry[10], entry[11]);
			// SEGMENT ZERO AND NOTHING ELSE. A second segment is a second config space with its own
			// bus numbering, and this kernel's device addresses carry no segment - so a window for
			// one would be a window whose addresses mean something else.
			if segment == 0 {
				arch::pci::set_ecam_window(base, first, last);
				return;
			}
			at += ENTRY;
		}
		serial_println!("pci: the MCFG table describes no segment 0, so extended config space is unavailable");
	}
}

// Bind every hot-plug slot's interrupt, on whatever this machine's controller is.
//
// THE WALK IS THE SAME ON ALL THREE PORTS AND THE ARMING IS NOT, which is why only the arming is
// behind the HAL. Each backend's `arm_slot_interrupt` answers the number it bound, or `None` for a
// port that raises nothing - a function with no interrupt pin, a board whose tree routes it
// nowhere - and either way the slot is still read on the idle pass, so a machine that arms nothing
// notices an arrival a pass later rather than not at all.
#[cfg(not(test))]
pub(crate) fn arm_hot_plug_interrupts() {
	let mut ports: [Option<arch::pci::HotPlugPort>; arch::pci::MAX_HOT_PLUG_PORTS] = [None; arch::pci::MAX_HOT_PLUG_PORTS];
	let count = arch::pci::hot_plug_ports(&mut ports);
	for port in ports.iter().take(count).flatten() {
		match arch::pci::arm_slot_interrupt(port, wired_line_interrupt) {
			Some(number) => serial_println!("pci: hot-plug port {:02x}:{:02x}.{} raises interrupt {number}", port.bus, port.dev, port.func),
			None => {
				serial_println!("pci: hot-plug port {:02x}:{:02x}.{} is routed to no interrupt - its slot is polled only", port.bus, port.dev, port.func);
				// POLLED ONLY, so the idle boot processor wakes for it at the housekeeping bound.
				idle::add_housekeeping(idle::HOUSEKEEPING_HOT_PLUG);
			}
		}
	}
}

// What the bus reported about itself: an error record, and a power-management event.
//
// POLLED AND NOT INTERRUPT-DRIVEN, AND THE REASON IS THAT THE BITS ARE STICKY. An AER status bit
// stays set until somebody writes a one to it, so a record read a second late is the same record - a
// missed interrupt costs latency and never evidence, which is not true of the slot's presence bits
// next door. So this pays for itself on the pass the machine was going to take anyway.
//
// AND IT COSTS NOTHING ON A MACHINE THAT REPORTS NOTHING. The list of functions that can report an
// error is fixed at the scan; a machine where none does polls an empty list.
//
// EVERY RECORD IS SAID, INCLUDING THE CORRECTABLE ONES. A corrected error is not a failure - the
// hardware fixed it - but a link that corrects a rising number of them is a link about to stop
// working, and the record is the only warning anybody gets. A machine that only reported the fatal
// ones would report nothing until the disk went away.
// AND IT RUNS ON EVERY PORT. Reading an error record is reading config space, which every backend
// here does - the x86_64 one had to be taught to reach past 0xFF and the other two reach the whole
// four kilobytes already. A machine whose errors are only noticed on one architecture is a machine
// whose other two are the ones nobody would ever hear about.
#[cfg(not(test))]
fn settle_pci_faults() {
	{
		let quiet = arch::pci::ErrorRecord { bus: 0, dev: 0, func: 0, correctable: 0, uncorrectable: 0, fatal: false };
		let mut records = [quiet; arch::pci::MAX_ERROR_REPORTERS];
		let count = arch::pci::poll_errors(&mut records);
		for record in records.iter().take(count) {
			if record.correctable != 0 {
				serial_println!("pci: {:02x}:{:02x}.{} corrected {} ({:#010x})", record.bus, record.dev, record.func, arch::pci::correctable_name(record.correctable), record.correctable);
			}
			if record.uncorrectable == 0 {
				continue;
			}
			serial_println!("pci: {:02x}:{:02x}.{} reported {} ({:#010x}){}", record.bus, record.dev, record.func, arch::pci::uncorrectable_name(record.uncorrectable), record.uncorrectable, if record.fatal { " - FATAL" } else { "" });
			if !record.fatal {
				continue;
			}
			// A FATAL ERROR QUARANTINES THE FUNCTION AND RESETS NOTHING. `device::fault` clears its
			// bus mastering and tells whoever binds drivers; what it does NOT do is retrain the link
			// or reset the secondary bus, because both reach every other function behind the port -
			// so a disk that failed would take a working network card with it.
			match device::fault(record.bus, record.dev, record.func) {
				Some(index) => serial_println!("pci: device {index} is quarantined - it no longer masters the bus and nothing will bind it"),
				None => serial_println!("pci: the function that reported it is not in this kernel's inventory, so there is nothing to quarantine"),
			}
		}

		let mut events = [arch::pci::PowerEvent { bus: 0, dev: 0, func: 0, requester: 0 }; arch::pci::MAX_HOT_PLUG_PORTS];
		let count = arch::pci::poll_power_events(&mut events);
		for event in events.iter().take(count) {
			// NOTICED AND NOT ACTED ON, which is this item's own scope: what a wake MEANS belongs to
			// a power policy, and there is not one. What a port can say is that a function behind it
			// asked to be woken and which one, and saying it is what makes the policy writable later.
			serial_println!("pci: {:02x}:{:02x}.{} received a power-management event from {:02x}:{:02x}.{}", event.bus, event.dev, event.func, (event.requester >> 8) as u8, ((event.requester >> 3) & 0x1F) as u8, (event.requester & 0x7) as u8);
		}
	}
}

// A WIRED LINE THIS KERNEL ANSWERS ITSELF: the console UART's receive interrupt, a hot-plug port's, or -
// where a port delivers them under one number, as riscv64 delivers every wired line as `WIRED_EID` -
// both at once. So ONE handler answers them all and every arming passes it: registering it again for
// the same number replaces it with itself, whichever arming ran first. Each half costs a register read
// when it has nothing to do.
//
// It drains the UART's receive FIFO into the console input, and reads EVERY SLOT AND NOT THE ONE THAT
// ASSERTED, because a legacy line is SHARED: two root ports on one line are indistinguishable from
// here, and reading them all is both correct and cheap - there are at most eight, and each is two
// config reads.
#[cfg(not(test))]
fn wired_line_interrupt(_number: u32) {
	while let Some(byte) = arch::serial::read_byte() {
		console_input::feed_serial(byte);
	}
	settle_hot_plug();
}

// The same work, from the idle hook.
//
// A FALLBACK AND NOT A DUPLICATE. A shared legacy line can be missed - two ports asserting together,
// a level-triggered line one handler already cleared - and a device nobody noticed is the one failure
// this whole path exists to prevent. The poll costs two config reads per port per idle pass and
// reports nothing when nothing changed.
// AND EVERY PORT KEEPS IT, including the two that now arm their own controllers. The slot protocol
// is config space and nothing else, so the poll is the same work on all three; what differs is only
// how the line that says "look now" is delivered. A port whose tree routes its pin nowhere, or a
// function with no interrupt pin at all, is noticed here a pass later rather than not at all.
#[cfg(not(test))]
fn settle_hot_plug() {
	{
		let mut changes = [arch::pci::SlotChange { bus: 0, dev: 0, func: 0, secondary: 0, what: arch::pci::SlotEvent::Quiet }; arch::pci::MAX_HOT_PLUG_PORTS];
		let count = arch::pci::poll_slots(&mut changes);
		for change in changes.iter().take(count) {
			// A DEVICE APPEARS BEHIND THE PORT AND NOT AT IT. The port is a bridge; what was plugged in
			// is function zero of device zero on the bus it forwards to, which is the address the slot's
			// own secondary bus number names.
			match change.what {
				arch::pci::SlotEvent::Arrived => match device::arrive(change.secondary, 0, 0) {
					Some(index) => serial_println!("pci: a device arrived in the slot behind {:02x}:{:02x}.{} - device {index}", change.bus, change.dev, change.func),
					None => serial_println!("pci: something arrived in the slot behind {:02x}:{:02x}.{} and this kernel resolved nothing for it", change.bus, change.dev, change.func),
				},
				// THE REQUEST IS WHERE THE COORDINATION BEGINS. The device is still there and still
				// mapped; what this does is take it OFF THE INVENTORY and tell whoever binds drivers,
				// which is what starts the stop. The slot is powered down later, when nothing holds the
				// device any more - see `retire_requested_slots`.
				arch::pci::SlotEvent::RemovalRequested => match device::depart(change.secondary, 0, 0) {
					Some(index) => {
						device::request_slot_retirement(index, change.bus, change.dev, change.func);
						serial_println!("pci: the removal of device {index} was requested at the slot behind {:02x}:{:02x}.{}", change.bus, change.dev, change.func);
					}
					None => {
						// NOTHING IS BOUND TO IT, so there is nothing to coordinate with: the slot may go
						// down now.
						arch::pci::set_slot_power(change.bus, change.dev, change.func, false);
						serial_println!("pci: the slot behind {:02x}:{:02x}.{} was asked to empty and nothing in this kernel's inventory held it", change.bus, change.dev, change.func);
					}
				},
				arch::pci::SlotEvent::Departed => {
					match device::depart(change.secondary, 0, 0) {
						Some(index) => serial_println!("pci: device {index} left the slot behind {:02x}:{:02x}.{}", change.bus, change.dev, change.func),
						None => serial_println!("pci: the slot behind {:02x}:{:02x}.{} is empty", change.bus, change.dev, change.func),
					}
					// AND THE SLOT COMES BACK UP, so the next device plugged into it is seen. A slot left
					// powered down after a removal is a slot that works exactly once.
					arch::pci::set_slot_power(change.bus, change.dev, change.func, true);
				}
				arch::pci::SlotEvent::Quiet => {}
			}
		}
		// AND A REQUESTED REMOVAL IS COMPLETED WHEN NOTHING HOLDS THE DEVICE, which is the answer to the
		// button and the one thing that must not be said early.
		for (bus, dev, func) in device::retire_requested_slots() {
			serial_println!("pci: nothing holds the device behind {bus:02x}:{dev:02x}.{func} any more - powering the slot down");
			arch::pci::set_slot_power(bus, dev, func, false);
		}
	}
}

// THE CONSOLE UART'S RECEIVE INTERRUPT, on every port: a typed byte reaches the shell at once, and wakes
// an idle machine that takes no periodic tick to find it by. Each port arms the line its machine gives
// the UART it writes to - COM1's IRQ 4 through the I/O APIC, the PL011's SPI through the GIC, the 16550's
// APLIC source - and answers the identity an idle core's record names it by, which the line below says.
// A port that finds no line keeps the poll, and its idle boot processor then sleeps one tick at most,
// the latency the poll had while every core took a tick.
//
// THE LINE IS THE KERNEL'S UNTIL A HANDOFF TAKES THE PORT - COM1 through its claim, the ports' UARTs
// through their drivers' - and the handler below reaches the UART only through `read_byte`, which is
// where such a handoff leaves the port alone.
#[cfg(not(test))]
fn arm_console_interrupt() {
	match arch::serial::arm_rx_interrupt(wired_line_interrupt) {
		Ok(identity) => serial_println!("console: typed input raises interrupt {identity}"),
		Err(why) => {
			serial_println!("console: typed input is polled - {why}");
			idle::console_polled();
		}
	}
}

// THE ONE BOOT TAIL, called by all three entries once their machine is up.
//
// Bring the userspace system up under SystemManager-crash recovery and hand control to the
// interactive shell. The kernel registers a crash-notify channel and supervises SystemManager: if
// it faults, ends, or never brings the chain as far as a listening shell, the kernel starts a
// recovery SystemManager, up to a few times, and reboots as the last resort.
//
// WHAT EACH PORT KEEPS FOR ITSELF is the machine: firmware hand-off, memory, per-CPU, the interrupt
// controller, the timer, device discovery, and its own console arrangement - interrupt-driven on
// x86_64, polled on the other two. What is here is the part that carries POLICY, and it used to
// exist three times: x86_64 called this, and aarch64 and riscv64 hand-rolled a settle loop and then
// called `console_shell_loop` directly. Those two therefore had no recovery ladder, no crash-notify
// channel, no ended-is-as-gone-as-faulted check, no rule that the ladder stops once a control-plane
// branch exists, and no idle hook - so a SystemManager lost after boot left an ownerless control
// plane on two targets of three and nothing noticed. None of that machinery needed porting: it
// carries no `cfg` and compiled on every target already. Two entries simply did not call it.
//
// `window_ticks` is how long the readiness wait may take on this machine (see `supervise`).
//
// THE ARCHITECTURE IS NOT NEWS ON ITS OWN LOG. Every forwarded userspace line carried the port's
// name - `x86_64: userspace: Shell: online` - on a machine that has exactly one architecture, in a
// serial log that belongs to one boot of it. The prefix that says which of the three produced a log
// is the log's own name, not a repetition on every line inside it.
// WHAT THIS MACHINE IS, printed once by every port rather than by one of them.
//
// Both lines are baselines: "every bus-mastering device is untranslated" and "one node, no locality"
// are facts about the machine rather than absences of news, and a report that is always there is
// what makes a later change worth reading. Placed in the shared tail because a report only x86
// printed would be a report that says nothing about the ports most likely to differ.
// WHAT THE LOADER CHOSE, kept so the boot chain can hand it to whoever mounts volumes.
//
// The loader decided; this is only carrying it. Re-deriving it here from the modules and the medium
// is exactly what the field exists to stop - two readers of one medium can reach two answers.
static ROOT_SELECTION: crate::sync::SpinLock<Option<bootproto::RootSelection>> = crate::sync::SpinLock::new(None);

// ADOPT WHAT THE LOADER DECIDED, AND SAY WHICH IT WAS - from whichever prologue this port enters by.
//
// `kmain` is x86_64's alone; aarch64 and riscv64 enter `arch::boot::*_main` and neither read the
// field. So on two of three ports the loader computed a selection, put it in `BootInfo`, handed it
// over - and nothing ever looked. `ROOT_SELECTION` stayed `None`, the boot chain told StorageService
// that nothing had been promoted, and the only reason no port noticed is that StorageService used to
// mount the first block device whatever it was told. That is the fallback P02M0164's M2 exists to
// remove, so removing it is what made the gap visible.
pub(crate) fn adopt_root_selection(root: bootproto::RootSelection) {
	match root.kind {
		bootproto::ROOT_BLOCK => serial_println!("boot: the system volume is a paired block volume"),
		bootproto::ROOT_EMBEDDED => serial_println!("boot: the system volume is the verified image the medium carries"),
		_ => serial_println!("boot: no system volume was promoted"),
	}
	ROOT_SELECTION.lock().replace(root);
}

#[cfg(not(test))]
fn report_machine() {
	// The cores are bound to their nodes only now, after bring-up has established which of them
	// answered. Firmware describes processors it believes exist; this binds the ones that are here.
	let bound = smp::numa::bind_online();
	if bound > 0 {
		serial_println!("numa: {bound} of {} core(s) bound to a node", smp::cpu_count());
	}
	mem::numa::report();
}

// THE MEASUREMENT'S ANCHOR AND ITS BUFFER, on the boot a trace tool asked for and no other - every port's, since the
// account is checked on the emulated ports too: the calibrated counter frequency the host converts the ring-3 `\x1ePERF`
// markers by, and the frame account's buffer.
#[cfg(not(test))]
pub(crate) fn announce_measurement() {
	if arch::boot_profile() == Some("development-trace") {
		serial_println!("\x1ePERF tsc_hz {}", arch::tsc::hz());
	}
	perf::init();
}

#[cfg(not(test))]
pub(crate) fn boot_userspace(window_ticks: u64) {
	report_machine();
	const MAX_RESTARTS: u32 = 3;
	// Pump the serial console from the scheduler's idle spin: virtio-gpu polls its
	// display size on a short repeating timer, so run_until_idle never returns and the
	// BSP would never reach console_shell_loop to poll the UART. The idle hook keeps
	// serial input live regardless (the keyboard is interrupt-driven and unaffected),
	// and it is what watches for a resident SystemManager going away later.
	// EVERY PORT ARMS ITS HOT-PLUG SLOTS, AND THIS IS WHERE, because it is the one place all three
	// reach: `boot_main` is x86_64's alone and the other two prologues call straight in here. How a
	// port arms is its own business - x86_64 routes the line firmware wrote into config space
	// through an I/O APIC, and the two device-tree ports resolve the same function's pin through
	// the host bridge's `interrupt-map` and arm the controller the tree names.
	//
	// AND IT SITS BESIDE THE IDLE HOOK ON PURPOSE. The two are halves of one mechanism: the
	// interrupt says "look now" and the poll below is what notices an arrival the interrupt missed,
	// which on a shared line is a case every port has. Arming after the device inventory is built
	// and before userspace exists means the first slot event a running machine can produce already
	// has somewhere to go.
	arm_console_interrupt();
	arm_hot_plug_interrupts();
	sched::set_idle_hook(serial_console_pump);
	let (crash_tx, crash_rx) = object::channel::Channel::create();
	fault::set_crash_notify(crash_tx);
	let up = supervise(&crash_rx, MAX_RESTARTS, window_ticks, |deadline, window| match spawn_system_manager(deadline, window) {
		Ok((ep, process)) => Some((ep, process)),
		Err(reason) => {
			serial_println!("recovery: could not start SystemManager: {}", reason);
			None
		}
	});
	if up {
		// AND NOW THE DMA ISOLATION STATE, because now it is a fact. The devices bound while the
		// service set came up, so this is the first point at which "is anything reaching memory
		// untranslated" - and therefore what the controller is actually doing - has an answer.
		// See `dma_policy::report`.
		dma_policy::report();
		// SET HERE AND NOT BEFORE. From this point a SystemManager that ends is a control plane
		// with no owner, and the idle hook reboots rather than letting the machine run on as though
		// somebody were still supervising. Before the shell is listening there is nothing to own.
		SYSTEM_IS_UP.store(true, core::sync::atomic::Ordering::Relaxed);
		console_shell_loop();
		fault::clear_crash_notify();
	} else {
		fault::clear_crash_notify();
		// AND THE ISOLATION STATE HERE TOO, because this is the branch where a reader most needs it
		// and the one where it was never said. The report was on the success path alone, so a boot
		// that could not stabilize userspace - the case somebody is reading the log to diagnose -
		// carried no record of which devices had been admitted to master the bus untranslated, even
		// though every one of them was admitted before this point. Whatever bound, bound.
		dma_policy::report();
		serial_println!("recovery: SystemManager could not be stabilized after {} attempts - rebooting", MAX_RESTARTS + 1);
		power::reset();
	}
}

// Fill a MemoryObject's frames with `data` (the tail of the last page is left as
// allocated) by writing through the HHDM. The object is not mapped into any
// address space here, so its physical frames are reached directly.
fn copy_into_object(object: &alloc::sync::Arc<object::memory_object::MemoryObject>, data: &[u8]) {
	let hhdm = mem::hhdm_offset();
	let page = mem::frame::PAGE_SIZE as usize;
	for (i, &phys) in object.frames().iter().enumerate() {
		let start = i * page;
		if start >= data.len() {
			break;
		}
		let end = core::cmp::min(start + page, data.len());
		let chunk = &data[start..end];
		unsafe {
			core::ptr::copy_nonoverlapping(chunk.as_ptr(), (hhdm + phys) as *mut u8, chunk.len());
		}
	}
}
