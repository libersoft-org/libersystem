pub mod apboot;
pub mod apic;
pub mod context;
pub mod firmware;
mod fwcfg;
pub mod gdt;
pub mod idt;
pub mod interrupts;
pub mod ioapic;
pub mod ioports;
pub mod msr;
pub mod paging;
pub mod pci;
pub mod percpu;
mod pit;
pub mod platform;
pub(crate) mod port;
pub mod random;
pub mod rtc;
// ACPI fixed-hardware event delivery: the SCI, the PM1 event block and what arrives on them.
//
// NOT IN A TEST BUILD, for the same reason `ioapic::route` is not: this routes a real redirection
// entry on the machine the suite is running on, and there is nothing here a test build could ask it
// that would not mean reprogramming an interrupt controller underneath the suite. The DECISIONS this
// module is made of are elsewhere on purpose - which table field says what, in the host-tested
// `acpi` crate, and what happens to an event nobody is listening for, in `platform_event`.
pub mod hibernate;
pub mod processor;
#[cfg(not(test))]
pub mod sci;
pub mod serial;
pub mod sleep;
pub mod syscall;
pub mod tsc;
pub mod usercopy;
pub mod usermode;

use core::arch::asm;

// Shared programmed-I/O port helpers (the reset and power-off paths use them).
use self::port::{inb, outb, outw};

// install the CPU descriptor tables (GDT + TSS, then IDT), and turn on no-execute
// enforcement before any NX-flagged mapping exists (the heap window is the first),
// plus supervisor-mode access/execution prevention (SMAP + SMEP) before any
// USER-flagged mapping exists
pub fn init() {
	context::enable_fpu();
	gdt::init();
	idt::init();
	paging::enable_nx();
	paging::enable_smap_smep();
	paging::establish_cr4_policy();
}

// Bring up interrupt delivery and the periodic timer. Requires the memory
// subsystem (HHDM) to be up. Leaves interrupts disabled; call enable_interrupts.
pub fn init_interrupts() {
	interrupts::init();
	apic::init();
	ioapic::init();
	// WHICH ONE-SHOT AN IDLE CORE'S HALT ARMS, said once: the two are different code, and a run meant to
	// exercise the other (`-cpu ...,-tsc-deadline`) is only evidence if the log says it did.
	crate::serial_println!("idle: an idle core's timer is a one-shot - {}", if apic::tsc_deadline() { "the TSC deadline" } else { "a local APIC count, re-armed in steps" });
}

// Enable the fast `syscall` instruction on the current core (per-core MSRs).
pub fn init_syscalls() {
	syscall::init();
}

// Calibrate the time-stamp counter for fine-grained timing. Run on the BSP with
// interrupts disabled so no timer ISR distorts the calibration window.
pub fn init_tsc() {
	tsc::init();
	// AND THE CLOCK STARTS HERE, the moment the counter's frequency is known: tick zero is now. Before this
	// it answers zero, which nothing between the kernel's first line and here waits on.
	crate::arch::common::time::CLOCK.anchor(tsc::now(), tsc::hz());
}

// Initialize per-CPU data for the bootstrap processor (CPU id 0). The BSP's
// GDT/TSS and IDT are already loaded by init(); this only sets up its GS base
// and records where its TSS.RSP0 slot lives for per-thread ring-3 stacks.
pub fn init_bsp_percpu(lapic_id: u64) {
	percpu::init(0, lapic_id);
	percpu::set_tss_rsp0_slot(gdt::rsp0_slot_addr());
	percpu::set_io_slots(gdt::io_slots());
}

// Full per-core bring-up for an application processor, run on that core: enable
// no-execute and SMAP/SMEP first (the shared page tables already carry NX-flagged
// and USER-flagged leaves), load the shared descriptor tables, set up per-CPU
// data, and enable its LAPIC.
pub fn init_ap(cpu_id: usize, lapic_id: u64) {
	context::enable_fpu();
	paging::enable_nx();
	paging::enable_smap_smep();
	paging::establish_cr4_policy();
	gdt::load_ap(cpu_id);
	idt::load();
	percpu::init(cpu_id, lapic_id);
	percpu::set_tss_rsp0_slot(gdt::rsp0_slot_addr());
	percpu::set_io_slots(gdt::io_slots());
	apic::init_ap();
	syscall::init();
}

// AN APPLICATION PROCESSOR BACK FROM S3, run on that core: every step `init_ap` takes, except that the core's own
// descriptor area is RELOADED - its TSS and I/O bitmap are in memory as the sleep left them.
pub fn resume_ap(cpu_id: usize, lapic_id: u64) {
	context::enable_fpu();
	paging::enable_nx();
	paging::enable_smap_smep();
	paging::establish_cr4_policy();
	gdt::resume(cpu_id);
	idt::load();
	percpu::init(cpu_id, lapic_id);
	percpu::set_tss_rsp0_slot(gdt::rsp0_slot_addr());
	percpu::set_io_slots(gdt::io_slots());
	apic::init_ap();
	syscall::init();
}

// THE BOOT CORE BACK FROM S3, from the resume trampoline on its resume stack: its per-CPU block's address first -
// nothing after may ask which core it is on before that - then the same steps, and its LAPIC with the legacy PIC
// masked again.
pub fn resume_boot_core() {
	percpu::init(0, crate::smp::lapic_id(0));
	context::enable_fpu();
	paging::enable_nx();
	paging::enable_smap_smep();
	paging::establish_cr4_policy();
	gdt::resume(0);
	idt::load();
	// AND AGAIN, NOW THE SEGMENTS ARE RELOADED: loading GS takes its base from the descriptor, which zeroes the per-CPU
	// block's address the first call wrote.
	percpu::init(0, crate::smp::lapic_id(0));
	percpu::set_tss_rsp0_slot(gdt::rsp0_slot_addr());
	percpu::set_io_slots(gdt::io_slots());
	apic::resume_boot_core();
	syscall::init();
}

// enable / disable maskable interrupts on the current core
pub fn enable_interrupts() {
	unsafe {
		asm!("sti", options(nomem, nostack, preserves_flags));
	}
}

pub fn disable_interrupts() {
	unsafe {
		asm!("cli", options(nomem, nostack, preserves_flags));
	}
}

// True if maskable interrupts are currently enabled on the running core (RFLAGS.IF).
pub fn interrupts_enabled() -> bool {
	let flags: u64;
	unsafe {
		asm!("pushfq", "pop {}", out(reg) flags, options(nomem, preserves_flags));
	}
	flags & (1 << 9) != 0
}

// halt the kernel in an infinite loop, halting on each iteration
pub fn halt_loop() -> ! {
	loop {
		unsafe {
			asm!("hlt", options(nomem, nostack, preserves_flags));
		}
	}
}

// Halt the current core until the next interrupt, for the idle loop. `sti` enables
// interrupts and, by the one-instruction delay before they take effect, lets the
// following `hlt` execute first - so a wakeup interrupt cannot slip in between the two
// and be lost. This yields the physical CPU instead of busy-spinning, which under
// virtualization is essential: a spinning vCPU steals host time from the cores doing
// real work and from the host's own device emulation.
pub fn idle_halt() {
	unsafe {
		asm!("sti; hlt", options(nomem, nostack, preserves_flags));
	}
}

// Reboot the machine. Pulses the PCH reset-control register (0xCF9), then the
// 8042 keyboard-controller reset line; on real hardware one of these resets the
// CPU, and QEMU treats either as a machine reset (unless QEMU was started with
// -no-reboot, in which case it exits instead). Halts if both are ignored.
// **AND THE LAST WORDS GO OUT BEFORE THE MACHINE DOES.**
//
// `serial::write_bytes` ENQUEUES once the ring is serviced asynchronously - `drain_tx` on the idle
// pass is what puts bytes on the wire - so everything said in the moments before a reset or a
// power-off is sitting in that ring when the machine stops, and is never transmitted. The log then
// ends mid-shutdown and an ORDERLY power-off reads exactly like a crash.
//
// MEASURED (2026-09-20), AND IT COST THE CHASSIS POWER BUTTON ITS PROOF. DeviceManager takes the
// press, says so, and asks the power service to stop the machine; the machine stopped, the scenario
// looked for the line that says the press was acted on, and the line was still in the ring. Six
// scenario runs and a day of measurement went on the delivery path, which was working throughout.
//
// `exit_qemu` has flushed for exactly this reason since the tests needed their report to arrive. The
// two paths a real machine takes needed it just as much.
pub fn reset() -> ! {
	serial::flush_sync();
	// THE FADT'S RESET REGISTER FIRST, where the firmware describes one in port I/O - so a reset works on a chipset
	// that is not one of QEMU's two - then the fixed ports.
	if let Some(reset) = firmware::fadt().and_then(|fadt| fadt.reset())
		&& reset.register.space == acpi::AddressSpace::SystemIo
		&& let Ok(port) = u16::try_from(reset.register.address)
	{
		unsafe { outb(port, reset.value) };
	}
	unsafe {
		// 0xCF9: set SYS_RST, then pulse RST_CPU|SYS_RST (the rising edge resets).
		outb(0xcf9, 0x02);
		outb(0xcf9, 0x06);
		// 8042: drain the input buffer (status bit 1), then pulse the reset line.
		let mut spins: u32 = 0;
		while inb(0x64) & 0x02 != 0 && spins < 1_000_000 {
			core::hint::spin_loop();
			spins += 1;
		}
		outb(0x64, 0xfe);
	}
	halt_loop()
}

// Power the machine off via ACPI S5 (soft-off): write SLP_EN to the PM1a control
// register. QEMU's q35 (ICH9) decodes it at 0x604, i440fx (PIIX4) at 0xB004; 0x600
// is written too as a harmless fallback. (Real-hardware ACPI comes later.)
//
// THE REGISTERED `\_S5` FIRST: the pair the ACPI service registered, written with SLP_EN into the FADT's PM1a and
// PM1b control blocks - so power-off works on a chipset that is not one of QEMU's two. Until a `\_S5` is registered
// (the ACPI service absent, not started yet, or dead before it registered) the fixed ports stay the path, so power-off
// never depends on AML. THE PATH IS NAMED among the last words: on q35 the two write the same value to the same port.
pub fn poweroff() -> ! {
	let registered = crate::sleep::sleep_type(5).and_then(|pair| Some((pair, firmware::fadt()?)));
	match registered {
		Some(((typ_a, typ_b), fadt)) if fadt.pm1a_control().and_then(|block| block.io_port()).is_some() => {
			crate::serial_println!("power-off: the registered \\_S5 ({typ_a}, {typ_b}) into PM1 control");
			// THE SAME FLUSH AS `reset`, AND THE NOTE ON IT SAYS WHY.
			serial::flush_sync();
			let a = fadt.pm1a_control().and_then(|block| block.io_port()).unwrap_or(0);
			let b = fadt.pm1b_control().and_then(|block| block.io_port());
			unsafe {
				outw(a, u16::from(typ_a) << 10 | 0x2000);
				if let Some(b) = b {
					outw(b, u16::from(typ_b) << 10 | 0x2000);
				}
			}
		}
		_ => {
			crate::serial_println!("power-off: the fixed ports (no \\_S5 registered)");
			serial::flush_sync();
			unsafe {
				outw(0x604, 0x2000);
				outw(0xb004, 0x2000);
				outw(0x600, 0x2000);
			}
		}
	}
	halt_loop()
}

// WHETHER THIS KERNEL READS AN RTC OF ITS OWN: the CMOS clock, unless the FADT's boot flags say there is none or the
// development switch names it absent - in which case the wall clock is the one a driver hands (`SYS_CLOCK_BASE`) and a
// suspend to RAM arms no CMOS alarm. Decided once and kept: 1 present, 2 absent.
pub fn rtc_present() -> bool {
	static PRESENT: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
	match PRESENT.load(core::sync::atomic::Ordering::Relaxed) {
		1 => return true,
		2 => return false,
		_ => {}
	}
	#[cfg(not(test))]
	let absent = absent_named(b"rtc") || firmware::fadt().and_then(|fadt| fadt.iapc_boot()).is_some_and(|boot| boot.cmos_rtc_not_present);
	#[cfg(test)]
	let absent = false;
	PRESENT.store(if absent { 2 } else { 1 }, core::sync::atomic::Ordering::Relaxed);
	!absent
}

// WHETHER THE DEVELOPMENT SWITCH NAMES `word` AS ABSENT - a fw_cfg file of its own, read as the boot profile is, and
// honoured only on a development profile: the CMOS RTC (`rtc`) or the sleep-type registration (`sleep-types`), the
// two cases q35 cannot otherwise reach, and a hibernation's replacement (`replacement`, `sleep::disk::commit`), the one
// way to a restore refused after its bindings were stopped. Compiled into the development build alone
// (`cfg(liber_development)`).
#[cfg(liber_development)]
pub fn absent_named(word: &[u8]) -> bool {
	if boot_profile().is_none() {
		return false;
	}
	let mut names = [0u8; 64];
	let Some(len) = fwcfg::read_file(b"opt/org.libersystem/absent", &mut names) else { return false };
	names[..len].split(|byte| matches!(byte, b' ' | b',' | b'\n' | 0)).any(|name| name == word)
}

// A SHIPPING KERNEL NAMES NOTHING ABSENT: the switch is compiled into the development build alone, so no machine's fw-cfg
// can turn the CMOS clock, the sleep-type registration or a hibernation's replacement off in a shipping one.
#[cfg(not(liber_development))]
pub fn absent_named(_word: &[u8]) -> bool {
	false
}

// ONE FW-CFG FILE, read into `out`: None with no fw-cfg device, or no such file.
#[cfg(liber_development)]
pub fn fwcfg_read(name: &[u8], out: &mut [u8]) -> Option<usize> {
	fwcfg::read_file(name, out)
}

// Name the boot profile the host selected, or `None` for an ordinary boot. The profile
// is advisory: it only tells the guest which host-side workflow started it, so an
// unrecognised name reads as no profile rather than as a boot failure. `development`
// is the only name defined, and only the persistent development instance passes it.
pub fn boot_profile() -> Option<&'static str> {
	let mut name = [0u8; 32];
	let len = fwcfg::read_file(b"opt/org.libersystem/profile", &mut name)?;
	match &name[..len] {
		b"development" => Some("development"),
		// A SECOND PROFILE, SO "A HARNESS IS WATCHING" IS ITS OWN CONDITION.
		//
		// `boot_main` emitted the `\x1ePERF` anchor whenever a profile was named, and the profile a
		// PERSON boots interactively (`DEV_PROFILE=1`) is the same one - so a raw record-separator
		// line addressed to a program appeared on a human's console. It is a development boot in
		// every other respect, so everything keyed on `is_some()` still holds; what this adds is a
		// way for the one line addressed to a tool to know a tool is there.
		b"development-trace" => Some("development-trace"),
		_ => None,
	}
}

// THE HARNESS DMA-MODE INPUT, as the kernel sees it: the `fw_cfg` file the x86_64 harness writes,
// read back in full so the loader's relay can be checked against the bytes it relayed. A file that
// is absent, of another length or malformed is what the shared codec says it is; nothing here
// interprets a record the codec refused.
pub fn dma_mode_carrier() -> bootproto::dma_mode::Carrier {
	// One byte more than the record, so a longer file is seen as longer rather than truncated to
	// fit - the length is part of what the record is.
	let mut bytes = [0u8; bootproto::dma_mode::RECORD_LEN + 1];
	match fwcfg::read_file(bootproto::dma_mode::FW_CFG_FILE, &mut bytes) {
		None => bootproto::dma_mode::Carrier::Absent,
		Some(len) => bootproto::dma_mode::Carrier::from_bytes(Some(&bytes[..len])),
	}
}

// Write the CPU's model / brand string into `out`, returning the byte count. The
// CPUID brand string (leaves 0x8000_0002..0x8000_0004, 48 bytes) when the CPU
// advertises it - under KVM this is the host CPU's real model - trimmed of the
// padding CPUID leaves; otherwise the 12-byte vendor string (CPUID leaf 0). Feeds
// the `lscpu` model field.
pub fn cpu_brand(out: &mut [u8]) -> usize {
	use core::arch::x86_64::__cpuid;
	{
		if __cpuid(0x8000_0000).eax >= 0x8000_0004 {
			let mut raw: [u8; 48] = [0u8; 48];
			for (i, &leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004].iter().enumerate() {
				let r = __cpuid(leaf);
				for (j, &word) in [r.eax, r.ebx, r.ecx, r.edx].iter().enumerate() {
					raw[i * 16 + j * 4..i * 16 + j * 4 + 4].copy_from_slice(&word.to_le_bytes());
				}
			}
			let end: usize = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
			return copy_trimmed(&raw[..end], out);
		}
		// No brand string: the 12-byte vendor id (CPUID 0: EBX, EDX, ECX).
		let r = __cpuid(0);
		let mut vendor: [u8; 12] = [0u8; 12];
		vendor[0..4].copy_from_slice(&r.ebx.to_le_bytes());
		vendor[4..8].copy_from_slice(&r.edx.to_le_bytes());
		vendor[8..12].copy_from_slice(&r.ecx.to_le_bytes());
		copy_trimmed(&vendor, out)
	}
}

// Copy `src` into `out` (up to its length) with leading and trailing ASCII spaces
// trimmed, returning the copied length.
fn copy_trimmed(src: &[u8], out: &mut [u8]) -> usize {
	let start: usize = src.iter().position(|&b| b != b' ').unwrap_or(src.len());
	let mut end: usize = src.len();
	while end > start && src[end - 1] == b' ' {
		end -= 1;
	}
	let trimmed: &[u8] = &src[start..end];
	let n: usize = trimmed.len().min(out.len());
	out[..n].copy_from_slice(&trimmed[..n]);
	n
}

// exit QEMU via the isa-debug-exit device (test harness only)
#[cfg(test)]
pub fn exit_qemu(success: bool) -> ! {
	// Flush any queued serial output (the test report) before QEMU exits.
	serial::flush_sync();
	let code: u32 = if success { 0x10 } else { 0x11 };
	unsafe {
		asm!("out dx, eax", in("dx") 0xf4u16, in("eax") code, options(nomem, nostack, preserves_flags));
	}
	halt_loop()
}
