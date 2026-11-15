// Hardware-interrupt dispatch and handler registration.
//
// Device interrupts land on vectors IRQ_BASE..IRQ_BASE+IRQ_COUNT. Each vector
// has a small stub in the IDT that funnels into a common dispatcher, which looks
// up a registered handler and signals end-of-interrupt to the LAPIC.
//
// The handler table is lock-free (an array of atomics): registration only stores
// a function pointer, and dispatch only loads one, so it is safe to call from
// interrupt context without risking a deadlock against a held lock.
//
// A DRIVER'S INTERRUPT IS AN MSI OR A CLAIMED LINE. A wired line reaches a driver only as a platform row's
// resource, minted from its claim (`bind_wired`); the bare legacy-vector binding that preceded it had no claim
// behind it and is gone.

use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::sync::{Arc, Weak};

use super::apic;
use super::idt::{self, InterruptStackFrame};
use crate::arch::common::msi::MsiRegistry;
use crate::object::interrupt::Interrupt;
use crate::sync::SpinLock;

// Device-interrupt vector window (mirrors the legacy 16-IRQ layout).
pub const IRQ_BASE: u8 = 32;
pub const IRQ_COUNT: usize = 16;

// Well-known vectors.
pub const TIMER_VECTOR: u8 = IRQ_BASE; // IRQ 0
pub const SPURIOUS_VECTOR: u8 = 0xff;

// MSI-X vector window: per-device edge-triggered vectors delivered straight to a
// LAPIC, with no INTx sharing. Sits just above the legacy INTx window (32..48) and
// spans everything up to 240, leaving 240..255 for future IPIs and the spurious
// vector (0xff) - 192 device vectors. This is one GLOBAL window (a vector number
// identifies its device system-wide); Linux goes further with a per-CPU vector
// space (~200 per core), which is the future model if multi-queue devices ever
// need more than this.
pub const MSI_BASE: u8 = IRQ_BASE + IRQ_COUNT as u8; // 48
pub const MSI_COUNT: usize = 192;

// The cross-core wake IPI vector: sent by the scheduler when it enqueues work for a
// core that may be halted in its idle loop. The interrupt itself is the message -
// the handler only signals EOI; taking it bounces the target out of HLT, and its
// idle loop then finds the queued thread.
pub const WAKE_VECTOR: u8 = 0xf0;

// THE WIRED POOL: the vectors a claimed line above GSI 15 is given, since `IRQ_BASE + GSI` names a vector only
// for the sixteen legacy lines. Fourteen, between the wake IPI and the spurious vector.
pub const WIRED_BASE: u8 = 0xf1;
pub const WIRED_COUNT: usize = 14;

pub type HandlerFn = fn(u32);

static HANDLERS: [AtomicUsize; IRQ_COUNT] = [const { AtomicUsize::new(0) }; IRQ_COUNT];

// MSI-X driver bindings (reserve / bind / dispatch / free bookkeeping, shared with
// aarch64 via arch::common::msi): slot index i maps to vector MSI_BASE + i.
static REGISTRY: MsiRegistry<MSI_COUNT> = MsiRegistry::new();

// A CLAIMED WIRED LINE: the Global System Interrupt it arrives on, its trigger and polarity, and the
// `Interrupt`s its drivers wait on - held weakly, so a driver letting go (its Interrupt's `Drop`) is what
// unbinds it. One per vector - the sixteen legacy vectors, then the wired pool.
//
// A SLOT IS FREE ONLY WHEN IT IS EMPTY. An `Interrupt` whose last reference is gone still holds its place until
// its `Drop` has run `unbind`, and a bind that took the place in between would have that `unbind` mask and empty
// the replacement's line.
//
// A LEVEL LINE IS SHARED, AND AN EDGE LINE IS NOT. A PC's firmware routes every PCI function's INTx pin to one of
// two or four ISA IRQs - QEMU's q35 under OVMF puts every function on IRQ 10 or 11, the hot-plug root port's
// among them - so a controller with no MSI has a line only if it may share one. A level line can be shared
// safely: it fires while ANY holder's device asserts it, so it is masked when it fires, every holder is
// signalled, and it is unmasked only once every holder it signalled has acknowledged - a holder whose device was
// quiet acknowledges having found nothing, and one whose device still asserts it is the one the next firing is
// for. A holder that never acknowledges holds the line masked for the others until it lets go, which is the
// price, and the reason a shared line is never handed to anything but a claim. An edge is a moment, and a second
// holder of one could not tell its own from another's.
struct Line {
	gsi: u32,
	level: bool,
	low: bool,
	holders: [Option<Holder>; MAX_SHARERS],
}

// ONE CLAIM ON A LINE: its `Interrupt`, the address that names it to `acknowledge` and `unbind` - a `Drop` in
// progress has no strong reference left to compare by - and whether it was signalled while the line is masked
// and has not acknowledged since.
struct Holder {
	intr: Weak<Interrupt>,
	owner: usize,
	waiting: bool,
}

// The most claims one level line carries at once.
const MAX_SHARERS: usize = 8;

impl Line {
	fn live(&self) -> impl Iterator<Item = &Holder> {
		self.holders.iter().flatten()
	}

	// Whether every holder the last firing signalled has acknowledged it - the condition for unmasking.
	fn settled(&self) -> bool {
		!self.live().any(|holder| holder.waiting)
	}
}

// THE KERNEL'S OWN LEVEL LINES A CLAIM MAY SHARE, by legacy GSI: zero for none, else one plus whether it is
// active low. A hot-plug port's INTx is one - its handler reads and clears its slot's own status, so it does not
// care who else asserted the line. The console UART's and the SCI's are not recorded and stay the kernel's alone.
static KERNEL_SHARED: [core::sync::atomic::AtomicU8; IRQ_COUNT] = [const { core::sync::atomic::AtomicU8::new(0) }; IRQ_COUNT];

static LINES: [SpinLock<Option<Line>>; IRQ_COUNT + WIRED_COUNT] = [const { SpinLock::new(None) }; IRQ_COUNT + WIRED_COUNT];

// Binds one at a time, so two cannot choose the same free vector.
static BINDING: SpinLock<()> = SpinLock::new(());

// The `LINES` slot a vector names: the legacy window first, then the wired pool.
fn line_slot(vector: u32) -> Option<usize> {
	if vector >= IRQ_BASE as u32 && vector < IRQ_BASE as u32 + IRQ_COUNT as u32 {
		return Some((vector - IRQ_BASE as u32) as usize);
	}
	if vector >= WIRED_BASE as u32 && vector < WIRED_BASE as u32 + WIRED_COUNT as u32 {
		return Some(IRQ_COUNT + (vector - WIRED_BASE as u32) as usize);
	}
	None
}

// BIND A CLAIMED WIRED LINE to a new `Interrupt`: a GSI of 15 or below at `IRQ_BASE + GSI`, one above it at a
// vector of the wired pool, routed to the boot core with the row's trigger and polarity and unmasked - or, for a
// LEVEL line another claim or a hot-plug port already holds with the same polarity, one more holder of it, on its
// vector. Refused, in words: a line of another controller, a GSI no I/O APIC answers for, a legacy line the kernel
// answers itself and does not share, a held line that is an edge or of another polarity, a full line or a full pool.
pub fn bind_wired(line: &abi::WiredLine) -> Result<Arc<Interrupt>, &'static str> {
	if line.controller != abi::LINE_CONTROLLER_IOAPIC {
		return Err("its line is not an I/O APIC's");
	}
	let gsi = line.number;
	if !super::ioapic::handles(gsi) {
		return Err("no I/O APIC answers for its Global System Interrupt");
	}
	let level = line.trigger == abi::LINE_TRIGGER_LEVEL;
	let low = line.polarity == abi::LINE_POLARITY_LOW;
	let _binding = BINDING.lock();
	// A HELD LINE IS JOINED OR REFUSED, never bound twice: a GSI has one redirection entry and one vector.
	if let Some(slot) = LINES.iter().position(|slot| slot.lock().as_ref().is_some_and(|held| held.gsi == gsi)) {
		let mut held = LINES[slot].lock();
		let Some(shared) = held.as_mut() else { return Err("another claim holds that line") };
		if !(shared.level && level) {
			return Err("another claim holds that line, and an edge line is not shared");
		}
		if shared.low != low {
			return Err("another claim holds that line with the other polarity");
		}
		let Some(free) = shared.holders.iter().position(Option::is_none) else { return Err("that line is shared by as many claims as it carries") };
		let vector = slot_vector(slot);
		let Some(intr) = Interrupt::new(vector) else { return Err("the Interrupt object could not be allocated") };
		shared.holders[free] = Some(Holder { intr: Arc::downgrade(&intr), owner: Arc::as_ptr(&intr) as usize, waiting: false });
		intr.mark_bound();
		return Ok(intr);
	}
	// A KERNEL LINE A CLAIM MAY SHARE is joined on the kernel's own vector and entry, which stay as they are routed.
	let kernel = if gsi < IRQ_COUNT as u32 { KERNEL_SHARED[gsi as usize].load(Ordering::SeqCst) } else { 0 };
	let vector: u8 = if gsi < IRQ_COUNT as u32 {
		let vector = IRQ_BASE + gsi as u8;
		// THE KERNEL'S OWN LEGACY LINES ARE NOT A CLAIM'S: the timer's dedicated gate, and any vector a kernel
		// handler answers (the console UART, the SCI) - except a level one it declared shareable.
		if vector == TIMER_VECTOR {
			return Err("the kernel answers that legacy line itself");
		}
		if HANDLERS[gsi as usize].load(Ordering::SeqCst) != 0 {
			if kernel == 0 {
				return Err("the kernel answers that legacy line itself");
			}
			if !level {
				return Err("the kernel holds that line as a level line, and an edge line is not shared");
			}
			if (kernel == 2) != low {
				return Err("the kernel holds that line with the other polarity");
			}
		}
		vector
	} else {
		let Some(free) = (0..WIRED_COUNT).find(|&at| LINES[IRQ_COUNT + at].lock().is_none()) else {
			return Err("the wired vector pool is exhausted");
		};
		WIRED_BASE + free as u8
	};
	let Some(intr) = Interrupt::new(vector as u32) else { return Err("the Interrupt object could not be allocated") };
	let Some(slot) = line_slot(vector as u32) else { return Err("the vector is outside the wired windows") };
	let mut holders: [Option<Holder>; MAX_SHARERS] = [const { None }; MAX_SHARERS];
	holders[0] = Some(Holder { intr: Arc::downgrade(&intr), owner: Arc::as_ptr(&intr) as usize, waiting: false });
	*LINES[slot].lock() = Some(Line { gsi, level, low, holders });
	intr.mark_bound();
	let kernel_held = gsi < IRQ_COUNT as u32 && HANDLERS[gsi as usize].load(Ordering::SeqCst) != 0;
	if !kernel_held && !super::ioapic::route_line(gsi, vector, crate::smp::lapic_id(0), level, low) {
		*LINES[slot].lock() = None;
		let _ = intr.disown();
		return Err("its redirection entry could not be written");
	}
	Ok(intr)
}

// ROUTE A LEVEL LINE THE KERNEL ANSWERS ITSELF AND A CLAIM MAY SHARE - a hot-plug port's INTx - to `handler`, with
// the trigger and polarity its wiring has, and record it shareable. Answers whether the entry was written.
#[cfg(not(test))]
pub fn route_shared_kernel_line(line: &abi::WiredLine, handler: HandlerFn) -> bool {
	let gsi = line.number;
	if gsi >= IRQ_COUNT as u32 || line.trigger != abi::LINE_TRIGGER_LEVEL {
		return false;
	}
	let low = line.polarity == abi::LINE_POLARITY_LOW;
	register(IRQ_BASE as u32 + gsi, handler);
	KERNEL_SHARED[gsi as usize].store(1 + low as u8, Ordering::SeqCst);
	super::ioapic::route_line(gsi, IRQ_BASE + gsi as u8, crate::smp::lapic_id(0), true, low)
}

// The vector a `LINES` slot stands for.
fn slot_vector(slot: usize) -> u32 {
	if slot < IRQ_COUNT { IRQ_BASE as u32 + slot as u32 } else { WIRED_BASE as u32 + (slot - IRQ_COUNT) as u32 }
}

// Whether a kernel handler answers the legacy line at `slot` - a line the kernel needs live whoever else holds it.
fn kernel_answers(slot: usize) -> bool {
	slot < IRQ_COUNT && HANDLERS[slot].load(Ordering::SeqCst) != 0
}

// Whether a claimed line is live at its controller - for the suite, which checks that a level line is masked
// while its driver runs and that a release silenced it.
#[cfg(test)]
pub fn line_armed(line: &abi::WiredLine) -> bool {
	super::ioapic::unmasked(line.number)
}

// A CLAIMED LINE FIRED: every `Interrupt` holding it is signalled, and a LEVEL line is masked at its I/O APIC
// before the end of interrupt - its source stays asserted until a driver has run, and an unmasked level line would
// re-fire for as long as that takes. The acknowledgement of every holder it signalled unmasks it. False when no
// claim holds it.
fn signal_line(vector: u32) -> bool {
	let Some(slot) = line_slot(vector) else { return false };
	let mut held = LINES[slot].lock();
	let Some(line) = held.as_mut() else { return false };
	if line.level {
		super::ioapic::mask(line.gsi);
	}
	let mut signalled = false;
	for holder in line.holders.iter_mut().flatten() {
		if let Some(intr) = holder.intr.upgrade() {
			holder.waiting = line.level;
			intr.signal();
			signalled = true;
		}
	}
	// A LINE NOBODY LIVE HOLDS IS NOT LEFT MASKED behind a holder whose `Drop` has not run yet - when the kernel
	// answers it, its handler has run already and needs the next firing.
	if line.level && !signalled && kernel_answers(slot) {
		super::ioapic::unmask(line.gsi);
	}
	true
}

// A HOLDER ACKNOWLEDGED: a level line masked when it fired is unmasked once every holder it signalled has.
// Nothing for an edge line, an MSI, a vector no claim holds, or an `owner` that holds no place on it.
pub fn acknowledge(vector: u32, owner: usize) {
	let Some(slot) = line_slot(vector) else { return };
	let mut held = LINES[slot].lock();
	let Some(line) = held.as_mut() else { return };
	let Some(holder) = line.holders.iter_mut().flatten().find(|holder| holder.owner == owner) else { return };
	holder.waiting = false;
	if line.level && line.settled() {
		super::ioapic::unmask(line.gsi);
	}
}

// Kernel virtual base for mapping device MSI-X tables (uncacheable), clear of the
// LAPIC (0xffff_f100) / IOAPIC (0xffff_f200) MMIO windows. TWO pages per MSI slot (see
// `msix_pages_for_entry`); the page-table chain is materialised at init (kernel PML4 active,
// before any process address space exists) so runtime per-device mappings under it propagate to
// every address space's shared kernel half.
const MSIX_VIRT_BASE: u64 = 0xffff_f300_0000_0000;

// An MSI-X table entry is sixteen bytes.
const MSIX_ENTRY_BYTES: u64 = 16;

// TWO PAGES OF ADDRESS SPACE PER SLOT, because one entry can need two (KERN-ARCH-016).
const MSIX_SLOT_STRIDE: u64 = 0x2000;

// Where this slot's table mapping starts.
fn msix_virt(slot: usize) -> u64 {
	MSIX_VIRT_BASE + slot as u64 * MSIX_SLOT_STRIDE
}

// How many pages must be mapped for an entry beginning `offset` bytes into its page.
//
// The MSI-X table's offset within its BAR is 8-BYTE aligned - the low three bits of the capability
// field hold the BIR - so a sixteen-byte entry may legally begin at 0xff8 and end in the next page.
// The backend mapped exactly one page and wrote four dwords at the offset, so for such a device the
// last two - message data and vector control - went to an unmapped address: a kernel page fault
// while programming an interrupt, and the same one page assumed again at teardown when masking.
fn msix_pages_for_entry(offset: u64) -> u64 {
	if offset + MSIX_ENTRY_BYTES > 0x1000 { 2 } else { 1 }
}

// Where each slot's MSI-X entry sits inside its mapped page, recorded when the entry is programmed
// so the teardown masks the same words rather than guessing offset 0.
#[allow(clippy::declare_interior_mutable_const)]
const NO_OFFSET: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static MSIX_ENTRY_OFFSET: [core::sync::atomic::AtomicU32; MSI_COUNT] = [NO_OFFSET; MSI_COUNT];

// WHAT EACH SLOT'S ENTRY WAS PROGRAMMED WITH - the destination, and whether it was made deliverable - kept because an
// S3 resets the table with the device and no driver knows the message the kernel wrote there.
static MSIX_DEST: [core::sync::atomic::AtomicU8; MSI_COUNT] = [const { core::sync::atomic::AtomicU8::new(0) }; MSI_COUNT];
static MSIX_LIVE: [core::sync::atomic::AtomicBool; MSI_COUNT] = [const { core::sync::atomic::AtomicBool::new(false) }; MSI_COUNT];

// Whether `vector` is a kernel MSI-X vector.
fn is_msi(vector: u32) -> bool {
	vector >= MSI_BASE as u32 && (vector as usize) < MSI_BASE as usize + MSI_COUNT
}

// Remove any binding for `vector` (called from an Interrupt's Drop) - for a shared line, the place of the holder
// `owner` names, the Interrupt's address.
// Returns whether the teardown CONFIRMED, which on this port it always does: masking an MSI-X table
// entry and freeing the slot are local writes with no remote agreement to wait for. riscv64 is the
// port where it can fail - see its `unbind`, which asks the owning hart to disable the EID - and the
// signature is shared so a caller can fold the answer into a claim's terminal state without asking
// which architecture it is on.
pub fn unbind(vector: u32, owner: usize) -> bool {
	if is_msi(vector) {
		// MASK the device's table entry, then unmap its page, and only then free the vector.
		//
		// "There is no source to mask" was true of the LAPIC and not of the DEVICE. The slot's
		// MSI-X table page stayed mapped at a fixed kernel address, so re-acquiring the slot called
		// `map_page` over a live leaf - which the paging layer deliberately refuses and the
		// infallible entry point turns into a panic. And nothing stopped the departing device from
		// raising the vector, so the next driver to be given it could be woken by the last one's
		// hardware: ownership confusion with no way for either side to notice.
		let slot = (vector - MSI_BASE as u32) as usize;
		mask_and_unmap_msix_entry(slot);
		// RETIRED, NOT FREED. The mask stops the next message; it says nothing about one the device
		// has already sent, so a vector reused now can wake its next owner with the last owner's
		// hardware. It waits for `SYS_DEVICE_QUIESCED` - the device's own capability holder saying
		// the device stopped - exactly as that driver's DMA frames do.
		REGISTRY.retire(slot);
		return true;
	}
	// A CLAIMED WIRED LINE: this holder's place given back, and the line masked at its controller once nobody holds
	// it - the vector with it - unless the kernel answers it, whose handler keeps it live. A holder that leaves while
	// the line waits on it no longer holds it masked for the others.
	if let Some(slot) = line_slot(vector) {
		let mut held = LINES[slot].lock();
		if let Some(line) = held.as_mut() {
			for place in line.holders.iter_mut() {
				if place.as_ref().is_some_and(|holder| holder.owner == owner) {
					*place = None;
				}
			}
			if line.live().next().is_none() {
				if kernel_answers(slot) {
					super::ioapic::unmask(line.gsi);
				} else {
					super::ioapic::mask(line.gsi);
				}
				*held = None;
			} else if line.level && line.settled() {
				super::ioapic::unmask(line.gsi);
			}
		}
	}
	true
}

// Give back a vector whose Interrupt NEVER REACHED ITS OWNER: mask the entry, unmap the table page
// and free the slot outright rather than retiring it as pending.
//
// `unbind` retires, because a device that has been running may already have sent a message the mask
// cannot recall - so the slot waits for `SYS_DEVICE_QUIESCED`. That reasoning does not apply to a
// vector acquired by a syscall that then failed before the driver existed: MSI-X was never enabled
// on the device, nothing can have been sent, and there is no owner to quiesce it. Retiring those
// left the slot waiting for a message from a driver that was never created - repeatable, one slot
// of a fixed table per failed acquire.
pub fn release_unused_msi(vector: u32) {
	if !is_msi(vector) {
		return;
	}
	let slot = (vector - MSI_BASE as u32) as usize;
	mask_and_unmap_msix_entry(slot);
	REGISTRY.free(slot);
}

// Allocate a free MSI vector and program a device's MSI-X table ENTRY 0 so the device
// delivers it to LAPIC `dest` (edge-triggered, fixed delivery, unmasked). `table_phys`
// is the physical address of the device's MSI-X table.
//
// ENTRY 0 IS THE ONLY ENTRY THIS KERNEL PROGRAMS, and that is now a stated limit rather than an
// assumption. A device may hold ONE live vector, because two slots for one device would both be
// programmed into this one entry - the second overwriting the first, and the first's `unbind` later
// masking the entry the second is live on. Wanting more than one vector per device means programming
// the entry index the slot owns (the table's size is in the MSI-X capability and the backends already
// map the table page), and the refusal is what makes that a change rather than a bug fix.
//
// `MsiRegistry::acquire_unique_live` is what refuses the second, and `acquire_msi_unique` below is
// how the syscall reaches it. This comment said `acquire` did, and it did not - the check was a
// separate `has_live` at the syscall, which two CPUs could both pass before either claimed a slot.
//
// Returns the vector; None if every MSI slot is taken OR this device already holds one. The caller
// enables MSI-X on the device and binds an Interrupt to the returned vector with bind_msi. `owner`
// is the discovered-device index the vector is acquired for, retained for the `lsirq` inventory.
#[cfg(test)]
pub fn acquire_msi(table_phys: u64, dest: u8, owner: u32) -> Option<u32> {
	program_acquired(REGISTRY.acquire(owner, MSI_COUNT)?, table_phys, dest)
}

// The same, and ONLY IF the device holds no live vector already - one operation rather than a
// `device_has_live_msi` at the syscall followed by an `acquire` here, which two CPUs could both pass.
// See `MsiRegistry::acquire_unique_live`. This is what `sys_device_msix_acquire` calls; the form
// above stays for the kernel's own bring-up test, which stands in for DeviceManager on a device the
// booted system has already claimed.
pub fn acquire_msi_unique(table_phys: u64, dest: u8, owner: u32) -> Option<u32> {
	program_acquired(REGISTRY.acquire_unique_live(owner, MSI_COUNT)?, table_phys, dest)
}

fn program_acquired(slot: usize, table_phys: u64, dest: u8) -> Option<u32> {
	// The IDT vector stays a byte - that is what an x86 gate index IS - and widens on the way out
	// to the portable identifier every backend now speaks (KERN-ARCH-017).
	let vector = MSI_BASE + slot as u8;
	program_msix_entry(slot, table_phys, vector, dest);
	Some(vector as u32)
}

// The state of the device-interrupt vector at `index` over both windows: the fixed
// INTx window (0..IRQ_COUNT) first, then the MSI-X window. `bound` reports whether
// the vector is in use - a registered kernel handler or a live driver binding -
// and `device` the MSI owner's device index (IRQ_NO_DEVICE otherwise).
pub fn irq_info(index: usize) -> Option<abi::IrqInfo> {
	if index < IRQ_COUNT {
		let vector = IRQ_BASE + index as u8;
		// The timer vector has a dedicated IDT gate (not a HANDLERS entry), so it is
		// reported in use explicitly - it is always the kernel's own.
		let handled = vector == TIMER_VECTOR || HANDLERS[index].load(Ordering::SeqCst) != 0;
		let bound = handled || is_bound(vector as u32);
		return Some(abi::IrqInfo { vector: vector as u32, kind: abi::IRQ_KIND_FIXED, bound: bound as u32, device: abi::IRQ_NO_DEVICE });
	}
	let slot = index - IRQ_COUNT;
	if slot >= MSI_COUNT {
		return None;
	}
	let vector = MSI_BASE as u32 + slot as u32;
	Some(abi::IrqInfo { vector, kind: abi::IRQ_KIND_MSI, bound: is_bound(vector) as u32, device: REGISTRY.owner(slot) })
}

// Free every MSI vector that is masked and waiting for `device` to be confirmed stopped, and answer
// how many. Reached from `SYS_DEVICE_QUIESCED`.
// How many MSI slots this device still holds. See `MsiRegistry::held_by_device`.
// WHETHER THIS DEVICE STILL HOLDS A SLOT WHOSE TEARDOWN HAS NOT HAPPENED.
//
// `unbind` RETIRES a slot (pending) and a disable the controller refused QUARANTINES it, so a slot
// that is neither is one still bound - and a claim release that publishes `Free` over one of those
// gives a vector back while an unbind is still on its way to it. See `device::settled_vectors` and
// `MsiRegistry::has_unbound`, which states why a quarantined slot is settled rather than outstanding.
pub fn msi_live_for_device(device: u32) -> bool {
	REGISTRY.has_unbound(device)
}

// How many of this device's slots are QUARANTINED - a vector stranded by a teardown the controller
// refused. Sampled either side of a release so the ones stranded by THAT release can be told from
// the ones it inherited. See `MsiRegistry::quarantined_for` and `device::release_claim`.
pub fn msi_quarantined_for_device(device: u32) -> usize {
	REGISTRY.quarantined_for(device)
}

pub fn msi_held_by_device(device: u32) -> usize {
	REGISTRY.held_by_device(device)
}

pub fn release_msi_for_device(device: u32) -> usize {
	REGISTRY.release_for_device(device)
}

// The number of vectors irq_info reports over.
pub fn irq_info_len() -> usize {
	IRQ_COUNT + MSI_COUNT
}

// Map a device's MSI-X table page uncacheable and write entry 0: message address
// 0xFEE00000 | dest<<12 (physical destination, fixed delivery), message data = the
// allocated vector (edge-triggered), vector control = 1 (MASKED). A driver must
// never write its own MSI-X table; only the kernel programs it here.
//
// PROGRAMMED MASKED, AND UNMASKED ONLY WHEN THE ACQUIRE HAS COMMITTED (2026-09-01). This wrote
// vector control 0, so the entry became deliverable the instant it was written - before the caller's
// claim generation had been re-checked by `register_derived`. Disabling MSI-X on the device at claim
// release closed the window where the function was left enabled by a binding that had ended, but not
// the one where a REPLACEMENT binding enables it: a replacement that acquires a vector and then
// closes it leaves its slot PENDING, `has_live` deliberately does not count a pending slot, and a
// stale-generation caller paused between its own check and this call can then take a fresh slot and
// write entry 0 of a function the replacement has already enabled. Masking here makes that write
// harmless - the entry is not deliverable until `unmask_msi`, which runs only after the generation
// has been re-checked and the vector recorded as derived.
fn program_msix_entry(slot: usize, table_phys: u64, vector: u8, dest: u8) {
	let virt = msix_virt(slot);
	let offset = table_phys & 0xfff;
	// Where in the page this device's entry sits, kept so the teardown can mask the SAME words -
	// and so it knows whether the entry crossed into a second page. The table is page-mapped but
	// the entry need not be at offset 0, and a mask written at a guessed offset would corrupt
	// whatever the device keeps there instead.
	MSIX_ENTRY_OFFSET[slot].store(offset as u32, Ordering::Release);
	MSIX_DEST[slot].store(dest, Ordering::Release);
	MSIX_LIVE[slot].store(false, Ordering::Release);
	let flags = super::paging::WRITABLE | super::paging::NO_CACHE | super::paging::NO_EXECUTE;
	for page in 0..msix_pages_for_entry(offset) {
		super::paging::map_page(virt + page * 0x1000, (table_phys & !0xfff) + page * 0x1000, flags);
	}
	let entry = (virt + offset) as *mut u32;
	let msg_addr: u32 = 0xFEE0_0000 | ((dest as u32) << 12);
	unsafe {
		entry.add(0).write_volatile(msg_addr); // message address low
		entry.add(1).write_volatile(0); // message address high
		entry.add(2).write_volatile(vector as u32); // message data
		entry.add(3).write_volatile(1); // vector control (MASKED until `unmask_msi`)
	}
}

// Make the entry programmed above deliverable. The other half of `program_msix_entry`'s mask, and
// the last step of a committed acquire - see the comment there for what runs between them.
//
// `table_phys` is unused on this port: the entry is reached through the per-slot window the
// programming step mapped, at the offset it recorded.
pub fn unmask_msi(vector: u32, _table_phys: u64) {
	if !is_msi(vector) {
		return;
	}
	let slot = (vector - MSI_BASE as u32) as usize;
	let virt = msix_virt(slot);
	if super::paging::translate(virt).is_some() {
		let offset = MSIX_ENTRY_OFFSET[slot].load(Ordering::Acquire) as u64;
		let entry = (virt + offset) as *mut u32;
		// SAFETY: the same entry `program_msix_entry` wrote, through the same mapping.
		unsafe { entry.add(3).write_volatile(0) };
		MSIX_LIVE[slot].store(true, Ordering::Release);
	}
}

// EVERY ENTRY THE KERNEL PROGRAMMED, WRITTEN AGAIN after an S3 reset the tables: the message address and data as
// programmed, and deliverable exactly where it was. A slot with no mapped page holds no entry.
pub fn restore_msix_entries() {
	for slot in 0..MSI_COUNT {
		let virt = msix_virt(slot);
		if super::paging::translate(virt).is_none() {
			continue;
		}
		let offset = MSIX_ENTRY_OFFSET[slot].load(Ordering::Acquire) as u64;
		let entry = (virt + offset) as *mut u32;
		let dest = MSIX_DEST[slot].load(Ordering::Acquire);
		let vector = MSI_BASE + slot as u8;
		// SAFETY: the entry `program_msix_entry` wrote, through the mapping it made, which is still there.
		unsafe {
			entry.add(3).write_volatile(1);
			entry.add(0).write_volatile(0xFEE0_0000 | ((dest as u32) << 12));
			entry.add(1).write_volatile(0);
			entry.add(2).write_volatile(vector as u32);
			if MSIX_LIVE[slot].load(Ordering::Acquire) {
				entry.add(3).write_volatile(0);
			}
		}
	}
}

// THE CLAIMED WIRED LINES A SUSPEND TO IDLE MASKED - every line a driver holds, whose device that driver has
// quiesced - so none can end the sleep; the ones that were live, unmasked again after.
static SLEEP_MASKED: [core::sync::atomic::AtomicBool; IRQ_COUNT + WIRED_COUNT] = [const { core::sync::atomic::AtomicBool::new(false) }; IRQ_COUNT + WIRED_COUNT];

pub fn mask_claimed_lines() {
	for (at, slot) in LINES.iter().enumerate() {
		// A WAKE-SET LINE STAYS LIVE: its driver marked it, and its firing is what ends the sleep.
		let vector = if at < IRQ_COUNT { IRQ_BASE as u32 + at as u32 } else { WIRED_BASE as u32 + (at - IRQ_COUNT) as u32 };
		if crate::sleep::is_wake(vector) {
			continue;
		}
		let gsi = slot.lock().as_ref().map(|line| line.gsi);
		if let Some(gsi) = gsi
			&& super::ioapic::unmasked(gsi)
		{
			super::ioapic::mask(gsi);
			SLEEP_MASKED[at].store(true, Ordering::Release);
		}
	}
}

// AND EVERY LIVE MSI-X ENTRY THE KERNEL PROGRAMMED, masked the same way for a suspend to idle - a message is an
// interrupt like a wired line, and its device's driver has quiesced it - and unmasked again after. The wake set's, which
// a driver marked, are left live.
static SLEEP_MSIX_MASKED: [core::sync::atomic::AtomicBool; MSI_COUNT] = [const { core::sync::atomic::AtomicBool::new(false) }; MSI_COUNT];

pub fn mask_msix_entries() {
	for slot in 0..MSI_COUNT {
		let virt = msix_virt(slot);
		if !MSIX_LIVE[slot].load(Ordering::Acquire) || super::paging::translate(virt).is_none() || crate::sleep::is_wake(MSI_BASE as u32 + slot as u32) {
			continue;
		}
		let entry = (virt + MSIX_ENTRY_OFFSET[slot].load(Ordering::Acquire) as u64) as *mut u32;
		// SAFETY: the entry `program_msix_entry` wrote, through the mapping it made, which is still there.
		unsafe { entry.add(3).write_volatile(1) };
		SLEEP_MSIX_MASKED[slot].store(true, Ordering::Release);
	}
}

pub fn unmask_msix_entries() {
	for slot in 0..MSI_COUNT {
		if !SLEEP_MSIX_MASKED[slot].swap(false, Ordering::AcqRel) {
			continue;
		}
		let virt = msix_virt(slot);
		if !MSIX_LIVE[slot].load(Ordering::Acquire) || super::paging::translate(virt).is_none() {
			continue;
		}
		let entry = (virt + MSIX_ENTRY_OFFSET[slot].load(Ordering::Acquire) as u64) as *mut u32;
		// SAFETY: as above.
		unsafe { entry.add(3).write_volatile(0) };
	}
}

pub fn unmask_claimed_lines() {
	for (at, slot) in LINES.iter().enumerate() {
		if SLEEP_MASKED[at].swap(false, Ordering::AcqRel)
			&& let Some(gsi) = slot.lock().as_ref().map(|line| line.gsi)
		{
			super::ioapic::unmask(gsi);
		}
	}
}

// Mask the device's MSI-X entry and take its table page back out of the kernel window.
//
// The order is the point: the entry is masked (vector control bit 0) while the page is still
// mapped, so the device stops raising the vector BEFORE the mapping that could stop it goes away.
// Then the page is unmapped, which is what makes the slot reusable - `program_msix_entry` maps at a
// fixed per-slot address and mapping over a live leaf is refused.
fn mask_and_unmap_msix_entry(slot: usize) {
	let virt = msix_virt(slot);
	// Only if this slot actually has a page mapped: `free` can be reached for a slot that was
	// acquired and never programmed.
	if super::paging::translate(virt).is_some() {
		let offset = MSIX_ENTRY_OFFSET[slot].load(Ordering::Acquire) as u64;
		let entry = (virt + offset) as *mut u32;
		unsafe {
			// Vector control bit 0 = masked. The device may still have a message in flight; masking
			// stops the next one, which is all this can promise without the driver's cooperation.
			entry.add(3).write_volatile(1);
		}
		MSIX_LIVE[slot].store(false, Ordering::Release);
		// EVERY PAGE THIS SLOT MAPPED, in reverse - the mask above is written through the second
		// one when the entry straddles, so it has to go last.
		for page in (0..msix_pages_for_entry(offset)).rev() {
			super::paging::unmap_page(virt + page * 0x1000);
		}
	}
}

// Bind `intr` to an MSI `vector` so dispatch wakes it when the vector fires (the MSI
// sibling of bind()). Returns false if the vector is already bound to a live Interrupt.
pub fn bind_msi(vector: u32, intr: &Arc<Interrupt>) -> bool {
	if !is_msi(vector) {
		return false;
	}
	REGISTRY.bind((vector - MSI_BASE as u32) as usize, intr)
}

// End-of-interrupt for a serviced vector. x86 MSI is edge-triggered and the LAPIC EOI
// is issued from the ISR stub, so there is no source to complete here: a no-op, kept for
// the portable SYS_INTERRUPT_ACK path (the riscv PLIC completes its level source here).
pub fn eoi(_vector: u32) {}

// Whether `vector` currently has a live driver binding - an MSI or a claimed line. Used to confirm that a
// crashed driver's interrupt was detached during cleanup.
pub fn is_bound(vector: u32) -> bool {
	if is_msi(vector) {
		return REGISTRY.is_bound((vector - MSI_BASE as u32) as usize);
	}
	line_slot(vector).is_some_and(|slot| LINES[slot].lock().as_ref().is_some_and(|line| line.live().any(|holder| holder.intr.strong_count() != 0)))
}

// Register `handler` for a device-interrupt `vector` (IRQ_BASE..IRQ_BASE+IRQ_COUNT).
pub fn register(vector: u32, handler: HandlerFn) {
	let index = (vector - IRQ_BASE as u32) as usize;
	HANDLERS[index].store(handler as usize, Ordering::SeqCst);
}

// Take the kernel's handler off a device-interrupt `vector`: the console UART's, when a claim takes COM1 and
// its line becomes the claim's to bind. The reacquisition registers it again.
#[cfg(not(test))]
pub fn unregister(vector: u32) {
	let index = (vector - IRQ_BASE as u32) as usize;
	HANDLERS[index].store(0, Ordering::SeqCst);
}

// Common interrupt path: invoke the registered handler (if any), then EOI.
fn dispatch(vector: u8) {
	// A gate does not clear EFLAGS.AC: drop any user-set (or interrupted-window)
	// AC so the handler runs with SMAP enforced; iretq restores the interrupted
	// context's own AC.
	super::paging::clac_on_entry();
	crate::idle::interrupt(crate::idle::Cause::Device(vector as u32));
	let index = (vector - IRQ_BASE) as usize;
	let raw = HANDLERS[index].load(Ordering::SeqCst);
	if raw != 0 {
		let handler: HandlerFn = unsafe { core::mem::transmute::<usize, HandlerFn>(raw) };
		handler(vector as u32);
	}
	// Deliver to the driver whose claim holds this line, if any - a level line masked until it acknowledges.
	signal_line(vector as u32);
	apic::eoi();
}

// A vector of the wired pool: a claimed line above GSI 15.
fn dispatch_wired(vector: u8) {
	super::paging::clac_on_entry();
	crate::idle::interrupt(crate::idle::Cause::Device(vector as u32));
	signal_line(vector as u32);
	apic::eoi();
}

// MSI dispatch: edge-triggered, so just wake the bound driver and EOI - no
// mask/unmask dance (there is no shared level line to gate, unlike the INTx path).
fn dispatch_msi(vector: u8) {
	super::paging::clac_on_entry();
	crate::idle::interrupt(crate::idle::Cause::Device(vector as u32));
	REGISTRY.dispatch((vector - MSI_BASE) as usize);
	apic::eoi();
}

macro_rules! irq_stub {
	($name:ident, $vector:expr_2021) => {
		extern "x86-interrupt" fn $name(_frame: InterruptStackFrame) {
			dispatch($vector);
		}
	};
}

irq_stub!(irq0, 32);
irq_stub!(irq1, 33);
irq_stub!(irq2, 34);
irq_stub!(irq3, 35);
irq_stub!(irq4, 36);
irq_stub!(irq5, 37);
irq_stub!(irq6, 38);
irq_stub!(irq7, 39);
irq_stub!(irq8, 40);
irq_stub!(irq9, 41);
irq_stub!(irq10, 42);
irq_stub!(irq11, 43);
irq_stub!(irq12, 44);
irq_stub!(irq13, 45);
irq_stub!(irq14, 46);
irq_stub!(irq15, 47);

// Build the MSI stub table: the x86-interrupt ABI passes no vector number, so
// every vector needs its own tiny entry point - the macro mints one anonymous
// stub per listed vector and collects their function pointers.
macro_rules! msi_stubs {
	($($v:literal),* $(,)?) => {
		[$({
			extern "x86-interrupt" fn stub(_frame: InterruptStackFrame) {
				dispatch_msi($v);
			}
			stub as extern "x86-interrupt" fn(InterruptStackFrame)
		}),*]
	};
}

#[rustfmt::skip]
const MSI_STUBS: [extern "x86-interrupt" fn(InterruptStackFrame); MSI_COUNT] = msi_stubs![
	48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63,
	64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79,
	80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95,
	96, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111,
	112, 113, 114, 115, 116, 117, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127,
	128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143,
	144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 159,
	160, 161, 162, 163, 164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 174, 175,
	176, 177, 178, 179, 180, 181, 182, 183, 184, 185, 186, 187, 188, 189, 190, 191,
	192, 193, 194, 195, 196, 197, 198, 199, 200, 201, 202, 203, 204, 205, 206, 207,
	208, 209, 210, 211, 212, 213, 214, 215, 216, 217, 218, 219, 220, 221, 222, 223,
	224, 225, 226, 227, 228, 229, 230, 231, 232, 233, 234, 235, 236, 237, 238, 239,
];

// The wired pool's stubs, one per vector for the reason the MSI ones are.
macro_rules! wired_stubs {
	($($v:literal),* $(,)?) => {
		[$({
			extern "x86-interrupt" fn stub(_frame: InterruptStackFrame) {
				dispatch_wired($v);
			}
			stub as extern "x86-interrupt" fn(InterruptStackFrame)
		}),*]
	};
}

#[rustfmt::skip]
const WIRED_STUBS: [extern "x86-interrupt" fn(InterruptStackFrame); WIRED_COUNT] = wired_stubs![
	241, 242, 243, 244, 245, 246, 247, 248, 249, 250, 251, 252, 253, 254,
];

// Spurious LAPIC interrupts must not signal EOI, so they bypass the dispatcher.
extern "x86-interrupt" fn spurious(_frame: InterruptStackFrame) {}

// The cross-core wake IPI: the delivery itself is the whole message (it bounces a
// halted core out of HLT so its idle loop re-checks the run queue), so the handler
// only acknowledges it.
extern "x86-interrupt" fn wake_ipi(_frame: InterruptStackFrame) {
	// The wake IPI carries two errands now: bounce a halted core into its run queue, and
	// answer a TLB shootdown. Both are "look at something you were told about", and one
	// interrupt is cheaper than two vectors.
	crate::idle::interrupt(crate::idle::Cause::Ipi);
	crate::mem::tlb::service_pending();
	apic::eoi();
}

// The LAPIC timer vector. Unlike the generic IRQ stubs it preempts: after counting
// the tick and signalling EOI, it rotates to the next ready thread. EOI is sent
// BEFORE the switch so the LAPIC keeps delivering ticks while this thread is
// descheduled. Ring 3 is preempted too: its interrupt frame lands on the thread's
// own kernel stack (per-thread TSS.RSP0, retargeted by the scheduler and by
// usermode::enter), so the switch travels with the thread; the CPL is passed down
// so a killed process spinning in ring 3 can be retired at its next tick.
extern "x86-interrupt" fn timer(frame: InterruptStackFrame) {
	// The timer is the one entry that context-switches: without this, an AC set by
	// the interrupted context (ring-3 code may set it freely) would leak into the
	// next thread's kernel execution, suspending SMAP there.
	super::paging::clac_on_entry();
	crate::idle::timer_interrupt();
	apic::on_timer_tick();
	apic::eoi();
	// Where the tick found what it interrupted, for its record (`sched::Interrupted`): RIP and RSP from the CPU's own frame,
	// which in 64-bit mode carries the stack pointer whether or not the privilege changed. No link register: x86_64 has
	// none, and the return address of a leaf it interrupted is the first word on that stack.
	crate::sched::on_timer_preempt(frame.code_segment & 3 == 3, crate::sched::Interrupted { pc: frame.instruction_pointer, link: 0, sp: frame.stack_pointer });
}

const STUBS: [extern "x86-interrupt" fn(InterruptStackFrame); IRQ_COUNT] = [irq0, irq1, irq2, irq3, irq4, irq5, irq6, irq7, irq8, irq9, irq10, irq11, irq12, irq13, irq14, irq15];

// Install the IRQ stubs and the spurious handler into the IDT.
pub fn init() {
	for (i, stub) in STUBS.iter().enumerate() {
		idt::set_gate(IRQ_BASE as usize + i, *stub);
	}
	// MSI-X vectors get their own edge-triggered stubs in the band above the INTx window.
	for (i, stub) in MSI_STUBS.iter().enumerate() {
		idt::set_gate(MSI_BASE as usize + i, *stub);
	}
	// The wired pool, for claimed lines above GSI 15.
	for (i, stub) in WIRED_STUBS.iter().enumerate() {
		idt::set_gate(WIRED_BASE as usize + i, *stub);
	}
	// The cross-core wake IPI: delivery is the message, the handler only EOIs.
	idt::set_gate(WAKE_VECTOR as usize, wake_ipi);
	// Materialise the MSI-X table mapping region's page tables now, while the kernel
	// PML4 is active and before any process address space is created, so later per-device
	// mappings under it land in the shared kernel half and are visible everywhere.
	super::paging::map_page(MSIX_VIRT_BASE, 0, super::paging::WRITABLE | super::paging::NO_EXECUTE);
	super::paging::unmap_page(MSIX_VIRT_BASE);
	// The timer vector preempts, so it gets a dedicated stub instead of the generic
	// count-and-dispatch path.
	idt::set_gate(TIMER_VECTOR as usize, timer);
	idt::set_gate(SPURIOUS_VECTOR as usize, spurious);
}

#[cfg(test)]
mod tests;
