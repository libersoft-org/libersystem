// riscv64 traps - the S-mode trap vector (STVEC) and fault decode.
//
// RISC-V has ONE trap entry (STVEC, direct mode): every exception and delegated
// interrupt enters `__trap_entry` in S-mode with the cause in SCAUSE, the faulting
// address / bad instruction in STVAL, and the return PC in SEPC. The entry saves the
// integer register frame + SEPC + SSTATUS, calls `riscv64_trap`, restores, and
// `sret`s back. OpenSBI delegates the S-mode-relevant traps to us via medeleg (page
// faults, breakpoint, U-mode ecall); M-mode keeps the rest (S-mode ecall = SBI).
//
// The fault split the kernel wants: a U-mode (userspace) fault terminates only the
// faulting process (the resumable stack-growth fault + terminate_user land with the
// usermode path in a later increment); an S-mode (kernel) fault is a bug and halts.
//
// Frame layout (68 u64 slots, 544 bytes): [0]=x0(unused) [1]=ra [2]=sp [3]=gp
// [4]=tp [5..31]=x5..x31 [32]=sepc [33]=sstatus [34..66]=f0..f31 [66]=fcsr [67]=pad.
//
// The FP register file (f0..f31 + fcsr) is saved and restored on EVERY trap. The
// kernel is compiled with hardware float (rv64gc) and its trap/scheduler path uses
// FP (switch_context saves the callee-saved fs regs; the Rust handler may touch any
// caller-saved ft/fa reg), so a trap that does not preserve the FULL FP state would
// silently corrupt the trapped thread's caller-saved FP registers. Userspace runs
// with hardware float too, so a timer preemption (or a blocking syscall's context
// switch) of a thread mid-FP-computation - e.g. a vectorized memcpy in the storage
// service's filesystem writes - would resume with clobbered FP and write wrong bytes.
// SSTATUS.FS is enabled at boot (and on every hart), so the fsd/fld/frcsr never trap.

use core::arch::global_asm;

global_asm!(
	r#"
.section .text.trap, "ax"
.balign 4
.global __trap_entry
__trap_entry:
	// Switch to the kernel trap stack. SSCRATCH holds the kernel trap sp while the
	// hart runs in U-mode, and 0 while it runs in S-mode. Swap sp <-> sscratch: a
	// non-zero result means the trap came from U-mode (sp is now the kernel stack);
	// a zero result is a nested S-mode trap, so swap back to recover the kernel sp.
	csrrw   sp, sscratch, sp
	bnez    sp, 1f
	csrrw   sp, sscratch, sp        // from S-mode: restore sp; sscratch stays 0
1:
	addi    sp, sp, -544
	sd      x1,  1*8(sp)
	// Save x5 (t0) BEFORE using t0 as scratch below - otherwise the trapped
	// context's t0 is overwritten by the sscratch/sp computation and lost, and the
	// thread resumes with a corrupt t0 (a caller-saved temp a tight loop may hold
	// live). This silently corrupted whatever the interrupted code kept in t0.
	sd      x5,  5*8(sp)
	// frame[2] = the pre-trap sp. From U-mode the original user sp is now in
	// sscratch; from S-mode sscratch is 0, so the pre-trap sp is sp + 544.
	csrr    t0, sscratch
	bnez    t0, 2f
	addi    t0, sp, 544
2:
	sd      t0,  2*8(sp)
	csrw    sscratch, zero          // S-mode convention while the handler runs
	sd      x3,  3*8(sp)
	sd      x4,  4*8(sp)
	// THE KERNEL'S OWN `tp`, ESTABLISHED BEFORE ANY RUST RUNS (KERN-ARCH-001).
	//
	// `tp` is x4, an ordinary register in U-mode, and the line above has just saved the user's
	// value into the frame - so from here it may be replaced. It must be: every per-CPU access in
	// the kernel reads `tp` and dereferences it, and until now that was an address RING 3 CHOSE.
	// `percpu::set_from_user` WROTE through it on the syscall path, which is an arbitrary S-mode
	// write from an unprivileged process.
	//
	// The trusted value is parked eight bytes below the trap sp - by `riscv64_enter_umode` for the
	// first excursion and by `__trap_return` for every one after it, each time by the hart that is
	// about to return, so a thread resumed on a different hart gets THAT hart's pointer. `sp` is
	// 544 below the trap sp here, so the word is at 536(sp): inside the frame, in the sixteen bytes
	// at its top that hold no register.
	//
	// Only for a trap from U-mode. An S-mode trap already has the kernel's `tp` in `tp`, and
	// 536(sp) then belongs to the frame it interrupted.
	csrr    t0, sstatus
	andi    t0, t0, 0x100
	bnez    t0, 4f
	ld      tp, 536(sp)
4:
	sd      x6,  6*8(sp)
	sd      x7,  7*8(sp)
	sd      x8,  8*8(sp)
	sd      x9,  9*8(sp)
	sd      x10, 10*8(sp)
	sd      x11, 11*8(sp)
	sd      x12, 12*8(sp)
	sd      x13, 13*8(sp)
	sd      x14, 14*8(sp)
	sd      x15, 15*8(sp)
	sd      x16, 16*8(sp)
	sd      x17, 17*8(sp)
	sd      x18, 18*8(sp)
	sd      x19, 19*8(sp)
	sd      x20, 20*8(sp)
	sd      x21, 21*8(sp)
	sd      x22, 22*8(sp)
	sd      x23, 23*8(sp)
	sd      x24, 24*8(sp)
	sd      x25, 25*8(sp)
	sd      x26, 26*8(sp)
	sd      x27, 27*8(sp)
	sd      x28, 28*8(sp)
	sd      x29, 29*8(sp)
	sd      x30, 30*8(sp)
	sd      x31, 31*8(sp)
	csrr    t0, sepc
	sd      t0, 32*8(sp)
	csrr    t1, sstatus
	sd      t1, 33*8(sp)
	// Save the full FP register file so the handler (and any thread it switches
	// to) cannot corrupt the trapped thread's caller-saved FP registers.
	fsd     f0,  34*8(sp)
	fsd     f1,  35*8(sp)
	fsd     f2,  36*8(sp)
	fsd     f3,  37*8(sp)
	fsd     f4,  38*8(sp)
	fsd     f5,  39*8(sp)
	fsd     f6,  40*8(sp)
	fsd     f7,  41*8(sp)
	fsd     f8,  42*8(sp)
	fsd     f9,  43*8(sp)
	fsd     f10, 44*8(sp)
	fsd     f11, 45*8(sp)
	fsd     f12, 46*8(sp)
	fsd     f13, 47*8(sp)
	fsd     f14, 48*8(sp)
	fsd     f15, 49*8(sp)
	fsd     f16, 50*8(sp)
	fsd     f17, 51*8(sp)
	fsd     f18, 52*8(sp)
	fsd     f19, 53*8(sp)
	fsd     f20, 54*8(sp)
	fsd     f21, 55*8(sp)
	fsd     f22, 56*8(sp)
	fsd     f23, 57*8(sp)
	fsd     f24, 58*8(sp)
	fsd     f25, 59*8(sp)
	fsd     f26, 60*8(sp)
	fsd     f27, 61*8(sp)
	fsd     f28, 62*8(sp)
	fsd     f29, 63*8(sp)
	fsd     f30, 64*8(sp)
	fsd     f31, 65*8(sp)
	frcsr   t0
	sd      t0,  66*8(sp)
	csrr    a0, scause
	csrr    a1, stval
	mv      a2, sp
	call    riscv64_trap
	// Restore the FP register file before the integer frame (fscsr uses t0).
	ld      t0,  66*8(sp)
	fscsr   t0
	fld     f0,  34*8(sp)
	fld     f1,  35*8(sp)
	fld     f2,  36*8(sp)
	fld     f3,  37*8(sp)
	fld     f4,  38*8(sp)
	fld     f5,  39*8(sp)
	fld     f6,  40*8(sp)
	fld     f7,  41*8(sp)
	fld     f8,  42*8(sp)
	fld     f9,  43*8(sp)
	fld     f10, 44*8(sp)
	fld     f11, 45*8(sp)
	fld     f12, 46*8(sp)
	fld     f13, 47*8(sp)
	fld     f14, 48*8(sp)
	fld     f15, 49*8(sp)
	fld     f16, 50*8(sp)
	fld     f17, 51*8(sp)
	fld     f18, 52*8(sp)
	fld     f19, 53*8(sp)
	fld     f20, 54*8(sp)
	fld     f21, 55*8(sp)
	fld     f22, 56*8(sp)
	fld     f23, 57*8(sp)
	fld     f24, 58*8(sp)
	fld     f25, 59*8(sp)
	fld     f26, 60*8(sp)
	fld     f27, 61*8(sp)
	fld     f28, 62*8(sp)
	fld     f29, 63*8(sp)
	fld     f30, 64*8(sp)
	fld     f31, 65*8(sp)
	ld      t0, 32*8(sp)
	csrw    sepc, t0
	ld      t1, 33*8(sp)
	csrw    sstatus, t1
	// If returning to U-mode (SSTATUS.SPP == 0), reload SSCRATCH with the kernel trap
	// sp so the next U-mode trap lands here again; for S-mode it stays 0. Decide this
	// while t1 still holds sstatus (before the temp registers are reloaded below).
	andi    t0, t1, 0x100
	bnez    t0, 3f
	addi    t0, sp, 544
	// AND PARK THIS HART'S `tp` WHERE THE NEXT TRAP WILL LOOK (KERN-ARCH-001). Written by the hart
	// that is returning, so a user thread resumed on a different hart from the one it trapped on
	// finds the right pointer. `tp` is still the kernel's here - the frame's copy is restored below.
	sd      tp, -8(t0)
	csrw    sscratch, t0
3:
	ld      x1,  1*8(sp)
	ld      x3,  3*8(sp)
	ld      x4,  4*8(sp)
	ld      x5,  5*8(sp)
	ld      x6,  6*8(sp)
	ld      x7,  7*8(sp)
	ld      x8,  8*8(sp)
	ld      x9,  9*8(sp)
	ld      x10, 10*8(sp)
	ld      x11, 11*8(sp)
	ld      x12, 12*8(sp)
	ld      x13, 13*8(sp)
	ld      x14, 14*8(sp)
	ld      x15, 15*8(sp)
	ld      x16, 16*8(sp)
	ld      x17, 17*8(sp)
	ld      x18, 18*8(sp)
	ld      x19, 19*8(sp)
	ld      x20, 20*8(sp)
	ld      x21, 21*8(sp)
	ld      x22, 22*8(sp)
	ld      x23, 23*8(sp)
	ld      x24, 24*8(sp)
	ld      x25, 25*8(sp)
	ld      x26, 26*8(sp)
	ld      x27, 27*8(sp)
	ld      x28, 28*8(sp)
	ld      x29, 29*8(sp)
	ld      x30, 30*8(sp)
	ld      x31, 31*8(sp)
	ld      x2,  2*8(sp)             // restore sp last (base for the loads above)
	sret
"#
);

unsafe extern "C" {
	fn __trap_entry();
}

// SCAUSE bit 63 = interrupt (vs exception); the low bits are the cause code.
const CAUSE_INTERRUPT: u64 = 1 << 63;
// Exception cause codes.
// An instruction the hart will not execute: `unimp`, or a privileged one from U-mode. Named so a
// crash record can say "invalid opcode" rather than falling into the general-protection bucket.
const EXC_ILLEGAL_INSTRUCTION: u64 = 2;
const EXC_BREAKPOINT: u64 = 3;
const EXC_ECALL_U: u64 = 8;
const EXC_INSTR_PAGE_FAULT: u64 = 12;
const EXC_LOAD_PAGE_FAULT: u64 = 13;
const EXC_STORE_PAGE_FAULT: u64 = 15;
// SSTATUS.SPP (bit 8): the privilege the trap came from (1 = S-mode, 0 = U-mode).
const SSTATUS_SPP: u64 = 1 << 8;
// Frame slot indices.
const FRAME_SEPC: usize = 32;
const FRAME_SSTATUS: usize = 33;

// Point STVEC at `__trap_entry` in direct mode (low 2 bits = 0), and clear SSCRATCH
// (the S-mode convention; the U-mode trap path will use it later). Call once per hart.
pub fn init() {
	let stvec = __trap_entry as *const () as usize as u64;
	unsafe {
		core::arch::asm!(
			"csrw stvec, {0}",
			"csrw sscratch, zero",
			in(reg) stvec,
			options(nostack, preserves_flags),
		);
	}
}

// The common trap handler, called from `__trap_entry` with the cause, the trap value,
// and a pointer to the saved register frame.
#[unsafe(no_mangle)]
extern "C" fn riscv64_trap(scause: u64, stval: u64, frame: *mut u64) {
	// CLOSE THE USER-ACCESS WINDOW for the duration of the handler. A trap taken inside a
	// `user_access` window would otherwise run this whole function - and anything it schedules -
	// with SSTATUS.SUM set, and a trap that context-switches would leak the window into the next
	// thread. The frame saved SSTATUS before this ran and the return path restores it, so the
	// interrupted code gets its window back untouched. x86 does the same thing at every entry
	// point; this side had nothing to do it with until SUM stopped being permanent.
	super::paging::clac_on_entry();
	if scause & CAUSE_INTERRUPT != 0 {
		let code = scause & 0xff;
		// S-mode timer interrupt (code 5): advance the tick + re-arm, then let the
		// scheduler preempt the running thread. External (PLIC) interrupts are wired
		// in a later increment.
		if code == 5 {
			crate::idle::timer_interrupt();
			super::apic::on_timer_tick();
			let from_user = unsafe { *frame.add(FRAME_SSTATUS) } & SSTATUS_SPP == 0;
			// Where the tick found what it interrupted, for its record (`sched::Interrupted`): SEPC, ra in slot 1, and in
			// slot 2 the stack pointer the trap came from - the user's for U-mode, the kernel's for S-mode.
			let at = unsafe { crate::sched::Interrupted { pc: *frame.add(FRAME_SEPC), link: *frame.add(1), sp: *frame.add(2) } };
			crate::sched::on_timer_preempt(from_user, at);
		} else if code == 1 {
			// S-mode software interrupt: a cross-hart wake IPI. Clear the pending bit
			// (SIP.SSIP); the hart is now awake and will re-check the run queue.
			unsafe { core::arch::asm!("csrci sip, 2", options(nostack, preserves_flags)) };
			crate::idle::interrupt(crate::idle::Cause::Ipi);
			// And run any IMSIC disable this hart was asked for. An interrupt file can only be
			// written by the hart that owns it, so a teardown running elsewhere asks through this
			// mailbox - and the requester is waiting on a bound for the answer.
			super::imsic::service_pending_disables();
			// And service a TLB shootdown if one is what the IPI was for. The x86_64 and
			// aarch64 handlers have always done this; this one did not, so a shootdown was
			// only ever acted on when a hart happened to reach the idle loop - and a hart busy
			// in kernel code kept its stale translations for as long as it stayed busy. That
			// is the exact failure the shootdown exists to prevent, on the one port where
			// nobody had run it: `a_shootdown_makes_another_core_stop_using_the_old_
			// translation` reported "6/7 acknowledgements" and the reader still saw the old
			// frame.
			crate::mem::tlb::service_pending();
		} else if code == 9 {
			// S-mode external interrupt: an IMSIC-delivered device MSI. Claim each pending
			// EID and wake its bound driver (all inside handle_external, edge-triggered).
			super::imsic::handle_external();
		}
		return;
	}
	let code = scause & 0xff;

	let sepc = unsafe { *frame.add(FRAME_SEPC) };
	let sstatus = unsafe { *frame.add(FRAME_SSTATUS) };
	let from_user = sstatus & SSTATUS_SPP == 0;

	// Breakpoint (ebreak) IN S-MODE: a resumable trap - advance SEPC past the instruction
	// (2 bytes if compressed, else 4) and return via sret.
	//
	// WHERE IT CAME FROM IS ASKED FIRST NOW (KERN-ARCH-003). This branch used to run before the
	// `from_user` line above and read the instruction at `sepc` with `read_volatile` to decide its
	// length. Trap entry clears `sstatus.SUM`, so for a U-mapped page that supervisor read FAULTS -
	// a nested page fault with no usercopy fixup, which reaches the fatal supervisor path. Any
	// RISC-V user process could stop the machine with one `ebreak`.
	//
	// A U-mode breakpoint is handled below with every other user fault: this kernel attaches no
	// debugger, so the process that executed it ends, and nothing dereferences its PC to find out
	// how long the instruction was.
	if code == EXC_BREAKPOINT && !from_user {
		unsafe {
			let half = core::ptr::read_volatile(sepc as *const u16);
			let len = if half & 3 == 3 { 4 } else { 2 };
			*frame.add(FRAME_SEPC) = sepc + len;
		}
		return;
	}

	// A U-mode trap is either a system call (ecall) or a fault that terminates only the
	// faulting process (a store/load fault inside a stack span is demand-paged growth).
	if from_user {
		// U-mode ecall = syscall: a7 = number, a0..a3 = args, a0 = result. Advance SEPC
		// past the 4-byte ecall so we resume after it (irrelevant for SYS_USER_EXIT,
		// which unwinds back to the kernel that entered U-mode).
		if code == EXC_ECALL_U {
			unsafe { *frame.add(FRAME_SEPC) = sepc + 4 };
			if unsafe { super::syscall::dispatch(frame) } {
				super::usermode::exit_to_kernel();
			}
			return;
		}
		// Demand-paged stack growth: a not-present store/load inside a thread's stack
		// span maps a page and retries the faulting access.
		if (code == EXC_STORE_PAGE_FAULT || code == EXC_LOAD_PAGE_FAULT) && crate::fault::grow_user_stack(stval, 0) {
			return;
		}
		// Any other U-mode fault tears down just this process.
		let kind = match code {
			EXC_INSTR_PAGE_FAULT | EXC_LOAD_PAGE_FAULT | EXC_STORE_PAGE_FAULT => crate::fault::FAULT_PAGE,
			EXC_BREAKPOINT => crate::fault::FAULT_BREAKPOINT,
			EXC_ILLEGAL_INSTRUCTION => crate::fault::FAULT_INVALID_OPCODE,
			_ => crate::fault::FAULT_GENERAL_PROTECTION,
		};
		crate::fault::terminate_user(crate::fault::FaultInfo { kind, error_code: scause, address: stval, instruction_pointer: sepc });
	}

	// An S-mode fault is a kernel bug, with ONE exception: an instruction the kernel declared may
	// fault, because it is copying to or from a userspace address another thread can unmap
	// underneath it. Those resume at their fixup with the copy reporting how far it got.
	//
	// Matched on the faulting instruction EXACTLY, never by range, so this can only rescue an
	// address a copy routine put in the table itself; anything else still halts, which is what keeps
	// a real kernel bug loud.
	//
	// The resume is the saved SEPC in the trap frame - `sret` reloads it from there - which is an
	// ordinary memory write rather than the volatile dance x86_64 needs, because the frame is a
	// pointer the compiler cannot decide is dead.
	if let Some(fixup) = crate::extable::fixup_for(sepc, stval) {
		unsafe { *frame.add(FRAME_SEPC) = fixup };
		return;
	}

	// AND ONE MORE IN A TEST BUILD: the armed SUM probe. The property under test is that a
	// supervisor access to a U-mapped page outside `user_access` is refused, and the refusal IS a
	// supervisor fault - which the branch below halts on, as it should. The probe records the cause
	// and retires the probing thread so the suite can assert on it, the same hook the x86_64 IDT
	// uses for SMAP/SMEP.
	#[cfg(test)]
	if crate::fault::smap_probe_trip(stval, scause) {
		crate::sched::exit();
	}

	// Anything else reaching here is a kernel bug: report it and halt.
	let cause = match code {
		1 => "instruction access fault",
		2 => "illegal instruction",
		5 => "load access fault",
		7 => "store access fault",
		EXC_INSTR_PAGE_FAULT => "instruction page fault",
		EXC_LOAD_PAGE_FAULT => "load page fault",
		EXC_STORE_PAGE_FAULT => "store page fault",
		_ => "trap",
	};
	// THE TERMINAL-PATH WRITER BEFORE THE FIRST LINE, as on every path that ends the machine: these lines would
	// otherwise go into a ring nothing drains once this hart halts with a driver holding the UART.
	super::serial::flush_sync();
	crate::serial_println!("riscv64 S-MODE TRAP: {cause} (scause={scause:#x}) stval={stval:#x} sepc={sepc:#x}");
	crate::serial_println!("riscv64: unhandled kernel trap - halting");
	super::halt_loop()
}

#[cfg(test)]
mod tests;
