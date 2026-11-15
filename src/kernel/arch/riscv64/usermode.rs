// riscv64 U-mode (userspace) entry / return + the embedded ring-3 probe programs.
//
// `riscv64_enter_umode(entry, user_sp, arg, resume_slot)` saves the kernel's
// callee-saved registers onto the current (per-thread) kernel stack, parks that
// resume stack pointer in `*resume_slot` (the calling thread's syscall_rsp slot),
// points SSCRATCH at the kernel trap stack (so a trap from U-mode switches stacks in
// `__trap_entry`), sets SEPC / SSTATUS for a return to U-mode with interrupts enabled,
// and `sret`s down to U-mode with a0 = arg, sp = user_sp and every other register, integer
// and FP, zero - fcsr too. It does not return here; when the U-mode
// program makes SYS_USER_EXIT, `riscv64_trap` calls `exit_to_kernel`, which reloads
// the parked block and `ret`s - unwinding straight back into `enter`. The resume
// state is per-thread (on each thread's own stack, addressed by its own slot), so
// several U-mode threads can be mid-excursion at once.
//
// S-mode interrupts are masked (SSTATUS.SIE = 0) across the transition so a timer
// interrupt cannot fire in the window where SSCRATCH is armed but the hart is still
// in S-mode; `sret` restores SIE from SPIE = 1, so U-mode itself is preemptible.

use core::arch::global_asm;

#[cfg(test)]
pub const FAULT_PROBE_ADDR: u64 = 0x0dea_d000;

global_asm!(
	r#"
.section .text, "ax"
.global riscv64_enter_umode
riscv64_enter_umode:                // a0=entry a1=user_sp a2=arg a3=resume_slot
	csrci   sstatus, 2              // clear SSTATUS.SIE (no S-mode IRQ during the switch)
	addi    sp, sp, -208
	sd      ra,   0*8(sp)
	sd      s0,   1*8(sp)
	sd      s1,   2*8(sp)
	sd      s2,   3*8(sp)
	sd      s3,   4*8(sp)
	sd      s4,   5*8(sp)
	sd      s5,   6*8(sp)
	sd      s6,   7*8(sp)
	sd      s7,   8*8(sp)
	sd      s8,   9*8(sp)
	sd      s9,  10*8(sp)
	sd      s10, 11*8(sp)
	sd      s11, 12*8(sp)
	fsd     fs0, 13*8(sp)
	fsd     fs1, 14*8(sp)
	fsd     fs2, 15*8(sp)
	fsd     fs3, 16*8(sp)
	fsd     fs4, 17*8(sp)
	fsd     fs5, 18*8(sp)
	fsd     fs6, 19*8(sp)
	fsd     fs7, 20*8(sp)
	fsd     fs8, 21*8(sp)
	fsd     fs9, 22*8(sp)
	fsd     fs10, 23*8(sp)
	fsd     fs11, 24*8(sp)
	sd      sp, 0(a3)               // *resume_slot = kernel resume sp
	// A TRUSTED `tp` FOR THE TRAP PATH TO FIND (KERN-ARCH-001).
	//
	// `tp` is an ordinary register in U-mode, so the value the trap entry inherits is one ring 3
	// chose - and the kernel dereferenced it to reach per-CPU state. The kernel's own `tp` is right
	// here, in S-mode, so it is parked eight bytes below the trap sp; `__trap_entry` loads it back
	// before any Rust runs. Eight bytes below is inside the tail of the frame the trap will push
	// (544 bytes, of which the top 16 hold no register), so nothing else claims it.
	sd      tp, -8(sp)
	csrw    sscratch, sp            // kernel trap sp for the U-mode trap path
	csrr    t0, sstatus
	li      t1, 0x100
	not     t1, t1
	and     t0, t0, t1              // SSTATUS.SPP = 0 -> sret returns to U-mode
	ori     t0, t0, 0x20           // SSTATUS.SPIE = 1 -> SIE = 1 after sret
	csrw    sstatus, t0
	csrw    sepc, a0               // U-mode entry pc
	mv      sp, a1                 // U-mode stack pointer
	mv      a0, a2                 // arg -> a0
	// NOTHING BUT a0 AND sp CROSSES INTO U-MODE.
	//
	// Every other register reached the program's first instruction holding what the kernel last left in it: ra a
	// kernel return address, tp this hart's per-CPU block, a3 the address of the thread's resume slot, a1 and a2 the
	// stack and the argument again, t0 and t1 the sstatus arithmetic above, the s registers whatever the kernel's
	// caller kept in them, and the whole FP file and fcsr what the kernel last computed. A later return to U-mode
	// restores the frame its trap saved, so this is the one path that decides what a fresh context starts with. The
	// kernel's ra, s0..s11 and fs0..fs11 wait on the stack above and its tp below it, so clearing them costs nothing.
	li      ra,  0
	li      gp,  0
	li      tp,  0
	li      t0,  0
	li      t1,  0
	li      t2,  0
	li      s0,  0
	li      s1,  0
	li      a1,  0
	li      a2,  0
	li      a3,  0
	li      a4,  0
	li      a5,  0
	li      a6,  0
	li      a7,  0
	li      s2,  0
	li      s3,  0
	li      s4,  0
	li      s5,  0
	li      s6,  0
	li      s7,  0
	li      s8,  0
	li      s9,  0
	li      s10, 0
	li      s11, 0
	li      t3,  0
	li      t4,  0
	li      t5,  0
	li      t6,  0
	fmv.d.x f0,  zero
	fmv.d.x f1,  zero
	fmv.d.x f2,  zero
	fmv.d.x f3,  zero
	fmv.d.x f4,  zero
	fmv.d.x f5,  zero
	fmv.d.x f6,  zero
	fmv.d.x f7,  zero
	fmv.d.x f8,  zero
	fmv.d.x f9,  zero
	fmv.d.x f10, zero
	fmv.d.x f11, zero
	fmv.d.x f12, zero
	fmv.d.x f13, zero
	fmv.d.x f14, zero
	fmv.d.x f15, zero
	fmv.d.x f16, zero
	fmv.d.x f17, zero
	fmv.d.x f18, zero
	fmv.d.x f19, zero
	fmv.d.x f20, zero
	fmv.d.x f21, zero
	fmv.d.x f22, zero
	fmv.d.x f23, zero
	fmv.d.x f24, zero
	fmv.d.x f25, zero
	fmv.d.x f26, zero
	fmv.d.x f27, zero
	fmv.d.x f28, zero
	fmv.d.x f29, zero
	fmv.d.x f30, zero
	fmv.d.x f31, zero
	fscsr   zero
	sret

.global riscv64_exit_umode
riscv64_exit_umode:                 // a0 = parked resume sp
	mv      sp, a0
	ld      ra,   0*8(sp)
	ld      s0,   1*8(sp)
	ld      s1,   2*8(sp)
	ld      s2,   3*8(sp)
	ld      s3,   4*8(sp)
	ld      s4,   5*8(sp)
	ld      s5,   6*8(sp)
	ld      s6,   7*8(sp)
	ld      s7,   8*8(sp)
	ld      s8,   9*8(sp)
	ld      s9,  10*8(sp)
	ld      s10, 11*8(sp)
	ld      s11, 12*8(sp)
	fld     fs0, 13*8(sp)
	fld     fs1, 14*8(sp)
	fld     fs2, 15*8(sp)
	fld     fs3, 16*8(sp)
	fld     fs4, 17*8(sp)
	fld     fs5, 18*8(sp)
	fld     fs6, 19*8(sp)
	fld     fs7, 20*8(sp)
	fld     fs8, 21*8(sp)
	fld     fs9, 22*8(sp)
	fld     fs10, 23*8(sp)
	fld     fs11, 24*8(sp)
	addi    sp, sp, 208
	ret
"#
);

unsafe extern "C" {
	fn riscv64_enter_umode(entry: u64, user_sp: u64, arg: u64, resume_slot: *mut u64);
	fn riscv64_exit_umode(resume_sp: u64) -> !;
}

// Drop to U-mode at `entry` with sp = `user_stack` and a0 = `arg`. The call "returns"
// here when the U-mode program makes SYS_USER_EXIT. The resume state is parked in the
// calling thread's syscall_rsp slot, so concurrent U-mode threads do not clobber one
// another. S-mode interrupts are re-enabled on return (the trap that unwound us here
// left them masked).
pub unsafe fn enter(entry: u64, user_stack: u64, arg: u64) {
	let slot = match crate::sched::current_thread() {
		Some(thread) => thread.syscall_rsp_addr(),
		None => return,
	};
	unsafe { riscv64_enter_umode(entry, user_stack, arg, slot) }
	super::enable_interrupts();
	if let Some(thread) = crate::sched::current_thread() {
		thread.set_syscall_rsp(0);
	}
}

// Unwind from a U-mode syscall back to the kernel that called `enter`, using the
// current thread's parked resume pointer.
pub fn exit_to_kernel() -> ! {
	let resume = crate::sched::current_thread().map_or(0, |thread| thread.syscall_rsp_load());
	unsafe { riscv64_exit_umode(resume) }
}

// `enter`, through the probe below: the bitmask it returns names the kernel's callee-saved FP registers the
// excursion did not give back (bit 0 = fs0 .. bit 11 = fs11), zero when the ABI holds. Test-only.
#[cfg(test)]
pub unsafe fn enter_measuring_fp(entry: u64, user_stack: u64, arg: u64) -> u64 {
	unsafe extern "C" {
		fn riscv64_umode_fp_probe(entry: u64, user_sp: u64, arg: u64, resume_slot: *mut u64) -> u64;
	}
	let slot = match crate::sched::current_thread() {
		Some(thread) => thread.syscall_rsp_addr(),
		None => return u64::MAX,
	};
	let mismatch = unsafe { riscv64_umode_fp_probe(entry, user_stack, arg, slot) };
	super::enable_interrupts();
	if let Some(thread) = crate::sched::current_thread() {
		thread.set_syscall_rsp(0);
	}
	mismatch
}

// THE WAY IN AND OUT OF U-MODE, MEASURED.
//
// `riscv64_umode_fp_probe(entry, user_sp, arg, resume_slot)` plants a canary in every register
// `riscv64_enter_umode` does not itself use - x<n> = 0x100 + n, f<n> = 0x200 + n, fcsr every accrued flag and
// round-towards-zero - makes the same call into U-mode `enter` makes, and on the way back returns a bitmask of
// fs0..fs11 whose canary did not survive the excursion. The canaries make the other half exact too: a register the
// way in leaves alone reaches the program holding one of them, where whatever the kernel last left there could have
// been zero. The caller's own registers wait on this frame and are put back, fcsr with them.
//
// In assembly because that is the only way to hold a value in a given register across a call the compiler may also
// keep values in. Interrupts stay masked from the first canary to `sret`, as `riscv64_enter_umode` masks them.
#[cfg(test)]
global_asm!(
	r#"
.section .text, "ax"
.global riscv64_umode_fp_probe
riscv64_umode_fp_probe:             // a0=entry a1=user_sp a2=arg a3=resume_slot
	csrci   sstatus, 2
	addi    sp, sp, -224
	sd      ra,   0*8(sp)
	sd      gp,   1*8(sp)
	sd      s0,   2*8(sp)
	sd      s1,   3*8(sp)
	sd      s2,   4*8(sp)
	sd      s3,   5*8(sp)
	sd      s4,   6*8(sp)
	sd      s5,   7*8(sp)
	sd      s6,   8*8(sp)
	sd      s7,   9*8(sp)
	sd      s8,  10*8(sp)
	sd      s9,  11*8(sp)
	sd      s10, 12*8(sp)
	sd      s11, 13*8(sp)
	fsd     fs0, 14*8(sp)
	fsd     fs1, 15*8(sp)
	fsd     fs2, 16*8(sp)
	fsd     fs3, 17*8(sp)
	fsd     fs4, 18*8(sp)
	fsd     fs5, 19*8(sp)
	fsd     fs6, 20*8(sp)
	fsd     fs7, 21*8(sp)
	fsd     fs8, 22*8(sp)
	fsd     fs9, 23*8(sp)
	fsd     fs10, 24*8(sp)
	fsd     fs11, 25*8(sp)
	frcsr   t0
	sd      t0,  26*8(sp)
	li      gp,  0x103
	li      t2,  0x107
	li      s0,  0x108
	li      s1,  0x109
	li      a4,  0x10e
	li      a5,  0x10f
	li      a6,  0x110
	li      a7,  0x111
	li      s2,  0x112
	li      s3,  0x113
	li      s4,  0x114
	li      s5,  0x115
	li      s6,  0x116
	li      s7,  0x117
	li      s8,  0x118
	li      s9,  0x119
	li      s10, 0x11a
	li      s11, 0x11b
	li      t3,  0x11c
	li      t4,  0x11d
	li      t5,  0x11e
	li      t6,  0x11f
	.irp    n, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31
	li      t0, 0x200 + \n
	fmv.d.x f\n, t0
	.endr
	li      t0, 0x3f
	fscsr   t0
	call    riscv64_enter_umode
	// Back through `riscv64_exit_umode`. fs0 and fs1 are f8 and f9, fs2..fs11 are f18..f27.
	li      a0, 0
	.macro  riscv64_umode_fp_probe_kept reg, canary, bit
	fmv.x.d t0, \reg
	li      t1, \canary
	xor     t0, t0, t1
	snez    t0, t0
	slli    t0, t0, \bit
	or      a0, a0, t0
	.endm
	riscv64_umode_fp_probe_kept fs0, 0x208, 0
	riscv64_umode_fp_probe_kept fs1, 0x209, 1
	riscv64_umode_fp_probe_kept fs2, 0x212, 2
	riscv64_umode_fp_probe_kept fs3, 0x213, 3
	riscv64_umode_fp_probe_kept fs4, 0x214, 4
	riscv64_umode_fp_probe_kept fs5, 0x215, 5
	riscv64_umode_fp_probe_kept fs6, 0x216, 6
	riscv64_umode_fp_probe_kept fs7, 0x217, 7
	riscv64_umode_fp_probe_kept fs8, 0x218, 8
	riscv64_umode_fp_probe_kept fs9, 0x219, 9
	riscv64_umode_fp_probe_kept fs10, 0x21a, 10
	riscv64_umode_fp_probe_kept fs11, 0x21b, 11
	.purgem riscv64_umode_fp_probe_kept
	ld      t0,  26*8(sp)
	fscsr   t0
	fld     fs0, 14*8(sp)
	fld     fs1, 15*8(sp)
	fld     fs2, 16*8(sp)
	fld     fs3, 17*8(sp)
	fld     fs4, 18*8(sp)
	fld     fs5, 19*8(sp)
	fld     fs6, 20*8(sp)
	fld     fs7, 21*8(sp)
	fld     fs8, 22*8(sp)
	fld     fs9, 23*8(sp)
	fld     fs10, 24*8(sp)
	fld     fs11, 25*8(sp)
	ld      s0,   2*8(sp)
	ld      s1,   3*8(sp)
	ld      s2,   4*8(sp)
	ld      s3,   5*8(sp)
	ld      s4,   6*8(sp)
	ld      s5,   7*8(sp)
	ld      s6,   8*8(sp)
	ld      s7,   9*8(sp)
	ld      s8,  10*8(sp)
	ld      s9,  11*8(sp)
	ld      s10, 12*8(sp)
	ld      s11, 13*8(sp)
	ld      gp,   1*8(sp)
	ld      ra,   0*8(sp)
	addi    sp, sp, 224
	ret
"#
);

// The embedded ring-3 probe programs the kernel test suite runs in U-mode (mirrors the
// x86_64 / aarch64 usermode probes). Each returns its position-independent RV64GC
// instruction bytes, copied into a USER page before entering U-mode.
#[cfg(test)]
pub fn program_bytes() -> &'static [u8] {
	as_bytes(&PROGRAM_BASIC)
}
#[cfg(test)]
pub fn program_fault_bytes() -> &'static [u8] {
	as_bytes(&PROGRAM_FAULT)
}
#[cfg(test)]
pub fn program_yield_bytes() -> &'static [u8] {
	as_bytes(&PROGRAM_YIELD)
}
#[cfg(test)]
pub fn program_nx_bytes() -> &'static [u8] {
	as_bytes(&PROGRAM_NX)
}
#[cfg(test)]
pub fn program_ebreak_bytes() -> &'static [u8] {
	as_bytes(&PROGRAM_EBREAK)
}
#[cfg(test)]
pub fn program_compressed_ebreak_bytes() -> &'static [u8] {
	as_bytes(&PROGRAM_C_EBREAK)
}
#[cfg(test)]
pub fn program_illegal_bytes() -> &'static [u8] {
	as_bytes(&PROGRAM_ILLEGAL)
}
#[cfg(test)]
pub fn program_stack_probe_bytes() -> &'static [u8] {
	as_bytes(&PROGRAM_STACK_PROBE)
}
#[cfg(test)]
pub fn program_spin_bytes() -> &'static [u8] {
	as_bytes(&PROGRAM_SPIN)
}
#[cfg(test)]
pub fn program_register_scrub_bytes() -> &'static [u8] {
	as_bytes(&PROGRAM_REGISTER_SCRUB)
}

// Reinterpret a program's 32-bit instruction words as the little-endian byte slice the
// test harness copies into a USER page (RISC-V is little-endian, so the words are
// already in instruction-fetch order).
#[cfg(test)]
fn as_bytes(words: &'static [u32]) -> &'static [u8] {
	unsafe { core::slice::from_raw_parts(words.as_ptr() as *const u8, core::mem::size_of_val(words)) }
}

// RV64 register ABI numbers used below.
#[cfg(test)]
const ZERO: u32 = 0;
#[cfg(test)]
const SP: u32 = 2;
#[cfg(test)]
const T0: u32 = 5;
#[cfg(test)]
const S1: u32 = 9;
#[cfg(test)]
const A0: u32 = 10;
#[cfg(test)]
const A1: u32 = 11;
#[cfg(test)]
const A2: u32 = 12;
#[cfg(test)]
const A3: u32 = 13;
#[cfg(test)]
const A7: u32 = 17;

// RV32I/RV64I instruction encoders (const, so the syscall numbers and immediates bake
// in at compile time). The syscall ABI: a7 = number, a0..a3 = arguments, a0 = result.
#[cfg(test)]
const fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
	(((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}
#[cfg(test)]
const fn li(rd: u32, imm: i32) -> u32 {
	addi(rd, ZERO, imm)
}
#[cfg(test)]
const fn mv(rd: u32, rs: u32) -> u32 {
	addi(rd, rs, 0)
}
#[cfg(test)]
const fn lui(rd: u32, imm20: u32) -> u32 {
	((imm20 & 0xf_ffff) << 12) | (rd << 7) | 0x37
}
#[cfg(test)]
const fn store(rs2: u32, rs1: u32, off: i32, funct3: u32) -> u32 {
	let o = off as u32;
	((o >> 5 & 0x7f) << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | ((o & 0x1f) << 7) | 0x23
}
#[cfg(test)]
const fn sb(rs2: u32, rs1: u32, off: i32) -> u32 {
	store(rs2, rs1, off, 0b000)
}
#[cfg(test)]
const fn sd(rs2: u32, rs1: u32, off: i32) -> u32 {
	store(rs2, rs1, off, 0b011)
}
#[cfg(test)]
const fn ld(rd: u32, rs1: u32, off: i32) -> u32 {
	(((off as u32) & 0xfff) << 20) | (rs1 << 15) | (0b011 << 12) | (rd << 7) | 0x03
}
#[cfg(test)]
const fn jr(rs1: u32) -> u32 {
	(rs1 << 15) | 0x67 // jalr x0, rs1, 0
}
#[cfg(test)]
const fn branch(rs1: u32, rs2: u32, off: i32, funct3: u32) -> u32 {
	let o = off as u32;
	((o >> 12 & 1) << 31) | ((o >> 5 & 0x3f) << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | ((o >> 1 & 0xf) << 8) | ((o >> 11 & 1) << 7) | 0x63
}
#[cfg(test)]
const fn bne(rs1: u32, rs2: u32, off: i32) -> u32 {
	branch(rs1, rs2, off, 0b001)
}
#[cfg(test)]
const fn beq(rs1: u32, rs2: u32, off: i32) -> u32 {
	branch(rs1, rs2, off, 0b000)
}
#[cfg(test)]
const fn fsd(rs2: u32, rs1: u32, off: i32) -> u32 {
	let o = off as u32;
	((o >> 5 & 0x7f) << 25) | (rs2 << 20) | (rs1 << 15) | (0b011 << 12) | ((o & 0x1f) << 7) | 0x27
}
// fmv.d.x rd, rs1 - an integer register's 64 bits into a double register, unchanged.
#[cfg(test)]
const fn fmv_d_x(rd: u32, rs1: u32) -> u32 {
	(0b111_1001 << 25) | (rs1 << 15) | (rd << 7) | 0x53
}
// frcsr rd - csrrs rd, fcsr, zero.
#[cfg(test)]
const fn frcsr(rd: u32) -> u32 {
	(0x003 << 20) | (0b010 << 12) | (rd << 7) | 0x73
}
#[cfg(test)]
const ECALL: u32 = 0x0000_0073;
#[cfg(test)]
const J_SELF: u32 = 0x0000_006f; // jal x0, 0 -> spin in place

#[cfg(test)]
use crate::syscall::{SYS_CHANNEL_SEND, SYS_DEBUG_WRITE, SYS_USER_EXIT, SYS_YIELD};

// Basic ring-3 probe: SYS_CHANNEL_SEND(a0 = handle, "OK", 2, 0), SYS_DEBUG_WRITE('U'),
// SYS_USER_EXIT. a0 arrives as the bootstrap Channel handle.
#[cfg(test)]
static PROGRAM_BASIC: [u32; 19] = [
	mv(S1, A0),        // s1 = handle
	addi(SP, SP, -16), // scratch for "OK"
	li(T0, 0x4f),      // 'O'
	sb(T0, SP, 0),
	li(T0, 0x4b), // 'K'
	sb(T0, SP, 1),
	mv(A0, S1), // a0 = handle
	mv(A1, SP), // a1 = ptr
	li(A2, 2),  // len 2
	li(A3, 0),  // xfer 0
	li(A7, SYS_CHANNEL_SEND as i32),
	ECALL,
	li(A0, 0x55), // 'U'
	li(A1, 0),    // len 0 (single-byte debug write)
	li(A7, SYS_DEBUG_WRITE as i32),
	ECALL,
	li(A7, SYS_USER_EXIT as i32),
	ECALL,
	J_SELF,
];

// Cooperative-yield probe: save the handle, SYS_YIELD x3 (so two instances on one core
// interleave), then send "OK" and exit.
#[cfg(test)]
static PROGRAM_YIELD: [u32; 22] = [
	mv(S1, A0),
	li(A7, SYS_YIELD as i32),
	ECALL,
	li(A7, SYS_YIELD as i32),
	ECALL,
	li(A7, SYS_YIELD as i32),
	ECALL,
	addi(SP, SP, -16),
	li(T0, 0x4f),
	sb(T0, SP, 0),
	li(T0, 0x4b),
	sb(T0, SP, 1),
	mv(A0, S1),
	mv(A1, SP),
	li(A2, 2),
	li(A3, 0),
	li(A7, SYS_CHANNEL_SEND as i32),
	ECALL,
	li(A7, SYS_USER_EXIT as i32),
	ECALL,
	J_SELF,
	J_SELF,
];

// Fault probe: store to FAULT_PROBE_ADDR (unmapped) to raise a store page fault from
// U-mode. FAULT_PROBE_ADDR = 0x0dead000, so `lui` alone materializes it (low 12 = 0).
#[cfg(test)]
static PROGRAM_FAULT: [u32; 3] = [
	lui(A0, 0x0dead), // a0 = 0x0dead000
	sd(A0, A0, 0),    // [a0] = a0 -> store page fault
	J_SELF,
];

// No-execute probe: jump into the writable, no-execute stack page. The instruction
// fetch there faults (W^X) before a byte executes.
#[cfg(test)]
static PROGRAM_NX: [u32; 3] = [
	addi(A0, SP, -64), // a0 = sp - 64 (inside the stack page)
	jr(A0),            // fetch from a NO_EXECUTE page -> instruction page fault
	J_SELF,
];

// Breakpoint probes, 32-bit and 16-bit (KERN-ARCH-003).
//
// Trap entry clears `sstatus.SUM`, and the breakpoint handler used to read the instruction at
// `sepc` to work out its length BEFORE asking which privilege level raised it - a supervisor read
// of a U-mapped page, which faults, nested, with no fixup, onto the fatal path. Both encodings are
// probed because the length calculation was the whole reason for that read: `ebreak` is four bytes
// and `c.ebreak` is two, and the audit asks for each.
//
// `C_EBREAK_PAIR` packs the two-byte `c.ebreak` (0x9002) with a following `c.j 0` (0xa001) so the
// word is a legal pair either way - the process is expected to end on the first halfword.
#[cfg(test)]
const EBREAK: u32 = 0x0010_0073;
#[cfg(test)]
const C_EBREAK_PAIR: u32 = 0xa001_9002;

#[cfg(test)]
static PROGRAM_EBREAK: [u32; 2] = [EBREAK, J_SELF];
#[cfg(test)]
static PROGRAM_C_EBREAK: [u32; 2] = [C_EBREAK_PAIR, J_SELF];

// An instruction the hart will not execute at all, for the illegal-instruction cause.
#[cfg(test)]
static PROGRAM_ILLEGAL: [u32; 2] = [0x0000_0000, J_SELF];

// Stack-growth probe: a0 = page count. Store one qword per page walking DOWN from the
// entry stack pointer, then exit cleanly (or fault at the Domain's stack floor). RV64
// addi cannot encode -4096, so each step subtracts 2048 twice.
#[cfg(test)]
static PROGRAM_STACK_PROBE: [u32; 8] = [
	mv(A1, SP),          // a1 = sp
	addi(A1, A1, -2048), // a1 -= 4096 (two steps)
	addi(A1, A1, -2048),
	sd(A1, A1, 0),      // touch the page
	addi(A0, A0, -1),   // count--
	bne(A0, ZERO, -16), // loop back 4 insns while a0 != 0
	li(A7, SYS_USER_EXIT as i32),
	ECALL,
];

// CPU-bound spinner: a0 = shared data page. [a0] is a stop flag another thread raises
// through the frame's kernel mapping, [a0 + 8] a counter this loop bumps so an observer
// sees it running. It makes no syscall until the flag is set.
#[cfg(test)]
static PROGRAM_SPIN: [u32; 7] = [
	ld(A1, A0, 8),      // a1 = [a0 + 8]
	addi(A1, A1, 1),    // a1 += 1
	sd(A1, A0, 8),      // [a0 + 8] = a1
	ld(A2, A0, 0),      // a2 = [a0] (stop flag)
	beq(A2, ZERO, -16), // loop back 4 insns while the flag is 0
	li(A7, SYS_USER_EXIT as i32),
	ECALL,
];

// Register-scrub probe: a0 = a shared data page. Stores every register the program started with, before it uses any
// of them - x1..x31 at [a0 + 8n] (a0 itself among them), f0..f31 at [a0 + 256 + 8n], fcsr at [a0] - then writes
// garbage into fs0..fs11, which an ordinary program is entitled to do and the kernel's callee-saved FP registers are,
// and exits. The kernel reads the page back: sp and a0 must be what it handed over, and every other word zero.
#[cfg(test)]
const fn register_scrub_program() -> [u32; 81] {
	let mut out = [J_SELF; 81];
	let mut at = 0usize;
	let mut n = 1u32;
	while n <= 31 {
		out[at] = sd(n, A0, 8 * n as i32);
		at += 1;
		n += 1;
	}
	let mut f = 0u32;
	while f < 32 {
		out[at] = fsd(f, A0, 256 + 8 * f as i32);
		at += 1;
		f += 1;
	}
	out[at] = frcsr(T0);
	at += 1;
	out[at] = sd(T0, A0, 0);
	at += 1;
	out[at] = li(T0, 0x0bad);
	at += 1;
	// fs0 and fs1 are f8 and f9, fs2..fs11 are f18..f27.
	let mut f = 8u32;
	while f <= 27 {
		if f <= 9 || f >= 18 {
			out[at] = fmv_d_x(f, T0);
			at += 1;
		}
		f += 1;
	}
	out[at] = li(A7, SYS_USER_EXIT as i32);
	at += 1;
	out[at] = ECALL;
	out
}
#[cfg(test)]
static PROGRAM_REGISTER_SCRUB: [u32; 81] = register_scrub_program();
