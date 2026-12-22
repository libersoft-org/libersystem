// Shared ring-3 userspace runtime: the entry stub, the syscall wrapper, the panic
// handler, and the small helpers the userspace programs need (the PKGARCH1 volume
// parser and the vol:// path parser). Every userspace program links this crate,
// so the boilerplate and the ABI surface live in exactly one place.
//
// Entry contract: the crate provides `_start` (the ELF entry the kernel jumps to
// in ring 3, with the bootstrap channel handle in rdi). It aligns the stack and
// calls `__user_main`, which each program must define:
//
//     #[no_mangle]
//     pub extern "C" fn __user_main(bootstrap: u64) -> ! { ... }

#![no_std]
#![cfg_attr(feature = "shared-image", no_builtins)]

extern crate alloc;

use core::arch::asm;
#[cfg(not(feature = "host-tests"))]
use core::arch::global_asm;
#[cfg(not(feature = "host-tests"))]
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

// Syscall numbers, error codes, and capability rights bits all come from the
// shared abi crate (the single source of truth), re-exported so the programs that
// link this runtime keep referring to them directly.
pub use abi::*;

// The global allocator: a lazily-mapped per-process heap that enables `alloc`
// (Box, Vec, String) for programs that need it. Registers itself as the
// #[global_allocator]; dormant until the first allocation.
// THE HEAP IS NOT REGISTERED UNDER THE HOST-TEST SEAM, so nothing in it has a caller there. The
// module carried the lint switched off for that; the condition itself says it.
#[cfg(not(feature = "host-tests"))]
mod heap;

/// Process-wide allocation attempts, including reallocations (which use this allocator's default
/// allocate/copy/free path). Reading the counter allocates nothing and includes worker threads.
#[cfg(not(feature = "host-tests"))]
pub fn heap_allocation_count() -> u64 {
	heap::allocation_count()
}

/// Live and peak bytes handed out by the process heap, including allocator alignment. Mapped
/// surface images and thread stacks are separate kernel resources, outside this heap measure.
#[cfg(not(feature = "host-tests"))]
pub fn heap_allocation_bytes() -> (u64, u64) {
	heap::allocation_bytes()
}
// The byte-stream contract shared by stdio, pipeline edges and storage adapters.
pub mod stream;
// Worker threads: a bounded pool that lives as long as the process. NOT UNDER THE HOST-TEST SEAM,
// where there is no kernel to make a thread and no entry stub to start one at.
#[cfg(not(feature = "host-tests"))]
pub mod pool;

// ELF entry: the kernel drops us into ring 3 / EL0 here with the bootstrap channel
// handle in the first argument register. Align the stack to the ABI boundary, then
// call the runtime entry (keeping the bootstrap handle in that register).
#[cfg(all(target_arch = "x86_64", not(any(feature = "shared-image", feature = "host-tests"))))]
global_asm!(".text", ".global _start", "_start:", "and rsp, -16", "call __rt_start", "ud2");

// aarch64: the kernel enters EL0 with the bootstrap handle in x0. SP is already
// 16-aligned; clear the frame pointer and call the runtime entry.
#[cfg(all(target_arch = "aarch64", not(any(feature = "shared-image", feature = "host-tests"))))]
global_asm!(".text", ".global _start", "_start:", "mov x29, xzr", "bl __rt_start", "brk #0");

// riscv64: the kernel enters U-mode with the bootstrap handle in a0 and sp at the
// user stack top. Align sp to the 16-byte ABI boundary, clear the frame pointer (s0),
// and call the runtime entry (a0 preserved).
#[cfg(all(target_arch = "riscv64", not(any(feature = "shared-image", feature = "host-tests"))))]
global_asm!(".text", ".global _start", "_start:", "andi sp, sp, -16", "mv s0, zero", "call __rt_start", "ebreak");

// The runtime entry the assembly stub calls: verify the kernel's ABI matches the one
// this binary was built against, then hand control to the program's `__user_main` with
// the bootstrap handle still in rdi.
//
// The ABI handshake: a binary built against a different kernel ABI - a renumbered
// syscall, a grown struct - is refused here, before it issues a single call against a
// mismatched table, instead of running on and misbehaving. New syscalls only ever append
// and old ones never renumber, so SYS_ABI_CHECK and this comparison stay valid across
// revisions; a match is silent, a mismatch prints a clear line and exits.
#[unsafe(no_mangle)]
#[cfg(not(any(feature = "shared-image", feature = "host-tests")))]
pub extern "C" fn __rt_start(bootstrap: u64) -> ! {
	liber_rt_start(bootstrap, __user_main)
}

#[unsafe(no_mangle)]
pub extern "C" fn liber_rt_start(bootstrap: u64, main: unsafe extern "C" fn(u64) -> !) -> ! {
	unsafe {
		if sys_is_err(syscall(SYS_ABI_CHECK, ABI_VERSION as u64, 0, 0, 0)) {
			print(b"rt: refusing to run - built against a different kernel ABI revision\n");
			exit();
		}
		run_initialisers();
		main(bootstrap)
	}
}

// THE LIFECYCLE ARRAYS, RUN. An image may carry a table of functions to call once before anything
// else runs and once after everything else has, and until this existed nothing in this system ran
// them: the ABI check passed and the entry point was called directly, so a constructor in a loaded
// module was an initialisation that silently did not happen.
//
// THE ORDER IS THE LOAD ORDER AND THAT IS THE PROVIDER ORDER. The loader is given its modules in
// dependency order and maps the main image last, so walking the table forwards runs a provider's
// constructor before its consumer's - which is the only order in which a constructor can rely on
// what it was built against. Destructors walk it backwards, for the same reason read the other way.
//
// THE TABLE IS READ ENTRY BY ENTRY rather than into a buffer this runtime sizes, because the number
// of images is a property of the process and not of this code. The bound below is the loader's own
// module limit; a table longer than that is a kernel that changed without this, and stopping is the
// honest answer to it.
const MAX_LIFECYCLE_IMAGES: u64 = 64;

// SAFETY: every address in the table was written by the kernel out of an image it had already
// mapped, biased by the bias it mapped it at. What this cannot check is that the image's own array
// points at functions - that is the image's ABI contract, the same one a direct call to its entry
// point relies on.
unsafe fn run_lifecycle(entries: impl Iterator<Item = abi::ModuleLifecycle>, initialising: bool) {
	for entry in entries {
		let (address, count) = if initialising { (entry.init_array, entry.init_count) } else { (entry.fini_array, entry.fini_count) };
		if address == 0 || count == 0 {
			continue;
		}
		// DESTRUCTORS RUN IN REVERSE WITHIN AN IMAGE TOO. Construction order inside one array is
		// first to last; unwinding it is last to first, and doing one and not the other would
		// destroy in an order nothing constructed in.
		for slot in 0..count {
			let slot = if initialising { slot } else { count - 1 - slot };
			let pointer = unsafe { core::ptr::read((address + slot * core::mem::size_of::<u64>() as u64) as *const u64) };
			if pointer == 0 {
				continue;
			}
			let function: extern "C" fn() = unsafe { core::mem::transmute::<u64, extern "C" fn()>(pointer) };
			function();
		}
	}
}

fn lifecycle_entries() -> ([abi::ModuleLifecycle; MAX_LIFECYCLE_IMAGES as usize], usize) {
	let mut table = [abi::ModuleLifecycle { init_array: 0, init_count: 0, fini_array: 0, fini_count: 0, is_main_image: 0 }; MAX_LIFECYCLE_IMAGES as usize];
	let mut held = 0usize;
	for index in 0..MAX_LIFECYCLE_IMAGES {
		let mut entry = abi::ModuleLifecycle { init_array: 0, init_count: 0, fini_array: 0, fini_count: 0, is_main_image: 0 };
		let result = unsafe { syscall(SYS_PROCESS_LIFECYCLE, index, &raw mut entry as u64, core::mem::size_of::<abi::ModuleLifecycle>() as u64, 0) };
		if sys_is_err(result) {
			break;
		}
		table[held] = entry;
		held += 1;
	}
	(table, held)
}

fn run_initialisers() {
	let (table, held) = lifecycle_entries();
	unsafe { run_lifecycle(table[..held].iter().copied(), true) };
}

// Run every destructor, once, in reverse of the order the constructors ran in.
//
// ONCE IS ENFORCED HERE AND NOT ASSUMED. `exit_with` is reachable from anywhere, including from
// inside a destructor, and running the table twice would destroy what was already destroyed.
static mut FINALISED: bool = false;

fn run_finalisers() {
	// SAFETY: only one thread ever gets here. A process's only other threads are `pool`'s workers,
	// and a worker that calls `exit` kills the process in `pool::leaving` before reaching this - so
	// there is no second reader of this flag to race with.
	unsafe {
		if FINALISED {
			return;
		}
		FINALISED = true;
	}
	let (table, held) = lifecycle_entries();
	unsafe { run_lifecycle(table[..held].iter().rev().copied(), false) };
}

#[cfg(not(any(feature = "shared-image", feature = "host-tests")))]
unsafe extern "C" {
	// Each program defines this (a `#[no_mangle] pub extern "C" fn __user_main`); the
	// runtime's `__rt_start` calls it once the ABI handshake passes.
	fn __user_main(bootstrap: u64) -> !;
}

// The allocation-error handler for the ordinary build, matching the one the shared-image build
// already had: an infallible allocation that cannot be satisfied says so and exits, rather than
// dying without a word. Fallible allocations never reach here - they get their null back and
// answer for themselves.
#[cfg(not(any(feature = "shared-image", feature = "host-tests")))]
#[unsafe(no_mangle)]
pub extern "C" fn __rust_alloc_error_handler(_size: usize, _align: usize) -> ! {
	alloc_failure()
}

// ABSENT UNDER `host-tests`: the std the test harness links has its own, and two is E0152.
#[cfg(not(feature = "host-tests"))]
#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
	// WITH WORKERS IN THE PROCESS A PANIC KILLS IT, whichever thread panicked: see `pool`. Without
	// them this is what it always was.
	pool::crashed();
	unsafe {
		syscall(SYS_USER_EXIT, 0, 0, 0, 0);
	}
	loop {}
}

#[cfg(feature = "shared-image")]
#[unsafe(no_mangle)]
pub static __rust_no_alloc_shim_is_unstable_v2: u8 = 0;

#[cfg(feature = "shared-image")]
#[unsafe(no_mangle)]
pub extern "C" fn __rust_alloc_error_handler(_size: usize, _align: usize) -> ! {
	alloc_failure()
}

// Reached only through the allocator hooks, and both of them are compiled out under the host-test
// seam - so this is not reached there either. SAID IN A CFG RATHER THAN SUPPRESSED: the same
// condition the two hooks above already carry, written once more where the body is.
#[cfg(not(feature = "host-tests"))]
fn alloc_failure() -> ! {
	let pointer = ALLOC_ERROR_MESSAGE.load(Ordering::Relaxed);
	let length = ALLOC_ERROR_MESSAGE_LEN.load(Ordering::Relaxed);
	if !pointer.is_null() && length != 0 {
		unsafe { print(core::slice::from_raw_parts(pointer, length)) };
	}
	exit()
}

#[cfg(feature = "shared-image")]
#[unsafe(export_name = "_RNvCshfEkAwg4zv6_7___rustc35___rust_no_alloc_shim_is_unstable_v2")]
pub extern "C" fn rust_no_alloc_shim_alias() {}

#[cfg(feature = "shared-image")]
#[unsafe(export_name = "_RNvCshfEkAwg4zv6_7___rustc26___rust_alloc_error_handler")]
pub extern "C" fn rust_alloc_error_handler_alias(size: usize, align: usize) -> ! {
	__rust_alloc_error_handler(size, align)
}

// # Safety
// The C library contract this stands in for: the pointers must be valid for `len` bytes and the
// destination writable. The compiler emits calls to these for slice and struct moves, so the
// obligation is discharged wherever it generated the call.
#[cfg(feature = "shared-image")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn liber_memcpy_impl(destination: *mut u8, source: *const u8, len: usize) -> *mut u8 {
	unsafe {
		for index in 0..len {
			destination.add(index).write(source.add(index).read());
		}
	}
	destination
}

// # Safety
// `destination` and `source` must each be valid for `len` bytes, and `destination` writable. The
// spans may overlap: this copies in whichever direction keeps the source readable, which is what
// makes it usable for `memmove` as well as `memcpy`.
#[cfg(feature = "shared-image")]
unsafe fn move_bytes(destination: *mut u8, source: *const u8, len: usize) {
	let destination_address = destination as usize;
	let source_address = source as usize;
	if destination_address <= source_address || destination_address - source_address >= len {
		for index in 0..len {
			unsafe { destination.add(index).write_volatile(source.add(index).read_volatile()) };
		}
	} else {
		for index in (0..len).rev() {
			unsafe { destination.add(index).write_volatile(source.add(index).read_volatile()) };
		}
	}
}

// # Safety
// The C library contract this stands in for: the pointers must be valid for `len` bytes and the
// destination writable. The compiler emits calls to these for slice and struct moves, so the
// obligation is discharged wherever it generated the call.
#[cfg(feature = "shared-image")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn liber_memmove_impl(destination: *mut u8, source: *const u8, len: usize) -> *mut u8 {
	unsafe { move_bytes(destination, source, len) };
	destination
}

// # Safety
// The C library contract this stands in for: the pointers must be valid for `len` bytes and the
// destination writable. The compiler emits calls to these for slice and struct moves, so the
// obligation is discharged wherever it generated the call.
#[cfg(feature = "shared-image")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn liber_memset_impl(destination: *mut u8, value: i32, len: usize) -> *mut u8 {
	unsafe {
		for index in 0..len {
			destination.add(index).write(value as u8);
		}
	}
	destination
}

// # Safety
// The C library contract this stands in for: the pointers must be valid for `len` bytes and the
// destination writable. The compiler emits calls to these for slice and struct moves, so the
// obligation is discharged wherever it generated the call.
#[cfg(feature = "shared-image")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn liber_memcmp_impl(left: *const u8, right: *const u8, len: usize) -> i32 {
	unsafe {
		for index in 0..len {
			let left = left.add(index).read();
			let right = right.add(index).read();
			if left != right {
				return left as i32 - right as i32;
			}
		}
	}
	0
}

#[cfg(all(feature = "shared-image", target_arch = "x86_64"))]
global_asm!(".global memcpy", ".type memcpy,@function", "memcpy:", "jmp liber_memcpy_impl", ".global memmove", ".type memmove,@function", "memmove:", "jmp liber_memmove_impl", ".global memset", ".type memset,@function", "memset:", "jmp liber_memset_impl", ".global memcmp", ".type memcmp,@function", "memcmp:", "jmp liber_memcmp_impl",);

#[cfg(all(feature = "shared-image", target_arch = "aarch64"))]
global_asm!(".global memcpy", ".type memcpy,%function", "memcpy:", "b liber_memcpy_impl", ".global memmove", ".type memmove,%function", "memmove:", "b liber_memmove_impl", ".global memset", ".type memset,%function", "memset:", "b liber_memset_impl", ".global memcmp", ".type memcmp,%function", "memcmp:", "b liber_memcmp_impl",);

#[cfg(all(feature = "shared-image", target_arch = "riscv64"))]
global_asm!(".global memcpy", ".type memcpy,@function", "memcpy:", "tail liber_memcpy_impl", ".global memmove", ".type memmove,@function", "memmove:", "tail liber_memmove_impl", ".global memset", ".type memset,@function", "memset:", "tail liber_memset_impl", ".global memcmp", ".type memcmp,@function", "memcmp:", "tail liber_memcmp_impl",);

// Issue a syscall: number in rax, up to four args in rdi/rsi/rdx/r10. The
// `syscall` instruction clobbers rcx and r11; the kernel also uses r8/r9. The
// result comes back in rax (a success value or a small negative error code).
//
// # Safety
// Every argument the kernel reads as a POINTER must be valid for the length passed beside it, for
// the whole call, and writable where the kernel writes. Which arguments those are is per syscall
// number, so this raw form has no contract of its own beyond "the caller knows the number". The
// typed wrappers below are where that contract is discharged, and they are safe because of it.
#[cfg(all(target_arch = "x86_64", not(feature = "host-tests")))]
pub unsafe fn syscall(number: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
	unsafe {
		let result: u64;
		asm!(
			"syscall",
			inlateout("rax") number => result,
			in("rdi") a0,
			in("rsi") a1,
			in("rdx") a2,
			in("r10") a3,
			lateout("rcx") _,
			lateout("r11") _,
			lateout("r8") _,
			lateout("r9") _,
		);
		result
	}
}

// aarch64: number in x8, up to four args in x0..x3, result back in x0 (the SVC
// trap path). SVC preserves the general registers, so nothing else is clobbered.
//
// # Safety
// Every argument the kernel reads as a POINTER must be valid for the length passed beside it, for
// the whole call, and writable where the kernel writes. Which arguments those are is per syscall
// number, so this raw form has no contract of its own beyond "the caller knows the number". The
// typed wrappers below are where that contract is discharged, and they are safe because of it.
#[cfg(all(target_arch = "aarch64", not(feature = "host-tests")))]
pub unsafe fn syscall(number: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
	unsafe {
		let result: u64;
		asm!(
			"svc #0",
			in("x8") number,
			inlateout("x0") a0 => result,
			in("x1") a1,
			in("x2") a2,
			in("x3") a3,
			options(nostack),
		);
		result
	}
}

// riscv64: number in a7, up to four args in a0..a3, result back in a0 (the ecall
// trap path). ecall preserves the general registers, so nothing else is clobbered.
//
// # Safety
// Every argument the kernel reads as a POINTER must be valid for the length passed beside it, for
// the whole call, and writable where the kernel writes. Which arguments those are is per syscall
// number, so this raw form has no contract of its own beyond "the caller knows the number". The
// typed wrappers below are where that contract is discharged, and they are safe because of it.
#[cfg(all(target_arch = "riscv64", not(feature = "host-tests")))]
pub unsafe fn syscall(number: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
	unsafe {
		let result: u64;
		asm!(
			"ecall",
			in("a7") number,
			inlateout("a0") a0 => result,
			in("a1") a1,
			in("a2") a2,
			in("a3") a3,
			options(nostack),
		);
		result
	}
}

// Terminate this process. Never returns.
pub fn exit() -> ! {
	exit_with(0)
}

// End this process reporting `status` to whoever waits on it. `exit()` is this with 0, which is
// why it keeps its signature: success is the overwhelming majority of the 311 call sites in the
// tree, and making every one of them write `exit(0)` would add no information to any of them.
//
// The status is latched on the Process and read back through `process_stats`, so a launcher can
// tell a program that ran and refused from one that worked - which nothing could do before,
// because the syscall took no argument and closure was the only signal.
pub fn exit_with(status: u64) -> ! {
	// A NORMAL EXIT RUNS THE DESTRUCTORS AND A CRASH DOES NOT, which is the whole of what a lifecycle
	// contract says. Everything that reaches here asked to end; a process that faults or is killed
	// never returns to this code, so the difference between the two paths is observable rather than
	// documented.
	//
	// EVERY WORKER ENDS WITH THIS STATUS FIRST, or its thread would keep the process alive after this
	// one ended - see `pool`.
	#[cfg(not(feature = "host-tests"))]
	pool::leaving(status);
	run_finalisers();
	unsafe {
		syscall(SYS_USER_EXIT, status, 0, 0, 0);
	}
	loop {}
}

// Yield the CPU to another runnable thread (used to spin on a would-block call
// without busy-waiting against the kernel).
// NO KERNEL ON THE HOST: under the host-test seam every syscall answers `ERR_UNSUPPORTED`, so a
// wrapper reached from a pure-layer test fails the way a missing facility fails instead of
// executing the host kernel's syscall of the same number with this system's arguments.
//
// # Safety
// Every argument the kernel reads as a POINTER must be valid for the length passed beside it, for
// the whole call, and writable where the kernel writes. Which arguments those are is per syscall
// number, so this raw form has no contract of its own beyond "the caller knows the number". The
// typed wrappers below are where that contract is discharged, and they are safe because of it.
#[cfg(feature = "host-tests")]
pub unsafe fn syscall(_number: u64, _a0: u64, _a1: u64, _a2: u64, _a3: u64) -> u64 {
	ERR_UNSUPPORTED as u64
}

pub fn yield_now() {
	unsafe {
		syscall(SYS_YIELD, 0, 0, 0, 0);
	}
}

// Write `bytes` to the debug console. The only output path a ring-3 program has when no
// stdout console channel is set (the real console service routes through that channel).
#[unsafe(no_mangle)]
pub fn print(bytes: &[u8]) {
	unsafe {
		// If a stdout console channel is set, the program's terminal output goes there
		// (to the userspace ConsoleService, which renders it and mirrors it to serial)
		// a stream chunk at a time (`send_chunks`); otherwise - and for whatever the
		// channel refused - it falls back to the kernel debug port in bulk - one
		// syscall per chunk, not one per byte (the per-byte path stalled the console
		// service's serial mirror, and the gpu present queued behind it, for ~500 ms).
		let out: u64 = STDOUT.load(Ordering::Relaxed);
		let mut bytes: &[u8] = bytes;
		if out != 0 {
			let sent: usize = send_chunks(out, bytes);
			if sent == bytes.len() {
				return;
			}
			bytes = &bytes[sent..];
		}
		for chunk in bytes.chunks(DEBUG_WRITE_CHUNK) {
			// The kernel reports how much its transmit ring accepted; once a chunk does
			// not fit whole, sending more would only punch out-of-order holes, so the
			// remainder is dropped (print is fire-and-forget; a caller that must not
			// lose bytes paces itself with debug_write).
			let accepted: i64 = syscall(SYS_DEBUG_WRITE, chunk.as_ptr() as u64, chunk.len() as u64, 0, 0) as i64;
			if accepted < chunk.len() as i64 {
				return;
			}
		}
	}
}

// `print` for a program that has to KNOW whether anybody took the bytes.
//
// `print` is fire-and-forget by design: when the stdout channel refuses, it falls back to the
// debug port so a diagnostic still reaches a human. That is right for a terminal launch and wrong
// for a PIPELINE STAGE, where a refused send means the consumer exited and the honest response is
// to stop producing - not to redirect the rest of a large stream at the serial console, which
// takes as long as the whole job and produces nothing anybody asked for.
//
// So this is the same write with the fallback removed and the answer returned: `false` means the
// far end is gone. A program with no stdout channel at all still gets the debug port, because
// there "nobody is reading" is not something that happened, it is how the program was launched.
#[unsafe(no_mangle)]
pub fn write_stdout(bytes: &[u8]) -> bool {
	let out: u64 = STDOUT.load(Ordering::Relaxed);
	if out == 0 {
		print(bytes);
		return true;
	}
	send_chunks(out, bytes) == bytes.len()
}

// ONE WRITE ON A STDOUT CHANNEL, A CHUNK AT A TIME - at most `stream::MAX_CHUNK` bytes a message, the byte-stream
// contract every reader sizes its buffer to. This was one message of the whole write, and a reader's receive cuts a
// message to the buffer it is given: `cat` of a 30 KiB file at the serial shell showed its first 4096 bytes and said
// nothing, and so did `head -n 120 file | tail`. Answers how many bytes went out - all of them, or every byte before
// the chunk the far end refused.
fn send_chunks(out: u64, bytes: &[u8]) -> usize {
	let mut sent: usize = 0;
	for chunk in bytes.chunks(stream::MAX_CHUNK) {
		if !send_blocking(out, chunk, 0) {
			break;
		}
		sent += chunk.len();
	}
	sent
}

// Write bytes to the kernel debug/serial port, returning how many the kernel's
// transmit ring accepted (one syscall, no chunk loop). A caller draining a backlog -
// the console's serial mirror - consumes exactly that many and retries the rest on a
// later wake, so a burst is paced instead of truncated.
pub fn debug_write(bytes: &[u8]) -> usize {
	unsafe {
		let n = bytes.len().min(DEBUG_WRITE_CHUNK);
		let accepted: i64 = syscall(SYS_DEBUG_WRITE, bytes.as_ptr() as u64, n as u64, 0, 0) as i64;
		if accepted < 0 { 0 } else { accepted as usize }
	}
}

// Largest slice handed to one bulk SYS_DEBUG_WRITE, matching the kernel's cap (the
// serial TX ring size). Longer output is chunked across several syscalls.
const DEBUG_WRITE_CHUNK: usize = 16384;

// The console channel a program's `print` output is routed to (the ConsoleService
// end), or 0 for the kernel debug port. Set by `set_stdout`; inherited by spawned
// programs through their bootstrap.
static STDOUT: AtomicU64 = AtomicU64::new(0);

// Route this program's `print` output to a console channel (a ConsoleService client),
// instead of the kernel debug port. 0 restores the debug-port fallback.
pub fn set_stdout(channel: u64) {
	STDOUT.store(channel, Ordering::Relaxed);
}

// This program's current stdout console channel (0 = the kernel debug port). A
// launcher duplicates it to hand its children the same console.
pub fn stdout() -> u64 {
	STDOUT.load(Ordering::Relaxed)
}

static ALLOC_ERROR_MESSAGE: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static ALLOC_ERROR_MESSAGE_LEN: AtomicUsize = AtomicUsize::new(0);

pub fn set_alloc_error_message(message: &'static [u8]) {
	ALLOC_ERROR_MESSAGE.store(message.as_ptr().cast_mut(), Ordering::Relaxed);
	ALLOC_ERROR_MESSAGE_LEN.store(message.len(), Ordering::Relaxed);
}

// The console channel a program reads its input (stdin) from, or 0 for none. A
// controlling terminal is full-duplex - the same channel carries the program's output
// and its keyboard input - so a foreground launch hands the child one SEND|RECV dup of
// the console and `inherit_stdout` points both stdout and stdin at it. A background or
// non-interactive launch grants only SEND, so its stdin stays 0 (no input). Set by
// `set_stdin`; inherited through the bootstrap alongside stdout.
static STDIN: AtomicU64 = AtomicU64::new(0);

// Route this program's input reads (`read_line`) to a console channel (its controlling
// terminal). 0 restores no-input (reads return end-of-input at once).
pub fn set_stdin(channel: u64) {
	STDIN.store(channel, Ordering::Relaxed);
}

// This program's current stdin console channel (0 = no input).
pub fn stdin() -> u64 {
	STDIN.load(Ordering::Relaxed)
}

// The channel a program's error output goes to, or 0 for none. Separate from stdout so a caller
// can redirect one without the other; 0 means `eprint` falls back to stdout, which is what an
// ordinary terminal launch wants and what every launch did before this endpoint existed.
static STDERR: AtomicU64 = AtomicU64::new(0);

// Route this program's error output to a channel. 0 restores the fallback to stdout.
pub fn set_stderr(channel: u64) {
	STDERR.store(channel, Ordering::Relaxed);
}

// This program's current stderr channel (0 = share stdout).
pub fn stderr() -> u64 {
	STDERR.load(Ordering::Relaxed)
}

// Write to this program's error stream: its own channel when it was given one, and stdout when it
// was not. A diagnostic still reaches the terminal of a launch that separates neither, which is
// every launch today - so a tool can be written against the distinction before anything redirects.
pub fn eprint(bytes: &[u8]) {
	let error: u64 = STDERR.load(Ordering::Relaxed);
	if error != 0 && send_blocking(error, bytes, 0) {
		return;
	}
	print(bytes);
}

// Lightweight cross-process perf tracing for latency hunting, off by default. `perf_mark`
// emits a `\x1ePERF <label> <tsc>` line straight to the kernel debug serial (NOT the
// console channel), so a marker reaches the host trace tool (harness/perf-trace.py) without
// touching the framebuffer or the console render path. The TSC is read in ring 3 (rdtsc is
// unprivileged) and is a global cycle clock shared by every process and the kernel, so
// markers from the shell, the console service, and the gpu driver sit on one timeline; the
// kernel publishes the TSC frequency at boot (the `tsc_hz` marker) so the host converts
// cycles to time. Flip PERF to true and drop perf_mark calls around the path under study;
// false compiles every marker out.
pub const PERF: bool = false;

// Read the time-stamp counter for a perf marker (the same cycle clock the kernel times
// with). The lfence keeps the read from being reordered ahead of the work it brackets.
#[cfg(target_arch = "x86_64")]
#[inline]
pub fn perf_now() -> u64 {
	let lo: u32;
	let hi: u32;
	unsafe {
		asm!("lfence", "rdtsc", out("eax") lo, out("edx") hi, options(nostack, preserves_flags));
	}
	((hi as u64) << 32) | lo as u64
}

// aarch64: the virtual count register is the same monotonic cycle clock; the isb
// keeps the read from being reordered ahead of the bracketed work.
#[cfg(target_arch = "aarch64")]
#[inline]
pub fn perf_now() -> u64 {
	let cnt: u64;
	unsafe {
		asm!("isb", "mrs {}, cntvct_el0", out(reg) cnt, options(nostack, preserves_flags));
	}
	cnt
}

// riscv64: the cycle CSR is the monotonic per-hart cycle clock (U-mode reads it via
// rdcycle, which the kernel permits by setting SCOUNTEREN.CY). A fence keeps the read
// from being reordered ahead of the bracketed work.
#[cfg(target_arch = "riscv64")]
#[inline]
pub fn perf_now() -> u64 {
	let cnt: u64;
	unsafe {
		asm!("fence", "rdcycle {}", out(reg) cnt, options(nostack, preserves_flags));
	}
	cnt
}

// Emit one perf marker (`\x1ePERF <label> <tsc>\n`) to the kernel debug serial. The
// timestamp is taken first so the bulk-syscall emit never inflates it; keep markers
// coarse (not inside tight inner loops) to keep that emit cost off the path.
pub fn perf_mark(label: &[u8]) {
	if !PERF {
		return;
	}
	let tsc = perf_now();
	let mut line = [0u8; 96];
	let mut n = 0usize;
	line[n] = 0x1e; // ASCII record separator: flags a perf line for the host parser
	n += 1;
	for &b in b"PERF " {
		line[n] = b;
		n += 1;
	}
	for &b in label {
		if n >= line.len() - 24 {
			break;
		}
		line[n] = b;
		n += 1;
	}
	line[n] = b' ';
	n += 1;
	let mut digits = [0u8; 20];
	let mut d = 0usize;
	let mut v = tsc;
	if v == 0 {
		digits[d] = b'0';
		d += 1;
	}
	while v > 0 {
		digits[d] = b'0' + (v % 10) as u8;
		d += 1;
		v /= 10;
	}
	while d > 0 {
		d -= 1;
		line[n] = digits[d];
		n += 1;
	}
	line[n] = b'\n';
	n += 1;
	unsafe {
		syscall(SYS_DEBUG_WRITE, line.as_ptr() as u64, n as u64, 0, 0);
	}
}

// Like `perf_mark` but also records a decimal value (a spin/yield count, a byte size,
// ...): emits `\x1ePERF <label> <tsc> <val>\n`. The host parser shows the value next to
// the marker so a slow phase can be correlated with what it was doing (e.g. how many
// times a queue submit yielded while waiting for the device).
pub fn perf_mark_val(label: &[u8], val: u64) {
	if !PERF {
		return;
	}
	let tsc = perf_now();
	let mut line = [0u8; 128];
	let mut n = 0usize;
	line[n] = 0x1e;
	n += 1;
	for &b in b"PERF " {
		line[n] = b;
		n += 1;
	}
	for &b in label {
		if n >= line.len() - 48 {
			break;
		}
		line[n] = b;
		n += 1;
	}
	for v in [tsc, val] {
		line[n] = b' ';
		n += 1;
		let mut digits = [0u8; 20];
		let mut d = 0usize;
		let mut x = v;
		if x == 0 {
			digits[d] = b'0';
			d += 1;
		}
		while x > 0 {
			digits[d] = b'0' + (x % 10) as u8;
			d += 1;
			x /= 10;
		}
		while d > 0 {
			d -= 1;
			line[n] = digits[d];
			n += 1;
		}
	}
	line[n] = b'\n';
	n += 1;
	unsafe {
		syscall(SYS_DEBUG_WRITE, line.as_ptr() as u64, n as u64, 0, 0);
	}
}

// THE FRAME ACCOUNT'S SITES, which are NOT `perf_mark`. A marker is a serial write, which
// costs more than most of the terms a frame is made of; a site is one record appended to the
// kernel's buffer, and only on a `development-trace` boot with a measurement armed.
//
// THE RUNTIME REQUEST IS THE BOOT PROFILE AND THERE IS NO BUILD FLAG. Every process reads the boot
// profile once, on its first site, and caches the answer here: on every other boot a site is one
// test of this flag and nothing else, so the ordinary build carries the sites and does not pay for
// them. Under the profile a site is one `SYS_PERF_RECORD`, which the kernel drops unless a
// measurement is armed.
const SITES_UNKNOWN: u8 = 0;
const SITES_DORMANT: u8 = 1;
const SITES_LIVE: u8 = 2;
static SITES: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(SITES_UNKNOWN);

// The clock a site is stamped with: the one the kernel stamps its own switch and wake records with.
// That is `perf_now` on x86_64 and aarch64; on riscv64 `perf_now` reads the per-hart `rdcycle`, and
// the kernel's clock is the global `time` counter, so a site reads that instead.
#[cfg(not(target_arch = "riscv64"))]
#[inline]
pub fn perf_clock() -> u64 {
	perf_now()
}

#[cfg(target_arch = "riscv64")]
#[inline]
pub fn perf_clock() -> u64 {
	let time: u64;
	unsafe {
		asm!("fence", "rdtime {}", out(reg) time, options(nostack, preserves_flags));
	}
	time
}

// Whether this boot records sites at all - for a caller that would otherwise compute a site's value
// for nothing.
#[inline]
pub fn perf_sites_live() -> bool {
	match SITES.load(Ordering::Relaxed) {
		SITES_DORMANT => false,
		SITES_LIVE => true,
		_ => perf_sites_resolve(),
	}
}

#[cold]
fn perf_sites_resolve() -> bool {
	let mut name = [0u8; 32];
	let len = boot_profile(&mut name);
	let live = &name[..len] == b"development-trace";
	SITES.store(if live { SITES_LIVE } else { SITES_DORMANT }, Ordering::Relaxed);
	live
}

// One site: an eight-byte tag, this moment on the site clock, and one value. A site with several
// values records one site per value.
#[inline]
pub fn perf_site(site: &[u8; 8], value: u64) {
	if SITES.load(Ordering::Relaxed) == SITES_DORMANT {
		return;
	}
	perf_site_record(site, value);
}

#[inline(never)]
fn perf_site_record(site: &[u8; 8], value: u64) {
	let cycles = perf_clock();
	if !perf_sites_live() {
		return;
	}
	unsafe {
		syscall(SYS_PERF_RECORD, u64::from_le_bytes(*site), cycles, value, 0);
	}
}

// Arm, disarm or drain the kernel's record buffer (`PERF_CONTROL_*`). The drain writes every record
// to the debug serial and answers how many; every operation answers `ERR_UNSUPPORTED` on a boot that
// is not `development-trace`.
pub fn perf_control(op: u64) -> i64 {
	unsafe { syscall(SYS_PERF_CONTROL, op, 0, 0, 0) as i64 }
}

// Adopt a stdout console channel a launcher sent as the first bootstrap message
// ("STDOUT" + the channel handle), so a spawned program's `print` output is routed to
// the same console as its parent. The console is the program's controlling terminal, a
// full-duplex channel, so the same handle becomes its stdin too: a foreground launch
// grants it SEND|RECV and `read_line` then reads input from it; a background launch
// grants only SEND, so reads return end-of-input. A no-op if the first message is not a
// STDOUT one (the handle 0 then restores the debug-port fallback and leaves stdin empty).
#[unsafe(no_mangle)]
pub fn inherit_stdout(bootstrap: u64) {
	// Take the launch endpoints BY NAME: output, input and error stream, any of them absent.
	//
	// This was one message carrying ordered capabilities - 0 stdout, an optional 1 stdin -
	// and the ordering was deliberate: at the time a receiver could not tell an endpoint that
	// was never sent from the next handoff in the sequence, so peeking for a trailing one
	// swallowed the caller's next message and left the program blocked forever on a sequence
	// off by one. It broke `imgconv --help` before any sender for it even existed.
	//
	// The terminator answers that: a named run ends at READY, so absent is absent. Position
	// could not have carried the third endpoint anyway - `cmd 2> file &` has an output and an
	// error stream with no input between them.
	//
	// The name is unchanged so every program that calls this keeps working; only what arrives
	// on the channel changed.
	let mut endpoints: CapSet = recv_caps(bootstrap);
	let out: u64 = endpoints.take(CAP_STDOUT);
	if out == 0 {
		return;
	}
	set_stdout(out);
	// A controlling terminal is full-duplex, so a launch that sends no separate input reads
	// from the channel it writes to; a pipeline stage is handed a different one. A background
	// launch gets a send-only dup, where the read simply fails - which is the end-of-input it
	// should see.
	let input: u64 = endpoints.take(CAP_STDIN);
	set_stdin(if input != 0 { input } else { out });
	// Absent leaves 0, and `eprint` then writes to stdout - today's behaviour for every
	// launch, kept until something actually redirects one and not the other.
	set_stderr(endpoints.take(CAP_STDERR));
	// The terminal's CONTROL channel, when the launcher gave one. This is what makes a mode
	// change a REQUEST rather than a byte in the output: `cat` writes data on stdout and has no
	// way to reach this, whatever its file contains.
	TTY_CONTROL.store(endpoints.take(CAP_CONTROL), Ordering::Relaxed);
}

// The controlling terminal's control channel, if this program was given one.
static TTY_CONTROL: AtomicU64 = AtomicU64::new(0);

// Ask the controlling terminal to change its line discipline: `raw` turns off line editing,
// `echo` turns off echoing of what is typed. False when this program has no control channel -
// which is the answer for anything that was not launched as an interactive foreground job.
//
// THIS EXISTS BECAUSE AN ESCAPE SEQUENCE WAS DOING IT. `ESC[?9001h` and `ESC[?9002l` in the OUTPUT
// stream set the tty's raw and echo modes, so `cat` on a file containing those bytes reconfigured
// the terminal: a program's data and a program's request were the same thing, and no filter on a
// byte stream can separate them. A capability can: this channel is handed to the foreground job by
// the shell, and a program that does not have it cannot ask.
// Ask the controlling terminal how big it is: `(rows, cols)`, or None when this program has no
// control channel or the terminal does not answer.
//
// THROUGH THE SAME CAPABILITY AS THE MODE CHANGE, and for the same reason. The size is not
// something a program can read off its output stream; the conventional way - print a cursor-position
// query and parse what comes back on stdin - makes a program's request indistinguishable from its
// data and needs the answer to arrive interleaved with whatever the user is typing. The control
// channel is a capability the shell hands to an interactive foreground job, and a program without
// one simply cannot ask.
//
// A tool that gets None has to choose a size rather than fail: a pager on a terminal that will not
// say is still a pager, and refusing to run would be a worse answer than a conservative guess.
pub fn tty_winsize() -> Option<(u16, u16)> {
	let control: u64 = TTY_CONTROL.load(Ordering::Relaxed);
	if control == 0 {
		return None;
	}
	if !send_blocking(control, b"GET_WINSIZE", 0) {
		return None;
	}
	let mut buf: [u8; 32] = [0u8; 32];
	// BOUNDED, unlike the shell's own version of this loop: an interactive tool asking for its
	// size must not be able to park forever on a control channel that is answering something
	// else. Sixteen messages is far more than the queue ever holds between a request and its
	// reply, and running out is a size this tool has to choose for itself.
	for _ in 0..16 {
		match recv_blocking(control, &mut buf) {
			Received::Message { len, .. } => {
				let message: &[u8] = &buf[..len];
				if message.starts_with(b"WINSIZE") && len >= b"WINSIZE".len() + 4 {
					let at = b"WINSIZE".len();
					let rows = u16::from_le_bytes([message[at], message[at + 1]]);
					let cols = u16::from_le_bytes([message[at + 2], message[at + 3]]);
					return if rows == 0 || cols == 0 { None } else { Some((rows, cols)) };
				}
			}
			Received::Closed => return None,
		}
	}
	None
}

pub fn tty_set_mode(raw: bool, echo: bool) -> bool {
	let control: u64 = TTY_CONTROL.load(Ordering::Relaxed);
	if control == 0 {
		return false;
	}
	// "SET_MODE" then one byte each: 0 off, 1 on. Two bytes rather than a bitmask because the
	// message is read by a service that matches on a tag and then on fixed positions, and a mask
	// would need a meaning for the bits nobody set.
	let mut message: [u8; 10] = *b"SET_MODE\0\0";
	message[8] = raw as u8;
	message[9] = echo as u8;
	send_blocking(control, &message, 0)
}

// The largest launch context a program will accept.
//
// The context is data its launcher chose, and a program has no way to bound what it is handed
// except by saying so. 64 KiB is far above any real argument string, working directory and
// environment together, and far below anything that would matter to a program's heap.
pub const LAUNCH_CONTEXT_MAX: usize = 64 * 1024;

// Receive the launch context: the argument string, the working directory to resolve relative
// paths against, and the environment snapshot the launcher took. Sent as ONE message right after
// the STDOUT handoff, before any capability grant.
//
// This replaced a run of bare messages - the arguments, then the grants, then the working
// directory - where the working directory had to come LAST because a tool reads its grants with
// a tagged receive, and a bare message arriving early is taken as whatever the tool reads next.
// The rule lived in a comment in the launcher and had to be obeyed by fifty-two programs.
//
// None when the message is missing, oversized or not a well-formed context. A program that
// cannot read its own context has no arguments and no cwd, so every caller treats this as fatal;
// it is returned rather than panicked so the caller decides how to say so.
// The runtime hands back the BYTES and the caller decodes them with the schema's own type.
//
// It cannot decode them itself, and the reason is structural rather than a matter of taste: every
// shared library in this system depends on `lsrt` for its runtime, so `lsrt` sits at the bottom of
// that graph and may depend on none of them. Linking `base-proto` here is a cycle the manifest
// refuses by name - `lsrt -> base-proto -> lsrt`. The alternative, restating the record's shape
// here against `wire`, would put a second definition of the format in the one place that must
// never disagree with the schema. So the split is: the runtime bounds and delivers the message,
// and the program that needs the fields links the package that defines them.
pub fn recv_launch_bytes(bootstrap: u64) -> Option<alloc::vec::Vec<u8>> {
	let (bytes, capability) = recv_launch_with(bootstrap)?;
	// A launcher may attach one capability to this message, and a program that does not expect
	// one must not simply drop it: a discarded handle stays open for the life of the process,
	// which is how every governed tool leaked two volume clients per launch. Closing it is the
	// same rule `CapSet` follows for a grant nobody claims.
	if capability != 0 {
		close(capability);
	}
	Some(bytes)
}

// The launch context together with the one capability a launcher may attach to that message.
//
// The shell uses it where a program must receive something atomically with its context - the
// PTY master for `script`, a NetworkService client for the net tools. It rides the message
// rather than the record: the context is data a program inherits, and a capability is not data.
// Sending it separately would put the receiver back where it cannot tell "none was sent" from
// "not sent yet", which is the ambiguity this whole shape exists to remove.
pub fn recv_launch_with(bootstrap: u64) -> Option<(alloc::vec::Vec<u8>, u64)> {
	match recv_vec_bounded(bootstrap, LAUNCH_CONTEXT_MAX) {
		BoundedVec::Message { bytes, handle } => Some((bytes, handle)),
		_ => None,
	}
}

// Read one cooked line of input from this program's stdin (its controlling terminal):
// blocks until the terminal delivers a submitted line, copies it (with its trailing
// newline) into `buf` and returns its length, or None at end-of-input - Ctrl+D, the
// terminal closing, or no stdin at all (a background / non-interactive launch). Only a
// foreground program reads here; the line discipline in ConsoleService edits and echoes
// the input exactly as it does for the shell's own prompt.
pub fn read_line(buf: &mut [u8]) -> Option<usize> {
	let inp: u64 = STDIN.load(Ordering::Relaxed);
	if inp == 0 {
		return None;
	}
	match recv_blocking(inp, buf) {
		// A zero-byte read is the tty's EOF (Ctrl+D on an empty line).
		Received::Message { len: 0, .. } => None,
		Received::Message { len, .. } => Some(len),
		Received::Closed => None,
	}
}

// Block until the object behind `handle` becomes ready (a channel readable, an
// event signaled, a timer expired) or `deadline` (absolute ticks; 0 = no
// timeout) passes. Returns 0 when ready, a small negative error otherwise. This
// sleeps the thread at ~0% CPU instead of busy-yielding.
pub fn wait(handle: u64, deadline: u64) -> i64 {
	unsafe { syscall(SYS_WAIT, handle, deadline, 0, 0) as i64 }
}

// `wait` whose deadline is a recurring housekeeping wake (WAIT_PERIODIC): the
// kernel still wakes the caller when it is due, but the wait never counts as
// pending progress - the scheduler's boot driver settles across it, so a service
// may tick forever (a display poll, a blink) without stalling boot or the tests.
pub fn wait_periodic(handle: u64, deadline: u64) -> i64 {
	unsafe { syscall(SYS_WAIT, handle, deadline, WAIT_PERIODIC, 0) as i64 }
}

// Block until any handle in `handles` is ready, returning the index of the ready
// handle, or a negative error (ERR_TIMED_OUT at `deadline`; absolute ticks, 0 = no
// timeout). Lets a driver wait on its device interrupt and a control channel at
// once, waking on whichever fires first.
pub fn wait_any(handles: &[u64], deadline: u64) -> i64 {
	unsafe { syscall(SYS_WAIT_ANY, handles.as_ptr() as u64, handles.len() as u64, deadline, 0) as i64 }
}

// A TIMER OBJECT, WHICH IS WHAT A PURE SLEEP NEEDS.
//
// `wait` resolves its handle before it looks at the deadline and `wait_any` refuses an empty set,
// so neither can express "wake me at tick N and nothing else" - the callers that needed it all
// happened to have a channel to park on, and passed that. A caller with no such handle, or one
// whose channel might legitimately wake it early, has to arm something.
pub fn timer_create() -> i64 {
	unsafe { syscall(SYS_TIMER_CREATE, 0, 0, 0, 0) as i64 }
}

// Arm `timer` to fire at an absolute tick deadline (see `clock`).
pub fn timer_set(timer: u64, deadline: u64) -> i64 {
	unsafe { syscall(SYS_TIMER_SET, timer, deadline, 0, 0) as i64 }
}

// Park until `deadline` (absolute ticks) and nothing else wakes it early.
//
// PERIODIC, so the sleep does not read as pending progress: the kernel's boot driver settles across
// it. A plain wait would make anything sleeping look like work in flight and hold the settle loop
// open for the length of the delay - which for a bring-up backoff is exactly backwards, since the
// point of the delay is to NOT be doing anything.
//
// Silently returns at once if a timer cannot be created. A sleep that cannot be performed is a
// missing delay, and a caller that treated that as fatal would turn a shortage into a failed boot.
pub fn sleep_until(deadline: u64) {
	if clock() >= deadline {
		return;
	}
	let timer: i64 = timer_create();
	if timer < 0 {
		return;
	}
	timer_set(timer as u64, deadline);
	// The deadline is passed to the wait as well as armed on the timer: the wake comes from
	// whichever answers first, and a timer that somehow never fires still ends here.
	wait_periodic(timer as u64, deadline);
	close(timer as u64);
}

// `wait_any` whose deadline is a recurring housekeeping wake (see wait_periodic).
pub fn wait_any_periodic(handles: &[u64], deadline: u64) -> i64 {
	unsafe { syscall(SYS_WAIT_ANY, handles.as_ptr() as u64, handles.len() as u64, deadline, WAIT_PERIODIC) as i64 }
}

// Block until a send through `channel` would find room (WAIT_WRITABLE): the
// sender's half of backpressure. Returns 0 when writable (or the peer is gone -
// the send then reports the close), a small negative error otherwise (e.g. a
// handle without the WAIT right).
pub fn wait_writable(channel: u64) -> i64 {
	unsafe { syscall(SYS_WAIT, channel, 0, WAIT_WRITABLE, 0) as i64 }
}

// Non-blocking check of whether the object behind `handle` is ready right now - a
// channel readable, a process terminated, an event signaled - without sleeping.
// Waits against the current instant as the deadline, so the kernel runs its readiness
// check and returns at once rather than blocking. The shell reaps finished background
// jobs with it: a terminated child's Process handle reads ready. The handle needs the
// WAIT right.
pub fn poll_ready(handle: u64) -> bool {
	wait(handle, clock().max(1)) == 0
}

// The outcome of a blocking receive.
pub enum Received {
	// A message arrived: `len` payload bytes were written to the buffer and a
	// transferred handle (0 = none) accompanied it.
	Message { len: usize, handle: u64 },
	// The peer endpoint is gone (or another error makes further progress
	// impossible); no more messages will arrive.
	Closed,
}

// Receive one message into `buf`, blocking while the channel is empty. Returns
// the payload length and any transferred handle, or Closed once the peer is gone.
pub fn recv_blocking(channel: u64, buf: &mut [u8]) -> Received {
	unsafe {
		let mut handle: u64 = 0;
		loop {
			let result: u64 = syscall(SYS_CHANNEL_RECV, channel, buf.as_mut_ptr() as u64, buf.len() as u64, &mut handle as *mut u64 as u64);
			let signed: i64 = result as i64;
			if signed == ERR_WOULD_BLOCK {
				// Block until the channel is readable (a message arrives or the peer
				// closes) rather than busy-yielding. No deadline: wait indefinitely.
				wait(channel, 0);
				continue;
			}
			if signed < 0 {
				return Received::Closed;
			}
			return Received::Message { len: signed as usize, handle };
		}
	}
}

// A blocking receive whose result owns its exactly-sized payload: a message with
// its bytes and any transferred handle, or Closed once the peer is gone.
pub enum ReceivedVec {
	Message { bytes: alloc::vec::Vec<u8>, handle: u64 },
	// The sender is done. THE ONLY ending that means end-of-file.
	Closed,
	// The receive itself failed - out of memory for the message, or the kernel refused it.
	//
	// Distinct from `Closed` because these used to BE `Closed`: a consumer accumulating a stream
	// across several messages would stop, treat what it had as the whole thing, and report
	// success. A listing came back short, a copy came back truncated, and nothing said so. The
	// caller may still choose to stop here - it may NOT call the result complete.
	Failed,
}

// What a BOUNDED receive can answer. Its own type rather than a third variant on `ReceivedVec`:
// eight callers match that exhaustively and none of them sets a ceiling, so widening it would
// have meant eight arms for a case that cannot arise there.
pub enum BoundedVec {
	Message { bytes: alloc::vec::Vec<u8>, handle: u64 },
	// The sender is done. THE ONLY ending a caller may read as end-of-file.
	//
	// The other three used to be this one, and a receiver collecting a file could not tell "the
	// sender finished" from "this receiver ran out of memory" - so an out-of-memory in the middle
	// of a streamed write looked like a complete file and a truncated prefix was saved over the
	// original. Distinguishing them is the whole point of this type.
	PeerClosed,
	// Larger than the receiver said it would hold. Refused WITHOUT allocating for it, which is
	// the only useful moment to refuse.
	TooLarge { len: usize },
	// The receiver could not allocate room for the message. The message is still pending.
	NoMemory { len: usize },
	// The channel answered an error that is not a close.
	ReceiveError,
	// Nothing arrived before the caller's deadline. The sender may be slow, gone, or hostile; the
	// receiver stops waiting either way.
	Idle,
}

// The byte length of the next pending message without dequeuing it: >= 0, or
// ERR_WOULD_BLOCK / ERR_PEER_CLOSED (negative) - the raw peek.
pub fn channel_peek(channel: u64) -> i64 {
	unsafe { syscall(SYS_CHANNEL_PEEK, channel, 0, 0, 0) as i64 }
}

// Receive one message sized exactly, blocking while the channel is empty: peek the
// pending message's length, allocate precisely, and receive into it. No ceiling
// stands anywhere in this path - a reply is as large as the sender made it.
#[unsafe(no_mangle)]
// Image-internal transport boundary consumed by ipc-client.lslib.
pub fn recv_vec_blocking(channel: u64) -> ReceivedVec {
	match recv_vec_bounded(channel, usize::MAX) {
		BoundedVec::Message { bytes, handle } => ReceivedVec::Message { bytes, handle },
		BoundedVec::PeerClosed => ReceivedVec::Closed,
		// `TooLarge` and `Idle` cannot arise here - this caller sets no ceiling and no deadline -
		// but they are not end-of-file either, so they fold in with the two that can.
		BoundedVec::NoMemory { .. } | BoundedVec::ReceiveError | BoundedVec::TooLarge { .. } | BoundedVec::Idle => ReceivedVec::Failed,
	}
}

// How a receive INTO a caller's buffer ended.
pub enum RecvInto {
	// Bytes written. Any transferred handle is closed rather than returned: this path is for bulk
	// stream chunks, which carry none.
	Received(usize),
	PeerClosed,
	// Nothing there after all - a wait said readable and another reader took it first.
	Empty,
	Failed,
}

// Receive one message straight into `buf`, without allocating for it.
//
// The ordinary path allocates a vector the size the SENDER chose, which is right when the receiver
// has nowhere to put the bytes yet. A service streaming into a filesystem does: the destination can
// hand out the space, and the intermediate vector is then a second copy of every chunk, outstanding
// beside whatever the destination is already holding.
#[unsafe(no_mangle)]
pub fn recv_into(channel: u64, buf: &mut [u8]) -> RecvInto {
	unsafe {
		let mut handle: u64 = 0;
		let got: i64 = syscall(SYS_CHANNEL_RECV, channel, buf.as_mut_ptr() as u64, buf.len() as u64, &mut handle as *mut u64 as u64) as i64;
		if handle != 0 {
			close(handle);
		}
		match got {
			n if n >= 0 => RecvInto::Received(n as usize),
			ERR_PEER_CLOSED => RecvInto::PeerClosed,
			ERR_WOULD_BLOCK => RecvInto::Empty,
			_ => RecvInto::Failed,
		}
	}
}

// Receive one message, refusing anything larger than `max` WITHOUT allocating for it.
//
// The ceiling belongs to the caller because only the caller knows what it will hold: a storage
// service accepting a file has a limit, a client reading its own reply does not. Refusing before
// the allocation is the point - checking afterwards means the sender has already chosen how much
// of the receiver's memory to take.
#[unsafe(no_mangle)]
pub fn recv_vec_bounded(channel: u64, max: usize) -> BoundedVec {
	recv_vec_deadline(channel, max, 0)
}

// The same, giving up at `deadline` (absolute LAPIC ticks, the unit `wait` takes and `clock()`
// reports; 0 waits forever).
//
// Ticks and not nanoseconds: `clock_ns()` exists and reads a different clock, and passing its
// value here makes the deadline a number so large the wait never expires - a hang that looks like
// a deadlock rather than a wrong unit.
//
// A service that reads from an untrusted peer inside its own serve loop cannot wait without a
// limit: a client that opens a stream, sends nothing and keeps the channel open holds the whole
// service - every other client, every other volume - for as long as it likes. Waiting forever is
// only safe when the peer is trusted to finish.
#[unsafe(no_mangle)]
pub fn recv_vec_deadline(channel: u64, max: usize, deadline: u64) -> BoundedVec {
	unsafe {
		loop {
			let pending: i64 = channel_peek(channel);
			if pending == ERR_WOULD_BLOCK {
				if deadline != 0 && clock() >= deadline {
					return BoundedVec::Idle;
				}
				// PERIODIC deliberately. A plain timed wait counts as pending progress, and
				// `run_until_idle` then HALTS until the deadline whenever the run queue empties -
				// so a service guarding an idle stream stalls the very peer that would feed it.
				// This wait is a guard, not progress: the kernel still wakes it when due.
				let waited: i64 = wait_periodic(channel, deadline);
				// Spinning until the deadline is not a better answer than saying the wait cannot
				// be done: a channel handed over with READ but without WAIT lets the peek work
				// while every wait fails immediately.
				if waited < 0 && waited != ERR_TIMED_OUT {
					return BoundedVec::ReceiveError;
				}
				continue;
			}
			if pending == ERR_PEER_CLOSED {
				return BoundedVec::PeerClosed;
			}
			if pending < 0 {
				return BoundedVec::ReceiveError;
			}
			if pending as usize > max {
				return BoundedVec::TooLarge { len: pending as usize };
			}
			// Fallible: `vec![0u8; pending]` sized the heap from a number the SENDER chose and
			// could not fail, so one large message ended the receiving service outright.
			let mut bytes: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
			if bytes.try_reserve_exact(pending as usize).is_err() {
				return BoundedVec::NoMemory { len: pending as usize };
			}
			bytes.resize(pending as usize, 0);
			let mut handle: u64 = 0;
			let got: i64 = syscall(SYS_CHANNEL_RECV, channel, bytes.as_mut_ptr() as u64, bytes.len() as u64, &mut handle as *mut u64 as u64) as i64;
			if got == ERR_WOULD_BLOCK {
				// another receiver raced the peeked message away; go around.
				continue;
			}
			if got == ERR_PEER_CLOSED {
				return BoundedVec::PeerClosed;
			}
			if got < 0 {
				return BoundedVec::ReceiveError;
			}
			bytes.truncate(got as usize);
			return BoundedVec::Message { bytes, handle };
		}
	}
}

// Drain a stream's consumer channel to completion: decode each frame with `read`
// and collect the items (the producer closing the channel marks end-of-stream).
// The consumer handle is closed. A consumer that renders incrementally loops over
// `recv_vec_blocking` by hand instead.
//
// `None` when the stream ended abnormally - out of memory, or a channel error. The items
// collected so far are DISCARDED rather than returned, because a caller handed a plain vector
// cannot tell a short listing from a complete one and every caller here goes on to count, total
// or print it as the whole answer.
// Drain a stream that says when it is COMPLETE, rather than one that merely stops.
//
// An empty message is the terminal frame. Closing without one means the producer gave up part way,
// which a plain close cannot express: "the channel closed" is what a finished stream looks like
// too, so a consumer had no way to tell the whole of a directory from the first sixty-four entries
// of it. Producers that do not send the marker should use `drain_stream`.
pub fn drain_stream_complete<T, F: Fn(&[u8], &mut wire::Handles) -> Option<T>>(consumer: u64, read: F) -> Option<alloc::vec::Vec<T>> {
	let mut items: alloc::vec::Vec<T> = alloc::vec::Vec::new();
	loop {
		// EVERY CAPABILITY THE FRAME CARRIED. This took the first and dropped the rest, which
		// was true to a frame transport that sent exactly one - and that transport now sends
		// what the element type declares. A drainer that keeps one of three is the defect this
		// milestone is named for wearing its consumer face.
		let mut handles = wire::Handles::new();
		match recv_vec_caps_blocking(consumer, &mut handles) {
			ReceivedVecCaps::Message { bytes } => {
				// The terminal frame: everything before it was the whole answer.
				if bytes.is_empty() {
					for handle in handles.as_slice() {
						close(*handle);
					}
					close(consumer);
					return Some(items);
				}
				// DECODE first, then close what the decoder did not claim - the order
				// `drain_stream` already uses. Closing first and then handing the same numbers
				// to `read` gave the decoder handles that were already gone.
				let decoded = read(&bytes, &mut handles);
				// WHAT THE DECODER DID NOT TAKE, closed without asking which case this is.
				//
				// `read` takes the list by `&mut` and empties it of everything the decoded value
				// adopted, so a successful frame leaves nothing here and the loop below closes
				// nothing. It used to take a shared reference and leave the list naming every
				// handle whether or not the value had adopted them, which made "may I close
				// these" a question about the element type - answered by a comment, in each
				// consumer, and answered two different ways in this tree.
				for handle in handles.as_slice() {
					close(*handle);
				}
				let Some(item) = decoded else {
					close(consumer);
					return None;
				};
				if items.try_reserve(1).is_err() {
					close(consumer);
					return None;
				}
				items.push(item);
			}
			ReceivedVecCaps::Closed => {
				// A stream that ended before its terminal frame is an INCOMPLETE answer, which
				// is what this variant of the drainer refuses to hand back as a whole one.
				close(consumer);
				return None;
			}
			// A blocking receive cannot time out - the deadline is zero - but the variant must be
			// handled, and "no message and the peer may still be there" is what `Failed` means
			// here too: an incomplete answer, refused rather than handed back as a whole one.
			ReceivedVecCaps::Failed | ReceivedVecCaps::TimedOut => {
				close(consumer);
				return None;
			}
		}
	}
}

pub fn drain_stream<T, F: Fn(&[u8], &mut wire::Handles) -> Option<T>>(consumer: u64, read: F) -> Option<alloc::vec::Vec<T>> {
	let mut items: alloc::vec::Vec<T> = alloc::vec::Vec::new();
	loop {
		let mut handles = wire::Handles::new();
		match recv_vec_caps_blocking(consumer, &mut handles) {
			ReceivedVecCaps::Message { bytes } => {
				let decoded = read(&bytes, &mut handles);
				// What the decoder did not take, on both paths - see `drain_stream_complete`
				// above for why this is unconditional and why it is empty after a good frame.
				for handle in handles.as_slice() {
					close(*handle);
				}
				// A frame that will not decode ENDS the stream. Skipping it and carrying on
				// returned a short list as a complete one - the same defect the transport was
				// just fixed for, one layer down in the decoder.
				let Some(item) = decoded else {
					close(consumer);
					return None;
				};
				// Fallible for the same reason the message buffer is: growing this vector with
				// `push` aborts the process through the allocation error handler, so a caller
				// that asked for a listing could be killed by one instead of being told.
				if items.try_reserve(1).is_err() {
					close(consumer);
					return None;
				}
				items.push(item);
			}
			ReceivedVecCaps::Closed => break,
			// A blocking receive cannot time out - the deadline is zero - but the variant must be
			// handled, and "no message and the peer may still be there" is what `Failed` means
			// here too: an incomplete answer, refused rather than handed back as a whole one.
			ReceivedVecCaps::Failed | ReceivedVecCaps::TimedOut => {
				close(consumer);
				return None;
			}
		}
	}
	close(consumer);
	Some(items)
}

// A non-blocking receive result: a message, an empty-but-open channel, or a closed
// one. Lets a poller (e.g. the shell reaping finished background jobs) tell an empty
// channel from a closed one without blocking.
pub enum Polled {
	Message { len: usize, handle: u64 },
	Empty,
	Closed,
}

// Receive one message without blocking: returns Empty immediately if the channel has
// nothing queued (and the peer is still open), Closed once the peer is gone, else the
// message. The shell polls a background job's channel this way to detect completion.
pub fn try_recv(channel: u64, buf: &mut [u8]) -> Polled {
	unsafe {
		let mut handle: u64 = 0;
		let result: u64 = syscall(SYS_CHANNEL_RECV, channel, buf.as_mut_ptr() as u64, buf.len() as u64, &mut handle as *mut u64 as u64);
		let signed: i64 = result as i64;
		if signed == ERR_WOULD_BLOCK {
			Polled::Empty
		} else if signed < 0 {
			Polled::Closed
		} else {
			Polled::Message { len: signed as usize, handle }
		}
	}
}

// What a capability-aware POLL answers. The blocking sibling is `recv_caps_blocking`; this is for
// the loops that poll several channels themselves rather than parking in one.
pub enum PolledCaps {
	Message { len: usize, handles: wire::Handles },
	Empty,
	Closed,
}

// `try_recv` that takes EVERY capability the message carried. Same reason as `recv_caps_blocking`:
// a typed dispatch reached through the single-handle receive loses whatever the client sent past
// the first.
pub fn try_recv_caps(channel: u64, buf: &mut [u8]) -> PolledCaps {
	let mut raw = [0u64; MAX_MESSAGE_CAPS];
	let (len, count) = recv_message_caps(channel, buf, &mut raw);
	if len == ERR_WOULD_BLOCK {
		return PolledCaps::Empty;
	}
	if len < 0 {
		return PolledCaps::Closed;
	}
	match wire::Handles::try_from_array(&raw, count) {
		Some(handles) => PolledCaps::Message { len: len as usize, handles },
		None => {
			for &handle in raw[..count.min(MAX_MESSAGE_CAPS)].iter() {
				close(handle);
			}
			PolledCaps::Closed
		}
	}
}

// What a poll that also asks WHEN THE MESSAGE ARRIVED answers.
pub enum PolledStamped {
	// `arrived` is the tick the kernel queued the message at, on the clock `clock` reads.
	Message { len: usize, handles: wire::Handles, arrived: u64 },
	Empty,
	Closed,
}

// `try_recv_caps` that says when the message arrived.
//
// For a supervisor that holds its peers to deadlines and has other work to do between its reads. Its
// own clock says when it got round to reading; an answer given in time and read late is an answer
// given in time.
pub fn try_recv_caps_stamped(channel: u64, buf: &mut [u8]) -> PolledStamped {
	let mut packed = [0u64; RECV_CAPS_STAMP_WORD + 1];
	let len = unsafe { syscall(SYS_CHANNEL_RECV_CAPS_STAMPED, channel, buf.as_mut_ptr() as u64, buf.len() as u64, packed.as_mut_ptr() as u64) as i64 };
	if len == ERR_WOULD_BLOCK {
		return PolledStamped::Empty;
	}
	if len < 0 {
		return PolledStamped::Closed;
	}
	let count = (packed[0] as usize).min(MAX_MESSAGE_CAPS);
	let mut raw = [0u64; MAX_MESSAGE_CAPS];
	raw[..count].copy_from_slice(&packed[1..=count]);
	match wire::Handles::try_from_array(&raw, count) {
		Some(handles) => PolledStamped::Message { len: len as usize, handles, arrived: packed[RECV_CAPS_STAMP_WORD] },
		None => {
			for &handle in raw[..count].iter() {
				close(handle);
			}
			PolledStamped::Closed
		}
	}
}

// Send `bytes` (and optionally one transferred handle) to the peer, blocking in
// `wait` (WAIT_WRITABLE) while the queue is full - real backpressure, not a yield
// spin. Returns true on delivery. A handle without the WAIT right (an attenuated
// send-only stdout dup) falls back to yielding; a send refused by the Domain's
// IPC-queue quota rather than queue room also degrades to the yield pace (the
// writable wait reads ready then, since the queue itself has space).
// How a bounded send ended.
pub enum SendOutcome {
	Delivered,
	// The peer is gone, or the send was refused outright.
	Failed,
	// The queue stayed full to the deadline: the peer holds the channel but is not draining it.
	// SEPARATE from `Failed` because it is the ending a caller can do something about - abandon
	// the stream and close both ends - whereas the other two are already over.
	Stalled,
}

// `send_blocking` that gives up at `deadline` (absolute LAPIC ticks; 0 waits forever).
//
// A service producing a stream cannot wait forever for its consumer. A client that takes the
// consumer handle and then stops reading fills the queue, and an unbounded send then holds the
// whole service - every other client, every volume - for as long as the client likes. This is the
// outbound twin of `recv_vec_deadline`, and it was the direction that had no bound at all.
#[unsafe(no_mangle)]
pub fn send_deadline(channel: u64, bytes: &[u8], xfer: u64, deadline: u64) -> SendOutcome {
	unsafe {
		loop {
			let signed: i64 = syscall(SYS_CHANNEL_SEND, channel, bytes.as_ptr() as u64, bytes.len() as u64, xfer) as i64;
			if signed != ERR_WOULD_BLOCK {
				return if signed == 0 { SendOutcome::Delivered } else { SendOutcome::Failed };
			}
			if deadline != 0 && clock() >= deadline {
				return SendOutcome::Stalled;
			}
			// PERIODIC for the reason `recv_vec_deadline` gives: a plain timed wait counts as
			// pending progress and `run_until_idle` then halts until the deadline, stalling the
			// peer that would drain the queue.
			// A bound on ATTEMPTS was tried here and removed. Counting them around a wait is
			// meaningless - the wait sleeps to the deadline, so the counter reaches two - and
			// yielding instead is worse than useless: a service spinning on yield keeps the run
			// queue non-empty, so `run_until_idle` never settles and the peer that would drain the
			// channel never runs at all. Sleeping until writable or the deadline is the only shape
			// that lets the other side make progress.
			let waited: i64 = syscall(SYS_WAIT, channel, deadline, WAIT_WRITABLE | WAIT_PERIODIC, 0) as i64;
			// A wait that could not be PERFORMED - a handle without the WAIT right, say - would
			// otherwise send this loop spinning at full speed until the deadline. Timing out is
			// the expected ending and goes around; anything else means waiting is not available
			// on this channel, and burning a core until the deadline is not a better answer than
			// giving up.
			if waited < 0 && waited != ERR_TIMED_OUT {
				return SendOutcome::Failed;
			}
		}
	}
}

pub fn send_blocking(channel: u64, bytes: &[u8], xfer: u64) -> bool {
	unsafe {
		loop {
			let result: u64 = syscall(SYS_CHANNEL_SEND, channel, bytes.as_ptr() as u64, bytes.len() as u64, xfer);
			let signed: i64 = result as i64;
			if signed == ERR_WOULD_BLOCK {
				if wait_writable(channel) < 0 {
					yield_now();
				}
				continue;
			}
			return signed == 0;
		}
	}
}

// Send `bytes` and move one handle with LESS AUTHORITY THAN THIS PROCESS HOLDS, blocking while the
// peer's queue is full.
//
// The receiver gets the intersection of the handle's rights and `rights`. A mask naming a right the
// handle does not hold is not an error, because an intersection cannot widen; a send that fails
// leaves this process's handle open at the same value with its rights unchanged.
//
// What it is for: a device capability is minted here WITH RIGHT_TRANSFER, because this process is
// the one that hands it over, and arrives at the driver WITHOUT it - one attenuating move, and no
// second one. The rule it states is about the HOLDER: a driver cannot pass its device on.
pub fn send_blocking_attenuated(channel: u64, bytes: &[u8], xfer: u64, rights: u32) -> bool {
	let transfer = CapTransfer { handle: xfer, rights, _pad: 0 };
	unsafe {
		loop {
			let result: u64 = syscall(SYS_CHANNEL_SEND_ATTENUATED, channel, bytes.as_ptr() as u64, bytes.len() as u64, &transfer as *const CapTransfer as u64);
			let signed: i64 = result as i64;
			if signed == ERR_WOULD_BLOCK {
				if wait_writable(channel) < 0 {
					yield_now();
				}
				continue;
			}
			return signed == 0;
		}
	}
}

// Try to send `bytes` (and optionally one transferred handle) without blocking: returns
// true on delivery, false if the queue is full (WOULD_BLOCK) or the peer is gone. Used
// for droppable traffic - e.g. mouse reports to a program that may not be reading them.
pub fn try_send(channel: u64, bytes: &[u8], xfer: u64) -> bool {
	matches!(try_send_outcome(channel, bytes, xfer), SendOutcome::Delivered)
}

// `try_send` that says WHY it did not send.
//
// A full queue and a departed peer are different facts and a bool cannot carry the difference: a
// listing whose consumer had closed stayed alive to its deadline, waking the loop every tick and
// refusing a second listing, for a consumer that was never going to read again. `Stalled` here
// means "no room now"; `Failed` means "there is nobody there".
#[unsafe(no_mangle)]
pub fn try_send_outcome(channel: u64, bytes: &[u8], xfer: u64) -> SendOutcome {
	unsafe {
		let signed: i64 = syscall(SYS_CHANNEL_SEND, channel, bytes.as_ptr() as u64, bytes.len() as u64, xfer) as i64;
		match signed {
			0 => SendOutcome::Delivered,
			ERR_WOULD_BLOCK => SendOutcome::Stalled,
			_ => SendOutcome::Failed,
		}
	}
}

// Create a channel pair, returning its two endpoint handles, or None on failure.
pub fn channel() -> Option<(u64, u64)> {
	channel_with_depth(0)
}

// Create a channel pair whose endpoints queue up to `depth` messages each (0 =
// the kernel default), so a creator that knows its traffic picks its own
// backpressure point.
pub fn channel_with_depth(depth: u64) -> Option<(u64, u64)> {
	unsafe {
		let mut a: u64 = 0;
		let mut b: u64 = 0;
		let result: u64 = syscall(SYS_CHANNEL_CREATE, &mut a as *mut u64 as u64, &mut b as *mut u64 as u64, depth, 0);
		if sys_is_err(result) {
			return None;
		}
		Some((a, b))
	}
}

// The bootstrap handshake terminator: a parent sends its named capabilities, then
// READY; the child collects the whole set with recv_caps and takes each capability
// by name - no ordering contract, no placeholder sends for capabilities a child
// does not get.
pub const BOOTSTRAP_READY: &[u8] = b"READY";

// Whether a start that failed can end differently when it is made again: what every
// `fail_bootstrap` says of its own cause.
pub use abi::boot_report::FailureClass;

// The capability tags of the CapSet bootstrap handshakes, shared by both ends so the
// granting side (ServiceManager's bootstrap sequence) and the receiving side (the
// service's recv_caps / CapSet::take) name each capability through one symbol and
// cannot drift: a renamed or mistyped tag is a compile error, not a capability the
// receiver silently misses. The shell handshake (ServiceManager -> shell):
pub const CAP_STORAGE: &[u8] = b"STORAGE";
pub const CAP_MEDIA: &[u8] = b"MEDIA";
pub const CAP_ISO: &[u8] = b"ISO";
pub const CAP_UDF: &[u8] = b"UDF";
pub const CAP_USB: &[u8] = b"USB";
pub const CAP_LOG: &[u8] = b"LOG";
pub const CAP_DEVICE: &[u8] = b"DEVICE";
// The operator's device-policy endpoint, held apart from the read above.
pub const CAP_DEVPOLICY: &[u8] = b"DEVPOLICY";
// The installed faces, and the operator's scan held apart from them for the same reason.
pub const CAP_FONT: &[u8] = b"FONT";
pub const CAP_FONTADMIN: &[u8] = b"FONTADMIN";
pub const CAP_PROCESS: &[u8] = b"PROCESS";
pub const CAP_CONFIG: &[u8] = b"CONFIG";
pub const CAP_NET: &[u8] = b"NET";
pub const CAP_TIME: &[u8] = b"TIME";
pub const CAP_AUDIO: &[u8] = b"AUDIO";
pub const CAP_INPUT: &[u8] = b"INPUT";
pub const CAP_GRAPH: &[u8] = b"GRAPH";
pub const CAP_PERM: &[u8] = b"PERM";
pub const CAP_RESOURCE: &[u8] = b"RESOURCE";
pub const CAP_SESSION: &[u8] = b"SESSION";
pub const CAP_CONSOLE: &[u8] = b"CONSOLE";
pub const CAP_CONTROL: &[u8] = b"CONTROL";
pub const CAP_ADMIN: &[u8] = b"ADMIN";
// The ConsoleService handshake (ServiceManager -> ConsoleService): its own client and
// per-VT control channel, then a factory connection per serve_multi service it spawns
// VTs against (the F-prefixed tags), then the display and pointer-forward channels.
pub const CAP_CLIENT: &[u8] = b"CLIENT";
pub const CAP_FSTORAGE: &[u8] = b"FSTORAGE";
pub const CAP_FLOG: &[u8] = b"FLOG";
pub const CAP_FDEVICE: &[u8] = b"FDEVICE";
pub const CAP_FPROCESS: &[u8] = b"FPROCESS";
pub const CAP_FCONFIG: &[u8] = b"FCONFIG";
pub const CAP_FTIME: &[u8] = b"FTIME";
pub const CAP_FAUDIO: &[u8] = b"FAUDIO";
pub const CAP_FSESSION: &[u8] = b"FSESSION";
pub const CAP_FPERM: &[u8] = b"FPERM";
pub const CAP_FNET: &[u8] = b"FNET";
pub const CAP_DISPLAY: &[u8] = b"DISPLAY";
pub const CAP_GPU: &[u8] = b"GPU";
pub const CAP_POINTER: &[u8] = b"POINTER";
// The PermissionManager handshake (ServiceManager -> PermissionManager). It takes more
// capabilities than any other child - twenty-three - because it grants narrowed copies of them
// to the governed tools it launches, so its handshake is where an ordered run of messages was
// most expensive to get wrong. The tag bytes are the ones this handshake already used; only the
// mechanism changed, from position to name.
pub const CAP_NETWORK: &[u8] = b"NETWORK";
pub const CAP_DISPLAY_ADMIN: &[u8] = b"DISPLAY_ADMIN";
pub const CAP_INPUT_ADMIN: &[u8] = b"INPUT_ADMIN";
pub const CAP_AUDIO_ADMIN: &[u8] = b"AUDIO_ADMIN";
pub const CAP_PROCESS_GRANT: &[u8] = b"PROCESS_GRANT";
pub const CAP_SUPERVISOR: &[u8] = b"SUPERVISOR";
// The private StorageService admin endpoint, which mints a client confined to one system-volume
// directory. Held by the supervisor and by PermissionManager, and granted to NOBODY: the thing
// that hands out a narrowed authority must not itself be one of the things handed out.
pub const CAP_STORAGE_ADMIN: &[u8] = b"STORAGE_ADMIN";
// A component's own asset directory, minted per launch from the endpoint above.
pub const CAP_APP_ASSETS: &[u8] = b"APP_ASSETS";
/// The attenuated volume client a program is handed when it is launched over ONE selected file.
///
/// It carries the authority to reach exactly that path - not the directory it sits in, not a
/// sibling - and the `selected-file` record that follows it says which URI to open through it and
/// whether a write-back will be accepted.
pub const CAP_SELECTED_FILE: &[u8] = b"SELECTED_FILE";
pub const CAP_STORAGE_MEDIA: &[u8] = b"STORAGE_MEDIA";
pub const CAP_STORAGE_ISO: &[u8] = b"STORAGE_ISO";
pub const CAP_STORAGE_UDF: &[u8] = b"STORAGE_UDF";
pub const CAP_STORAGE_USB: &[u8] = b"STORAGE_USB";
pub const CAP_STORAGE_RAM: &[u8] = b"STORAGE_RAM";
pub const CAP_STORAGE_TMP: &[u8] = b"STORAGE_TMP";
pub const CAP_SERVICES: &[u8] = b"SERVICES";
pub const CAP_USBBUS: &[u8] = b"USBBUS";
pub const CAP_SERVE: &[u8] = b"SERVE";
// The `volumes` bundle PermissionManager grants to a governed tool: one tag per mounted volume,
// a tag with no handle where a volume is absent. Adding one used to mean editing every tool that
// receives the bundle, because a message a tool did not drain was consumed as whatever it read
// next - which is how growing this from five to seven left two behind in every governed tool,
// and surfaced as a working directory that was really a volume client.
// The three launch endpoints, named rather than positional. A program is handed its output, its
// input and its error stream by name, and any of them may be absent.
//
// They were ordered capabilities in one message - capability 0 stdout, an optional capability 1
// stdin - and that was right at the time: a receiver could not tell a message that was never sent
// from the next handoff in the sequence, so an endpoint could not simply follow. The terminator
// removed that objection, and position brings a hole of its own the moment stderr exists:
// `cmd 2> file &` is an output and an error stream with no input between them, which no ordered
// list can express without a placeholder nobody would remember to send.
pub const CAP_STDOUT: &[u8] = b"STDOUT";
pub const CAP_STDIN: &[u8] = b"STDIN";
pub const CAP_STDERR: &[u8] = b"STDERR";
pub const CAP_SYSTEM: &[u8] = b"SYSTEM";
pub const CAP_RAM: &[u8] = b"RAM";
pub const CAP_TMP: &[u8] = b"TMP";

// WHAT A BOOTSTRAP ROLE IS, AND WHAT A RECEIVER CAN ACTUALLY CHECK ABOUT ONE.
//
// A service is handed its capabilities as a fixed sequence of tagged messages. Until now each
// receiver read that sequence by hand, and the two ends agreed only because somebody kept them
// agreeing: three programs once read their tags in an order the sender does not use, which made a
// blocking tagged read consume the message that was actually next and then wait forever for one
// nobody sends. It surfaced 170 tests away in an unrelated service.
//
// THE LIMIT OF THIS CHECK IS THE KERNEL'S. From a handle the kernel will say what object type it
// is and what rights it carries. It will NOT say which protocol answers on the far end of a
// channel - that is a declared contract, and no amount of introspection here can stand in for it.
// So this refuses a missing role, a repeated role, a handle of the wrong object type and a handle
// carrying less than the role needs, all before the service reports ready, and it claims nothing
// about what the far end speaks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RoleKind {
	/// One end of a channel pair the supervisor made for this service to serve its clients on.
	ServeRoot,
	/// A duplicate of another service's client end.
	Client,
	/// A fresh connection minted from another service's serve root.
	Factory,
	/// A privileged handle the kernel gave the boot chain, duplicated onward. Its object type
	/// depends on the facility, so this kind fixes neither type nor rights.
	Privilege,
	/// The root-Domain handle: whoever holds it can stop the machine and kill every process on it.
	Power,
	/// The init package, as a read-only memory object.
	Package,
	/// A handle produced by a driver and passed on through DeviceManager.
	Device,
	/// A tagged message carrying bytes and no capability at all.
	Payload,
}

impl RoleKind {
	/// The kernel object type a handle of this kind must be, or `None` when the kind does not fix
	/// one. DERIVED from the kind rather than declared beside it: the same fact written twice is
	/// the fact whose copy goes stale.
	pub const fn object_type(self) -> Option<u64> {
		match self {
			RoleKind::ServeRoot | RoleKind::Client | RoleKind::Factory | RoleKind::Device => Some(OBJECT_TYPE_CHANNEL),
			RoleKind::Package => Some(OBJECT_TYPE_MEMORY_OBJECT),
			RoleKind::Power => Some(OBJECT_TYPE_DOMAIN),
			RoleKind::Privilege | RoleKind::Payload => None,
		}
	}

	/// The MOST a handle of this kind may arrive carrying, or 0 when the kind does not fix a
	/// ceiling.
	///
	/// THIS IS THE HALF THAT CATCHES OVER-GRANTING, and it caught the system as it stood: a fresh
	/// channel end carries `RIGHTS_ALL`, and the supervisor transferred serve roots exactly as the
	/// kernel minted them - so every service was handed MANAGE, DUPLICATE and REVOKE over the
	/// channel its clients reach it on, when serving needs send, receive and wait.
	///
	/// TRANSFER is in every ceiling that has one because a capability that could not be transferred
	/// could not have been delivered at all. It is the one right the delivery itself requires.
	pub const fn maximum_rights(self) -> u32 {
		match self {
			RoleKind::ServeRoot | RoleKind::Client | RoleKind::Factory | RoleKind::Device => RIGHT_SEND | RIGHT_RECEIVE | RIGHT_WAIT | RIGHT_TRANSFER,
			RoleKind::Package => RIGHT_READ | RIGHT_MAP | RIGHT_TRANSFER,
			RoleKind::Power => RIGHT_MANAGE | RIGHT_TRANSFER | RIGHT_DUPLICATE,
			// A privilege handle is whatever the kernel minted for that facility, so there is no
			// one ceiling to state. `Payload` carries nothing at all.
			RoleKind::Privilege | RoleKind::Payload => 0,
		}
	}

	/// The rights a handle of this kind must arrive carrying. A FLOOR, and `maximum_rights` is the
	/// ceiling: between them they say a role arrived with what it needs and nothing more.
	pub const fn required_rights(self) -> u32 {
		match self {
			RoleKind::ServeRoot | RoleKind::Client | RoleKind::Factory | RoleKind::Device => RIGHT_SEND | RIGHT_RECEIVE | RIGHT_WAIT,
			RoleKind::Package => RIGHT_READ | RIGHT_MAP,
			RoleKind::Power => RIGHT_MANAGE,
			RoleKind::Privilege | RoleKind::Payload => 0,
		}
	}
}

/// One capability a service must be handed before it can run.
#[derive(Clone, Copy, Debug)]
pub struct Role {
	pub tag: &'static [u8],
	pub kind: RoleKind,
	/// False for a role whose tag is always sent and whose handle may legitimately be zero - an
	/// absent disk, an absent device. THE TAG STILL ARRIVES; only the capability is missing, and a
	/// receiver that treated the empty tag as an error would refuse to start on a smaller boot.
	pub required: bool,
}

/// Why a bootstrap was refused. Each names the role it was refused over, so the failure report
/// says which one rather than that something was wrong.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RoleError {
	/// The sequence ended, or the peer closed, before this role arrived.
	Missing(&'static [u8]),
	/// The tag that arrived is not the one this position expects. Positional by construction: the
	/// sequence is a contract and a message out of order has already displaced every read after it.
	Unexpected(&'static [u8]),
	/// A required role arrived carrying no capability.
	NoHandle(&'static [u8]),
	/// The handle is not the kernel object type this kind of role is.
	WrongType(&'static [u8]),
	/// The handle carries less than this kind of role needs.
	MissingRights(&'static [u8]),
	/// The handle carries MORE than this kind of role is allowed. Refused rather than trimmed: a
	/// receiver that quietly narrowed what it was handed would hide a sender granting too much,
	/// and the sender is where that has to be fixed.
	TooManyRights(&'static [u8]),
}

impl RoleError {
	pub const fn tag(self) -> &'static [u8] {
		match self {
			RoleError::Missing(tag) | RoleError::Unexpected(tag) | RoleError::NoHandle(tag) | RoleError::WrongType(tag) | RoleError::MissingRights(tag) | RoleError::TooManyRights(tag) => tag,
		}
	}

	/// A PEER THAT CLOSED IS THE ONE CAUSE THAT IS NOT IN THE ROLES. Every other refusal is a sender
	/// that sends the wrong thing, and it sends the same thing the next time.
	pub const fn class(self) -> FailureClass {
		match self {
			RoleError::Missing(_) => FailureClass::Transient,
			_ => FailureClass::Permanent,
		}
	}

	pub const fn reason(self) -> &'static [u8] {
		match self {
			RoleError::Missing(_) => b"role never arrived",
			RoleError::Unexpected(_) => b"a different role arrived in this position",
			RoleError::NoHandle(_) => b"required role carried no capability",
			RoleError::WrongType(_) => b"role carried the wrong kind of object",
			RoleError::MissingRights(_) => b"role carried fewer rights than it needs",
			RoleError::TooManyRights(_) => b"role carried more rights than it is allowed",
		}
	}
}

/// Receive one service's declared roles in order, checking each before the next.
///
/// FAIL-CLOSED, AND IT CLEANS UP AFTER ITSELF. On any refusal every handle taken so far is closed,
/// including the one that caused it: a bootstrap that half-succeeded and left capabilities in a
/// process that then reported failure is a leak with authority in it.
///
/// `into` receives one entry per role, zero where the role legitimately carried none. It must be
/// at least as long as `roles`.
///
/// # Safety
/// `bootstrap` must be a channel this process may receive on.
pub fn receive_roles(bootstrap: u64, roles: &[Role], into: &mut [u64]) -> Result<(), RoleError> {
	let mut buf = [0u8; 128];
	let mut taken = 0usize;
	for (index, role) in roles.iter().enumerate() {
		let (len, handle) = match recv_blocking(bootstrap, &mut buf) {
			Received::Message { len, handle } => (len, handle),
			Received::Closed => {
				close_taken(into, taken);
				return Err(RoleError::Missing(role.tag));
			}
		};
		// The tag is a PREFIX, not the whole message: several roles carry a payload behind it
		// (the package's length, a memory volume's capacity).
		if len < role.tag.len() || &buf[..role.tag.len()] != role.tag {
			if handle != 0 {
				close(handle);
			}
			close_taken(into, taken);
			return Err(RoleError::Unexpected(role.tag));
		}
		if let Err(error) = check_role(role, handle) {
			if handle != 0 {
				close(handle);
			}
			close_taken(into, taken);
			return Err(error);
		}
		into[index] = handle;
		taken = index + 1;
	}
	Ok(())
}

// What the kernel can be asked about one delivered handle.
fn check_role(role: &Role, handle: u64) -> Result<(), RoleError> {
	if handle == 0 {
		// An absent optional role is the ordinary case on a smaller boot, and a payload role never
		// carries a handle at all.
		return if role.required && role.kind != RoleKind::Payload { Err(RoleError::NoHandle(role.tag)) } else { Ok(()) };
	}
	let mut info = ObjectInfo { koid: 0, object_type: 0, rights: 0, generation: 0, size: 0 };
	let read: i64 = unsafe { syscall(SYS_OBJECT_INFO_GET, handle, &mut info as *mut ObjectInfo as u64, core::mem::size_of::<ObjectInfo>() as u64, 0) } as i64;
	if read < 0 {
		return Err(RoleError::WrongType(role.tag));
	}
	if let Some(expected) = role.kind.object_type() {
		if info.object_type != expected {
			return Err(RoleError::WrongType(role.tag));
		}
	}
	let needed = role.kind.required_rights();
	if info.rights & needed != needed {
		return Err(RoleError::MissingRights(role.tag));
	}
	let allowed = role.kind.maximum_rights();
	if allowed != 0 && info.rights & !allowed != 0 {
		return Err(RoleError::TooManyRights(role.tag));
	}
	Ok(())
}

fn close_taken(into: &mut [u64], taken: usize) {
	for slot in into.iter_mut().take(taken) {
		if *slot != 0 {
			close(*slot);
			*slot = 0;
		}
	}
}

// A received bootstrap capability set: every named capability the parent sent
// before READY, taken by name. Whatever the receiver does not take is closed when
// the set drops, so an unused grant never lingers as an open handle.
pub struct CapSet {
	entries: alloc::vec::Vec<(alloc::vec::Vec<u8>, u64)>,
	// The sender finished the set, rather than closing in the middle of it.
	complete: bool,
}

impl CapSet {
	// Take the named capability out of the set: its handle, or 0 when the parent did
	// not send it (or sent it with no handle).
	pub fn take(&mut self, name: &[u8]) -> u64 {
		match self.entries.iter().position(|(n, _)| n == name) {
			Some(i) => self.entries.swap_remove(i).1,
			None => 0,
		}
	}

	// Take a capability the program cannot run without. One missing from a set the sender
	// finished is not going to be in the next one either; one missing because the sender
	// went away may be.
	pub fn require(&mut self, bootstrap: u64, name: &'static [u8]) -> u64 {
		match self.take(name) {
			0 => refuse_role(bootstrap, if self.complete { RoleError::NoHandle(name) } else { RoleError::Missing(name) }),
			handle => handle,
		}
	}
}

impl Drop for CapSet {
	fn drop(&mut self) {
		for &(_, handle) in self.entries.iter() {
			if handle != 0 {
				close(handle);
			}
		}
	}
}

// Receive a parent's whole bootstrap capability set: named capability messages up
// to the READY terminator (or the channel closing). The counterpart of send_ready.
pub fn recv_caps(bootstrap: u64) -> CapSet {
	let mut entries: alloc::vec::Vec<(alloc::vec::Vec<u8>, u64)> = alloc::vec::Vec::new();
	let mut buf: [u8; 64] = [0u8; 64];
	let complete = loop {
		match recv_blocking(bootstrap, &mut buf) {
			Received::Message { len, handle } => {
				let name: &[u8] = &buf[..len];
				if name == BOOTSTRAP_READY {
					break true;
				}
				entries.push((name.to_vec(), handle));
			}
			Received::Closed => break false,
		}
	};
	CapSet { entries, complete }
}

// End a bootstrap capability handshake: the child's recv_caps returns once this
// terminator arrives.
pub fn send_ready(bootstrap: u64) -> bool {
	send_blocking(bootstrap, BOOTSTRAP_READY, 0)
}

// Report a failed bootstrap step and terminate: send its class, the step and the reason
// (see `abi::boot_report`) on the bootstrap channel, then exit. A service calls this in
// place of a bare exit() when something it needs is missing, so the supervisor knows
// whether to start it again and what to say instead of recording a silent peer-close.
pub fn fail_bootstrap(bootstrap: u64, class: FailureClass, step: &[u8], reason: &[u8]) -> ! {
	let mut buf = [0u8; abi::boot_report::FAILURE_BYTES];
	let length = abi::boot_report::write_failure(&mut buf, class, step, reason);
	send_blocking(bootstrap, &buf[..length], 0);
	exit();
}

// Refuse the bootstrap over a role: the class, the step and the reason are the error's own.
pub fn refuse_role(bootstrap: u64, error: RoleError) -> ! {
	fail_bootstrap(bootstrap, error.class(), error.tag(), error.reason())
}

// Receive the message a hand-fed bootstrap expects next and return its handle, which is
// zero where the sender had none to give. A peer that closed and a message that is not
// this one end the bootstrap, each with its own class.
pub fn expect_tagged(bootstrap: u64, buf: &mut [u8], tag: &'static [u8]) -> u64 {
	match recv_blocking(bootstrap, buf) {
		Received::Message { len, handle } if len >= tag.len() && &buf[..tag.len()] == tag => handle,
		Received::Message { handle, .. } => {
			if handle != 0 {
				close(handle);
			}
			refuse_role(bootstrap, RoleError::Unexpected(tag))
		}
		Received::Closed => refuse_role(bootstrap, RoleError::Missing(tag)),
	}
}

// The same for a capability the program cannot run without.
pub fn require_tagged(bootstrap: u64, buf: &mut [u8], tag: &'static [u8]) -> u64 {
	match expect_tagged(bootstrap, buf, tag) {
		0 => refuse_role(bootstrap, RoleError::NoHandle(tag)),
		handle => handle,
	}
}

// Receive one message and, if its payload begins with `tag` and it carried a
// transferred handle, return that handle. None if the channel closed, no handle
// accompanied the message, or the payload did not begin with `tag`. This is the
// "expect a tagged capability over a bootstrap/control channel" handshake the
// programs share (e.g. recv_tagged(bootstrap, &mut buf, b"SERVE")).
pub fn recv_tagged(channel: u64, buf: &mut [u8], tag: &[u8]) -> Option<u64> {
	match recv_blocking(channel, buf) {
		Received::Message { len, handle } if handle != 0 && len >= tag.len() && &buf[..tag.len()] == tag => Some(handle),
		_ => None,
	}
}

// The capability a program was given, from whichever launcher started it.
//
// A launcher may attach one capability to the launch-context message, or send it afterwards under
// a tag, and a program reached by BOTH has to accept either. The net tools are: the shell opens a
// NetworkService client and attaches it, while PermissionManager grants one under `CAP_NETWORK` in
// its own sequence. A tool that waited only for the tag waited forever when the shell started it -
// and since the shell matches its net commands before the governed router, that was every net
// command typed at a prompt. It went unnoticed because the governed path is the one the tests
// cover, and because the manager's startup demonstration runs `ip` that way, so output appears at
// boot regardless.
//
// None when neither arrived, which for these callers is fatal.
pub fn granted_capability(bootstrap: u64, attached: u64, tag: &[u8], buf: &mut [u8]) -> Option<u64> {
	if attached != 0 {
		return Some(attached);
	}
	recv_tagged(bootstrap, buf, tag)
}

// Receive a "PACKAGE" message - the tag, a u64 little-endian byte length, and a
// transferred MemoryObject holding a PKGARCH1 archive - then map the object and
// return its kept handle plus the mapped archive bytes. The archive stays mapped
// for the life of the process (these consumers never unmap it), so the slice is
// handed back with a 'static lifetime. An error says whether the same exchange could end
// differently: a message that is not a well-formed PACKAGE cannot, a sender that closed or
// a mapping that found no room can.
//
// # Safety
// The returned slice is a view over a mapping, given a `'static` lifetime this function cannot
// justify: the caller must keep the returned handle for as long as it reads the archive, and must
// never unmap the object. That is the contract these consumers hold by never unmapping it.
pub unsafe fn recv_package(channel: u64, buf: &mut [u8]) -> Result<(u64, &'static [u8]), (FailureClass, &'static [u8])> {
	match recv_blocking(channel, buf) {
		Received::Message { len, handle } if handle != 0 && len >= 7 + 8 && &buf[..7] == b"PACKAGE" => {
			let length: usize = u64::from_le_bytes([buf[7], buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14]]) as usize;
			let base: u64 = unsafe { map_object(handle) }.ok_or((FailureClass::Transient, &b"init package could not be mapped"[..]))?;
			let archive: &'static [u8] = unsafe { core::slice::from_raw_parts(base as *const u8, length) };
			Ok((handle, archive))
		}
		Received::Message { .. } => Err((FailureClass::Permanent, b"init package not delivered")),
		Received::Closed => Err((FailureClass::Transient, b"the sender closed before the init package")),
	}
}

// Run a service's request/reply loop over `service`: receive each request, hand it
// to `handle_request` (the generated `<iface>::dispatch` shape - request bytes plus
// the transferred handle, a reply buffer plus an out-param for the reply's handle),
// and send back the reply it produced. A zero-length message is the explicit quit
// sentinel; the loop also ends when the client side closes. `request` and `reply`
// are the caller's scratch buffers, whose sizes bound the largest request/reply. A
// request that produces no reply (the closure returns None) is simply not answered -
// which is how a streaming op that replies out of band opts out of the byte reply.
pub fn serve<F>(service: u64, request: &mut [u8], reply: &mut [u8], mut handle_request: F)
where
	F: FnMut(&[u8], &mut wire::Handles, &mut [u8], &mut wire::Handles) -> Option<usize>,
{
	loop {
		// THROUGH THE CAPABILITY-AWARE RECEIVE. See `recv_caps_blocking`: the single-handle
		// syscall takes the first capability and drops the rest, so a client sending stdin,
		// stdout and stderr had two destroyed before dispatch was reached.
		match recv_caps_blocking(service, request) {
			ReceivedCaps::Message { len, .. } if len == 0 => break,
			ReceivedCaps::Message { len, mut handles } => {
				// the reserved heartbeat probe: answer it uniformly without invoking the
				// typed dispatch, so the supervisor's watchdog can prove this service is
				// still responsive (a service wedged inside a request never returns here
				// to answer, so the probe times out - that is how a hang is detected).
				if len >= 2 && u16::from_le_bytes([request[0], request[1]]) == HEARTBEAT_OP {
					send_blocking(service, b"PONG", 0);
					continue;
				}
				let mut reply_handles = wire::Handles::new();
				if let Some(n) = handle_request(&request[..len], &mut handles, reply, &mut reply_handles) {
					if !send_caps_blocking(service, &reply[..n], reply_handles.as_slice()) {
						for &leftover in reply_handles.as_slice() {
							close(leftover);
						}
					}
				} else {
					for &leftover in reply_handles.as_slice() {
						close(leftover);
					}
				}
				for &unclaimed in handles.as_slice() {
					if unclaimed != 0 {
						close(unclaimed);
					}
				}
			}
			ReceivedCaps::Closed => break,
		}
	}
}

// The reserved control opcode the supervisor (ServiceManager) sends over a service's
// channel to probe its liveness: serve / serve_multi answer it with a fixed b"PONG"
// WITHOUT invoking the typed dispatch, so every service answers a heartbeat uniformly.
// A service wedged inside a request never returns to its serve loop to answer, so the
// probe times out - the watchdog's hung (alive-but-unresponsive) detection. No typed
// interface uses opcode 0xfffe, so it never collides with a real request.

// The reserved control opcode a holder of a multi-client service's channel sends to
// mint its own independent client connection (the generic equivalent of
// NetworkService's typed `open`). `serve_multi` intercepts it before the typed
// dispatch and replies with a fresh client endpoint; the matching service endpoint
// joins its wait set. No typed interface uses opcode 0xffff, so it never collides
// with a real request.

// Multi-client serve loop: like `serve`, but multiplexes a growing set of client
// channels (starting with `root`) with `wait_any`, so several independent clients
// share one service while each keeps its own request/reply stream. A `CONNECT_OP`
// request mints a fresh channel pair, keeps the service end in the set, and replies
// with the client end (so a holder of any channel here can spawn another connection);
// every other request is passed to `handle_request` - the generated `<iface>::dispatch`
// shape, plus the channel it arrived on as the first argument (for ops that stream
// out of band on that connection). A sub-client channel closing (or sending the empty
// quit sentinel) is dropped from the set; the loop ends when the root closes.
pub fn serve_multi<F>(root: u64, request: &mut [u8], reply: &mut [u8], handle_request: F)
where
	F: FnMut(u64, &[u8], &mut wire::Handles, &mut [u8], &mut wire::Handles) -> Option<usize>,
{
	serve_multi_seeded(root, &[], request, reply, handle_request);
}

// Like `serve_multi`, but pre-seeds the client set with `seed` channels - service ends the
// server already holds connections to (a self-connection a manager mints to a copy of itself,
// for instance), served exactly like ones minted on demand via `CONNECT_OP`. As with any
// sub-client, a seed channel closing (or sending the empty quit sentinel) is simply dropped
// from the set; only `root` closing ends the service.
pub fn serve_multi_seeded<F>(root: u64, seed: &[u64], request: &mut [u8], reply: &mut [u8], handle_request: F)
where
	F: FnMut(u64, &[u8], &mut wire::Handles, &mut [u8], &mut wire::Handles) -> Option<usize>,
{
	serve_multi_ticked(root, seed, 0, request, reply, handle_request);
}

// Like `serve_multi_seeded`, but with `period` non-zero the loop also wakes every
// `period` ticks even when no request arrives, calling the handler with chan = 0
// and an empty request - a housekeeping tick a service flushes batched state on
// (LogService's on-disk journal). The wake is a WAIT_PERIODIC deadline, so it
// never counts as pending progress for the scheduler's boot driver.
pub fn serve_multi_ticked<F>(root: u64, seed: &[u64], period: u64, request: &mut [u8], reply: &mut [u8], mut handle_request: F)
where
	F: FnMut(u64, &[u8], &mut wire::Handles, &mut [u8], &mut wire::Handles) -> Option<usize>,
{
	let mut chans: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
	chans.push(root);
	chans.extend_from_slice(seed);
	while !chans.is_empty() {
		let ready: i64 = if period != 0 { wait_any_periodic(&chans, clock() + period) } else { wait_any(&chans, 0) };
		if ready < 0 {
			if ready == ERR_TIMED_OUT && period != 0 {
				// the housekeeping tick: no channel is ready, let the handler flush.
				let mut reply_handles = wire::Handles::new();
				let mut handles = wire::Handles::new();
				let _ = handle_request(0, &[], &mut handles, reply, &mut reply_handles);
			}
			continue;
		}
		let idx: usize = ready as usize;
		let chan: u64 = chans[idx];
		// The capability-aware receive here too - `serve_multi_ticked` had the same defect as
		// `serve`, and for the same reason: `SYS_CHANNEL_RECV` keeps one and drops the rest.
		match recv_caps_blocking(chan, request) {
			// the empty quit sentinel: the root ends the service, a sub-client drops.
			ReceivedCaps::Message { len, .. } if len == 0 => {
				if idx == 0 {
					break;
				}
				announce_disconnect(chan, request, reply, &mut handle_request);
				close(chan);
				chans.swap_remove(idx);
			}
			ReceivedCaps::Message { len, mut handles } => {
				if len >= 2 && u16::from_le_bytes([request[0], request[1]]) == HEARTBEAT_OP {
					// the reserved heartbeat probe: answer uniformly, like serve (above).
					send_blocking(chan, b"PONG", 0);
				} else if len >= 2 && u16::from_le_bytes([request[0], request[1]]) == CONNECT_OP {
					// mint a fresh independent client connection for the caller.
					match channel() {
						Some((mine, theirs)) => {
							chans.push(mine);
							send_blocking(chan, &[], theirs);
						}
						None => {
							send_blocking(chan, &[], 0);
						}
					}
				} else {
					let mut reply_handles = wire::Handles::new();
					// The request's capabilities go in as a list and whatever the dispatch
					// did NOT consume comes back in the same one, so a capability the
					// schema never accounted for is closed here instead of leaking.
					if let Some(n) = handle_request(chan, &request[..len], &mut handles, reply, &mut reply_handles) {
						if !send_caps_blocking(chan, &reply[..n], reply_handles.as_slice()) {
							for &leftover in reply_handles.as_slice() {
								close(leftover);
							}
						}
					} else {
						for &leftover in reply_handles.as_slice() {
							close(leftover);
						}
					}
					for &unclaimed in handles.as_slice() {
						if unclaimed != 0 {
							close(unclaimed);
						}
					}
				}
			}
			ReceivedCaps::Closed => {
				if idx == 0 {
					break;
				}
				announce_disconnect(chan, request, reply, &mut handle_request);
				close(chan);
				chans.swap_remove(idx);
			}
		}
	}
}

// SERVE SEVERAL ROOTS FROM ONE LOOP, telling the handler which root each request's connection descends from: a
// service whose authority differs by the root a client reached it through - ProcessService's supervisor root beside its
// client root - learns it from `origin`, the index into `roots` a `CONNECT` was minted under. The FIRST root closing
// ends the service; any other closing is dropped with the connections it minted left serving.
pub fn serve_multi_rooted<F>(roots: &[u64], request: &mut [u8], reply: &mut [u8], mut handle_request: F)
where
	F: FnMut(usize, u64, &[u8], &mut wire::Handles, &mut [u8], &mut wire::Handles) -> Option<usize>,
{
	let mut chans: alloc::vec::Vec<u64> = roots.to_vec();
	let mut origins: alloc::vec::Vec<usize> = (0..roots.len()).collect();
	let is_root = |chan: u64| roots.contains(&chan);
	while !chans.is_empty() {
		let ready: i64 = wait_any(&chans, 0);
		if ready < 0 {
			continue;
		}
		let idx: usize = ready as usize;
		let (chan, origin): (u64, usize) = (chans[idx], origins[idx]);
		let closed: bool = match recv_caps_blocking(chan, request) {
			ReceivedCaps::Message { len, .. } if len == 0 => true,
			ReceivedCaps::Message { len, mut handles } => {
				if len >= 2 && u16::from_le_bytes([request[0], request[1]]) == HEARTBEAT_OP {
					send_blocking(chan, b"PONG", 0);
				} else if len >= 2 && u16::from_le_bytes([request[0], request[1]]) == CONNECT_OP {
					match channel() {
						Some((mine, theirs)) => {
							chans.push(mine);
							origins.push(origin);
							send_blocking(chan, &[], theirs);
						}
						None => {
							send_blocking(chan, &[], 0);
						}
					}
				} else {
					let mut reply_handles = wire::Handles::new();
					if let Some(n) = handle_request(origin, chan, &request[..len], &mut handles, reply, &mut reply_handles) {
						if !send_caps_blocking(chan, &reply[..n], reply_handles.as_slice()) {
							for &leftover in reply_handles.as_slice() {
								close(leftover);
							}
						}
					} else {
						for &leftover in reply_handles.as_slice() {
							close(leftover);
						}
					}
					for &unclaimed in handles.as_slice() {
						if unclaimed != 0 {
							close(unclaimed);
						}
					}
				}
				false
			}
			ReceivedCaps::Closed => true,
		};
		if !closed {
			continue;
		}
		if chan == roots[0] {
			break;
		}
		if !is_root(chan) {
			let mut disconnect = |c: u64, r: &[u8], h: &mut wire::Handles, o: &mut [u8], rh: &mut wire::Handles| handle_request(origin, c, r, h, o, rh);
			announce_disconnect(chan, request, reply, &mut disconnect);
		}
		close(chan);
		chans.swap_remove(idx);
		origins.swap_remove(idx);
	}
}

// Tell the handler that `chan`'s client is gone, before the channel is closed (IDL-001).
//
// A service that keeps per-client state - a prepared launch, a lease, a scope - could not learn
// that a client had left: `serve_multi` closed the channel and dropped it from the set, and the
// handler was never called again for it. What that state was holding stayed held, and for a
// prepared launch that means a process loaded, stopped, and never released or torn down.
//
// Synthesised as a REQUEST with the reserved `DISCONNECT_OP`, rather than as a second closure,
// because the handler owns the service's state mutably and two closures cannot both borrow it.
// Any reply is discarded: the channel is already gone.
fn announce_disconnect<F>(chan: u64, request: &mut [u8], reply: &mut [u8], handle_request: &mut F)
where
	F: FnMut(u64, &[u8], &mut wire::Handles, &mut [u8], &mut wire::Handles) -> Option<usize>,
{
	if request.len() < 2 {
		return;
	}
	request[..2].copy_from_slice(&DISCONNECT_OP.to_le_bytes());
	let mut handles = wire::Handles::new();
	let mut reply_handles = wire::Handles::new();
	let _ = handle_request(chan, &request[..2], &mut handles, reply, &mut reply_handles);
	for &leftover in reply_handles.as_slice() {
		if leftover != 0 {
			close(leftover);
		}
	}
}

// Probe a service for liveness over `channel` (a connection the supervisor holds to
// it): send the reserved heartbeat opcode and wait up to `deadline` (absolute ticks,
// 0 = forever) for the pong. Returns true if the service answered in time (alive and
// responsive), false on a timeout (hung) or a closed channel. The watchdog's
// hung-detection: a service wedged inside a request never returns to answer the probe.
pub fn heartbeat(channel: u64, deadline: u64) -> bool {
	let req: [u8; 2] = HEARTBEAT_OP.to_le_bytes();
	if !send_blocking(channel, &req, 0) {
		return false;
	}
	if wait(channel, deadline) != 0 {
		return false;
	}
	let mut buf: [u8; 8] = [0u8; 8];
	matches!(try_recv(channel, &mut buf), Polled::Message { .. })
}

// Mint an independent client connection to a multi-client service reachable on
// `factory` (a channel served by `serve_multi`): send the reserved connect request
// and return the fresh client channel the service handed back, or None on failure.
pub fn service_connect(factory: u64) -> Option<u64> {
	let req: [u8; 2] = CONNECT_OP.to_le_bytes();
	if !send_blocking(factory, &req, 0) {
		return None;
	}
	let mut buf: [u8; 16] = [0u8; 16];
	match recv_blocking(factory, &mut buf) {
		Received::Message { handle, .. } if handle != 0 => Some(handle),
		_ => None,
	}
}

// The reserved broker opcode a component sends over its (kept-alive) bootstrap
// channel to (re-)resolve a named service capability: `RESOLVE_OP` + the capability
// tag (e.g. CAP_CONFIG). ServiceManager - the broker, the one process that spawns
// every service, holds its factory root, and runs the restart ladder - answers with
// a fresh client channel to the CURRENT live instance, minted through the service's
// CONNECT_OP factory. The request is answered only if the requester's manifest
// grants that name (the capability discipline enforced on every connect, not just
// once at spawn); an un-granted name gets b"DENIED", a service that is gone for
// good (stopped, or its restart budget spent) gets b"DOWN". A resolve aimed at a
// service the broker is currently restarting is simply answered late (the broker
// is single-threaded), so a client experiences the crash as latency, not an error.
// This is the durable-name / disposable-channel pattern (Fuchsia routing, Genode
// sessions, Minix reincarnation): the client's lasting reference is the NAME.
// No typed interface uses opcode 0xfffd, so it never collides with a real request.

// A managed service announces a CLEAN exit to the supervisor by sending `GOODBYE_OP`
// on its bootstrap / report channel just before it exits, so the supervisor records a
// deliberate stop instead of reading the channel's peer-close as a crash. Only the
// interactive shell exits at runtime (a logout); every other service is meant to stand
// for the life of the system, so a bare peer-close from one of them stays a crash.
// No typed interface uses opcode 0xfffc, so it never collides with a real request.

// Announce a clean exit on `channel` (the bootstrap / report channel the supervisor
// watches). Call it right before `exit()` so a logout reads as a deliberate stop.
pub fn announce_exit(channel: u64) {
	send_blocking(channel, &GOODBYE_OP.to_le_bytes(), 0);
}

// Re-resolve a named service capability over the broker (bootstrap) channel:
// send `RESOLVE_OP` + `name` and block for the broker's answer. Returns the fresh
// client channel to the current live instance, or None when the broker denies the
// name, the service is gone for good, or the broker itself is gone.
#[unsafe(no_mangle)]
// Image-internal transport boundary consumed by ipc-client.lslib.
pub fn resolve(broker: u64, name: &[u8]) -> Option<u64> {
	let mut req: alloc::vec::Vec<u8> = alloc::vec::Vec::with_capacity(2 + name.len());
	req.extend_from_slice(&RESOLVE_OP.to_le_bytes());
	req.extend_from_slice(name);
	if !send_blocking(broker, &req, 0) {
		return None;
	}
	let mut buf: [u8; 32] = [0u8; 32];
	match recv_blocking(broker, &mut buf) {
		Received::Message { handle, .. } if handle != 0 => Some(handle),
		_ => None,
	}
}

// Mint a fresh sub-connection from the factory `*held` (a connection to a
// serve_multi service), re-resolving `name` over the broker when the factory is
// dead - its service crashed and was restarted, so the broker answers with a
// connection to the live instance, which replaces `*held`. The pattern every
// standing holder of a restartable service's factory shares (PermissionManager's
// grants, ConsoleService's per-VT connections). None when the mint fails and the
// broker cannot provide a live replacement.
pub fn connect_or_resolve(held: &mut u64, broker: u64, name: &[u8]) -> Option<u64> {
	if let Some(minted) = service_connect(*held) {
		return Some(minted);
	}
	let fresh: u64 = resolve(broker, name)?;
	if *held != 0 {
		close(*held);
	}
	*held = fresh;
	service_connect(*held)
}

// Close `handle`, releasing the object reference it names. A no-op-safe wrapper
// over the close syscall (the kernel ignores an unknown handle), so callers need
// not repeat the raw syscall.
pub fn close(handle: u64) {
	unsafe {
		syscall(SYS_HANDLE_CLOSE, handle, 0, 0, 0);
	}
}

// Create a memory object of `size` bytes (a shared buffer), returning its handle or
// a negative error. Map it with `map_object` to fill or read its bytes; transfer the
// handle to hand the buffer to another process zero-copy.
pub fn memory_object_create(size: u64) -> i64 {
	unsafe { syscall(SYS_MEMORY_OBJECT_CREATE, size, 0, 0, 0) as i64 }
}

// Map the object behind `handle` into our address space (the kernel picks the
// virtual base), returning that base, or None on failure.
//
// # Safety
// The returned base is a mapping of the whole object; the caller may read and write it only
// while the mapping is live, and must not use it after `unmap_object` for the same handle.
pub unsafe fn map_object(handle: u64) -> Option<u64> {
	unsafe {
		let base: u64 = syscall(SYS_MEMORY_MAP, handle, 0, 0, 0);
		if sys_is_err(base) { None } else { Some(base) }
	}
}

// Unmap the object behind `handle` from our address space.
//
// SAFE, AND THE PAIRING IS WHY. This ends a mapping `map_object` began, so an address that call
// handed out is dangling afterwards - but reaching through such an address is itself an `unsafe`
// dereference, and that block is where the obligation already sits. Nothing safe can be made to
// misbehave by this call alone, which is the test.
pub fn unmap_object(handle: u64) {
	unsafe {
		syscall(SYS_MEMORY_UNMAP, handle, 0, 0, 0);
	}
}

// Read a shared buffer capability into `dst`: map the object behind `file`, copy up
// to `dst.len()` of its `size` bytes into `dst`, then unmap and close it. Returns
// the number of bytes copied, or None if the mapping fails (the handle is still
// closed). The canonical "consume a handed-back file handle" path.
pub fn read_into(file: u64, size: u64, dst: &mut [u8]) -> Option<usize> {
	unsafe {
		let mapped: u64 = match map_object(file) {
			Some(base) => base,
			None => {
				close(file);
				return None;
			}
		};
		let n: usize = (size as usize).min(dst.len());
		core::ptr::copy_nonoverlapping(mapped as *const u8, dst.as_mut_ptr(), n);
		unmap_object(file);
		close(file);
		Some(n)
	}
}

// Read the monotonic clock (LAPIC ticks since boot), used to timestamp records.
pub fn clock() -> u64 {
	unsafe { syscall(SYS_CLOCK_GET, 0, 0, 0, 0) }
}

// Read the hardware real-time clock as a Unix timestamp (seconds since the epoch,
// UTC), or 0 if the RTC reports an implausible date. The wall-clock policy
// (NTP discipline, the monotonic combination) lives in the userspace TimeService.
pub fn clock_rtc() -> u64 {
	unsafe { syscall(SYS_CLOCK_RTC, 0, 0, 0, 0) }
}

// Read the monotonic clock in nanoseconds since boot (the calibrated TSC), for
// measuring latencies finer than a `clock()` tick - an IPC round-trip, a ping RTT.
pub fn clock_ns() -> u64 {
	unsafe { syscall(SYS_CLOCK_MONO_NS, 0, 0, 0, 0) }
}

// THE BOOT-TIME CLOCK: nanoseconds since boot, every sleep included - the monotonic clock above excludes them. Read-only,
// with no timers on it: a wall clock counted forward across a sleep counts on this one.
pub fn clock_boot_ns() -> u64 {
	unsafe { syscall(SYS_CLOCK_BOOT_NS, 0, 0, 0, 0) }
}

// THE WALL CLOCK HANDED TO THE KERNEL, for a machine whose kernel reads no RTC of its own: `privilege` is the
// ClockSource one DeviceManager hands the clock's driver. Zero, or a negative error.
pub fn clock_base(privilege: u64, unix_seconds: u64) -> i64 {
	unsafe { syscall(SYS_CLOCK_BASE, privilege, unix_seconds, 0, 0) as i64 }
}

// WHAT THIS MACHINE'S SLEEP ENTRY WOULD TAKE: `1 << SLEEP_STATE_x` per state, and the fixed-button bits.
pub fn sleep_states() -> u64 {
	unsafe { syscall(SYS_SLEEP_STATES, 0, 0, 0, 0) }
}

// MARK THE INTERRUPT THIS DRIVER HOLDS AS A WAKE SOURCE, or unmark it: a suspend to idle leaves it live, and it wakes the
// machine. Done in a `SUSPEND` step asked to arm wake, undone at the resume. Zero, or a negative error.
pub fn interrupt_wake(interrupt: u64, on: bool) -> i64 {
	unsafe { syscall(SYS_INTERRUPT_WAKE, interrupt, u64::from(on), 0, 0) as i64 }
}

// ------------------------------------------------------------------ hibernation - see `abi::SYS_SNAPSHOT_INFO`

// THE SNAPSHOT HELD, described. Zero, or a negative error (`ERR_INVALID` when none is held).
pub fn snapshot_info(privilege: u64, info: &mut SnapshotInfo) -> i64 {
	unsafe { syscall(SYS_SNAPSHOT_INFO, privilege, info as *mut SnapshotInfo as u64, 0, 0) as i64 }
}

// PAGES [first, first + count) OF THE SNAPSHOT into `buffer`: `count` physical addresses, then `count` pages. `buffer`
// holds at least `count * (8 + 4096)` bytes. Zero, or a negative error.
pub fn snapshot_read(privilege: u64, first: u64, count: u64, buffer: &mut [u8]) -> i64 {
	if (buffer.len() as u64) < count.saturating_mul(8 + 4096) {
		return ERR_INVALID;
	}
	unsafe { syscall(SYS_SNAPSHOT_READ, privilege, first, count, buffer.as_mut_ptr() as u64) as i64 }
}

// THE SNAPSHOT'S COPIES GIVEN BACK: 1 when one was held, 0 when none was.
pub fn snapshot_release(privilege: u64) -> i64 {
	unsafe { syscall(SYS_SNAPSHOT_RELEASE, privilege, 0, 0, 0) as i64 }
}

// A RESTORE BEGUN: the image's pages go to `frames`, and the kernel resumes with `context`. Zero, or a negative error.
pub fn restore_begin(privilege: u64, frames: &[u64], context: &[u8; SNAPSHOT_CONTEXT]) -> i64 {
	unsafe { syscall(SYS_RESTORE_BEGIN, privilege, frames.as_ptr() as u64, frames.len() as u64, context.as_ptr() as u64) as i64 }
}

// PAGES [first, first + pages.len() / 4096) OF A RESTORE written. Zero, or a negative error.
pub fn restore_write(privilege: u64, first: u64, pages: &[u8]) -> i64 {
	if pages.is_empty() || pages.len() % 4096 != 0 {
		return ERR_INVALID;
	}
	unsafe { syscall(SYS_RESTORE_WRITE, privilege, first, (pages.len() / 4096) as u64, pages.as_ptr() as u64) as i64 }
}

// THE WHOLE-MEMORY REPLACEMENT: never returns when it happens - a negative error when it cannot. With `abandon`, the
// restore dropped instead: 1 when one was held.
pub fn restore_commit(privilege: u64, abandon: bool) -> i64 {
	unsafe { syscall(SYS_RESTORE_COMMIT, privilege, u64::from(abandon), 0, 0) as i64 }
}

// THE DIGESTS AN IMAGE IS CHECKED AGAINST: this system image's and this hardware's.
pub fn system_fingerprint() -> Option<SystemFingerprint> {
	let mut fingerprint = SystemFingerprint::default();
	let answer = unsafe { syscall(SYS_SYSTEM_FINGERPRINT, &mut fingerprint as *mut SystemFingerprint as u64, 0, 0, 0) as i64 };
	(answer == 0).then_some(fingerprint)
}

// Fill `bytes` with kernel-provided randomness, returning how many bytes were written. Used
// where a value has to differ per boot and not be guessable - a handshake that proves which
// boot answered it, rather than one any earlier transcript could replay.
pub fn random_get(bytes: &mut [u8]) -> usize {
	let written: i64 = unsafe { syscall(SYS_RANDOM_GET, bytes.as_mut_ptr() as u64, bytes.len() as u64, 0, 0) as i64 };
	if written > 0 { written as usize } else { 0 }
}

// Random bytes that are NOT cryptographic, asked for by that name.
//
// Use this for anything that wants to be DISTINGUISHABLE rather than secret - a boot identifier, a
// jitter, a hash seed. It always answers, from a clock-seeded formula, on every machine.
//
// `random_get` is the other one, and it REFUSES on a machine with no hardware source rather than
// quietly handing this back under a name that promises a key. Two of this system's three
// architectures have no such source today, so that refusal is the ordinary case rather than the
// exotic one, and a caller that must have a secret has to be able to see it.
pub fn random_insecure(bytes: &mut [u8]) -> usize {
	let written: i64 = unsafe { syscall(SYS_RANDOM_INSECURE, bytes.as_mut_ptr() as u64, bytes.len() as u64, 0, 0) as i64 };
	if written > 0 { written as usize } else { 0 }
}

// Read the boot profile's name into `name`, returning the bytes written, or 0 when this boot
// named none. A development-only facility asks this rather than inferring the profile from
// THIS BOOT'S IDENTITY, for anything that has to say which boot an event came from.
//
// The kernel owns it, so it survives the first userspace process being replaced - which is the one
// event it exists to outlast. Never zero: zero means "no boot id", which is what a caller on an
// older kernel gets.
#[inline(always)]
pub fn boot_id() -> u64 {
	let value: i64 = unsafe { syscall(SYS_BOOT_ID, 0, 0, 0, 0) } as i64;
	if value < 0 { 0 } else { value as u64 }
}

// what happens to be attached.
pub fn boot_profile(name: &mut [u8]) -> usize {
	let written: i64 = unsafe { syscall(SYS_BOOT_PROFILE, name.as_mut_ptr() as u64, name.len() as u64, 0, 0) as i64 };
	if written > 0 { written as usize } else { 0 }
}

// The words the harness named for this boot's drill, as many as fit: how many bytes they are, and 0 on any boot but a
// development build's that was given some.
pub fn boot_drill(words: &mut [u8]) -> usize {
	let written: i64 = unsafe { syscall(SYS_BOOT_PROFILE, words.as_mut_ptr() as u64, words.len() as u64, BOOT_PROFILE_DRILL, 0) as i64 };
	if written > 0 { written as usize } else { 0 }
}

// Read the online CPU set: fills `ids` with one LAPIC id per core (as many as fit)
// and returns the core count. A free syscall feeding the `lscpu` inventory command.
pub fn cpu_info(ids: &mut [u64]) -> i64 {
	unsafe { syscall(SYS_CPU_INFO, ids.as_mut_ptr() as u64, ids.len() as u64 * 8, 0, 0) as i64 }
}

// Read the CPU model / brand string into `buf`, returning the byte length written
// (as many bytes as fit). A free syscall feeding the `lscpu` model field.
pub fn cpu_name(buf: &mut [u8]) -> i64 {
	unsafe { syscall(SYS_CPU_NAME, buf.as_mut_ptr() as u64, buf.len() as u64, 0, 0) as i64 }
}

// Read the physical-memory and kernel-heap totals into `stats`. A free syscall
// feeding the `free` inventory command.
// SEED THE MACHINE'S ENTROPY POOL FROM AN ENTROPY DEVICE.
//
// `device` is the DeviceMemory capability of the function these bytes came from, and it is the whole
// authority: the kernel checks it against the CURRENT claim on a device whose type is the entropy
// device's, so a capability from a binding that is over - or for some other device - seeds nothing.
//
// Answers the number of BITS credited, which is smaller than the number of bits handed over and is
// often zero. The caller does not get to say what its bytes are worth; that division is what stops a
// driver seeding a machine to "fully seeded" with a constant.
pub fn entropy_add(device: u64, bytes: &[u8]) -> i64 {
	unsafe { syscall(SYS_ENTROPY_ADD, device, bytes.as_ptr() as u64, bytes.len() as u64, 0) as i64 }
}

// What the pool holds and where it came from. Counts and provenance; no verdict - see `EntropyHealth`.
pub fn entropy_health(health: &mut EntropyHealth) -> i64 {
	unsafe { syscall(SYS_ENTROPY_HEALTH, health as *mut EntropyHealth as u64, 0, 0, 0) as i64 }
}

pub fn memory_stats(stats: &mut MemoryStats) -> i64 {
	unsafe { syscall(SYS_MEMORY_STATS, stats as *mut MemoryStats as u64, core::mem::size_of::<MemoryStats>() as u64, 0, 0) as i64 }
}

// Read the boot memory-map region at `index` into `region`, returning the region
// count (negative past the end). A free syscall feeding the `lsmem` command.
//
// # Safety
// The region this fills in names PHYSICAL memory. It is a description, and the caller may only
// map or hand a span on to a device after checking it against what it actually owns.
pub unsafe fn memmap_get(index: u64, region: &mut MemmapRegion) -> i64 {
	unsafe { syscall(SYS_MEMMAP_GET, index, region as *mut MemmapRegion as u64, core::mem::size_of::<MemmapRegion>() as u64, 0) as i64 }
}

// Read the device-interrupt vector state at `index` into `info`, returning the
// vector count (negative past the end). A free syscall feeding the `lsirq` command.
pub fn irq_info(index: u64, info: &mut IrqInfo) -> i64 {
	unsafe { syscall(SYS_IRQ_INFO, index, info as *mut IrqInfo as u64, core::mem::size_of::<IrqInfo>() as u64, 0) as i64 }
}

// Read core `index`'s idle record into `info`, returning the core count (negative past the end). A free
// syscall feeding the System Graph's per-core rows.
pub fn cpu_idle_info(index: u64, info: &mut CpuIdleInfo) -> i64 {
	unsafe { syscall(SYS_CPU_IDLE_INFO, index, info as *mut CpuIdleInfo as u64, core::mem::size_of::<CpuIdleInfo>() as u64, 0) as i64 }
}

// Read the retained PCI function at `index` into `info`, returning the function
// count (negative past the end). A free syscall feeding the `lspci` command.
pub fn pci_info(index: u64, info: &mut PciInfo) -> i64 {
	unsafe { syscall(SYS_PCI_INFO, index, info as *mut PciInfo as u64, core::mem::size_of::<PciInfo>() as u64, 0) as i64 }
}

// Arm this process to catch Ctrl+C (SIG_INT): once armed, an interrupt sets a pending
// flag `interrupted()` polls instead of terminating us, so a long-running tool can
// stop cleanly and print a summary. Ctrl+\ (SIG_TERM) still force-quits.
pub fn catch_interrupt() {
	unsafe {
		syscall(SYS_SIGNAL_CATCH, SIG_INT, 0, 0, 0);
	}
}

// Poll and clear a pending caught interrupt (Ctrl+C): true if one arrived since the
// last call. Only meaningful after `catch_interrupt()` has armed the process.
pub fn interrupted() -> bool {
	unsafe { syscall(SYS_SIGNAL_TAKE, SIG_INT, 0, 0, 0) != 0 }
}

// Duplicate `handle` into a new handle carrying `rights` (a subset of the
// original's). Returns the new handle, or a negative error.
pub fn duplicate(handle: u64, rights: u32) -> i64 {
	unsafe { syscall(SYS_HANDLE_DUPLICATE, handle, rights as u64, 0, 0) as i64 }
}

// Introspect the object behind `handle`: its koid, stable type code (Process = 1,
// ...), the rights the handle confers, its generation, and its byte size for
// memory-backed objects. Returns None if the handle is unknown.
pub fn object_info(handle: u64) -> Option<ObjectInfo> {
	unsafe {
		let mut info: ObjectInfo = ObjectInfo { koid: 0, object_type: 0, rights: 0, generation: 0, size: 0 };
		let size: u64 = core::mem::size_of::<ObjectInfo>() as u64;
		let ok: i64 = syscall(SYS_OBJECT_INFO_GET, handle, &mut info as *mut ObjectInfo as u64, size, 0) as i64;
		if ok == 1 { Some(info) } else { None }
	}
}

// THE RIGHTS AND TYPE BEHIND A HANDLE, AS ONE EXPORTED SYMBOL (IDL-004).
//
// The generated server dispatch has to be able to refuse a handle that does not carry the authority
// its schema declares, and it lives in `wire`, which depends on `abi` alone - no syscall wrapper, and
// deliberately so, since the codec is also linked where a syscall would be wrong. So the runtime
// publishes the one question the codec needs to ask, the same way the channel stubs publish theirs.
//
// Packed rather than a struct: `rights` in the low 32 bits and the stable object-type code in the
// high 32, so the codec can check both without a repr contract of its own. All ones means the handle
// is unknown, which is refused for the same reason as insufficient rights.
#[unsafe(no_mangle)]
pub extern "C" fn liber_handle_authority(handle: u64) -> u64 {
	match object_info(handle) {
		Some(info) => (info.object_type << 32) | u64::from(info.rights),
		None => u64::MAX,
	}
}

// And the release a refusal owes: a generated guard that refused a handle closes it here, so the
// capability a caller believes was rejected is not sitting in the service's table until the
// service exits.
#[unsafe(no_mangle)]
pub extern "C" fn liber_handle_release(handle: u64) {
	close(handle)
}

// Read the live per-process counters and state behind a Process `handle` (the IPC
// volume it has done, the handles and user memory it holds, and its liveness). The
// handle must carry RIGHT_READ. Returns None if the handle is unknown or not a
// process; the SystemGraphService uses this to build the live observability graph
// from the process handles it holds for each component.
pub fn process_stats(handle: u64) -> Option<ProcessStats> {
	unsafe {
		let mut stats: ProcessStats = ProcessStats { messages_sent: 0, messages_received: 0, handle_count: 0, memory_bytes: 0, state: 0, completion: 0, completion_valid: 0 };
		let size: u64 = core::mem::size_of::<ProcessStats>() as u64;
		let ok: i64 = syscall(SYS_PROCESS_STATS_GET, handle, &mut stats as *mut ProcessStats as u64, size, 0) as i64;
		if ok == 1 { Some(stats) } else { None }
	}
}

// The number of devices the kernel discovered at boot.
pub fn device_count() -> u64 {
	unsafe { syscall(SYS_DEVICE_COUNT, 0, 0, 0, 0) }
}

// Read the DeviceInfo for device `index` (its virtio type and MMIO struct
// offsets). Returns true on success, false for an out-of-range index.
pub fn device_info(index: u64, info: &mut DeviceInfo) -> bool {
	unsafe { syscall(SYS_DEVICE_INFO, index, info as *mut DeviceInfo as u64, core::mem::size_of::<DeviceInfo>() as u64, 0) as i64 == 0 }
}

// Acquire a DeviceMemory capability for device `index`'s MMIO BAR, returning the
// handle, or a negative error. The driver maps it with device_memory_map.
// A wait set the kernel keeps: the objects are registered once and waited on many times.
//
// `wait_any` hands the kernel a fresh array on every call, so it registers a waiter on every handle
// in it and takes them all out again - once per pass, for as long as the service runs. The cost of
// one pass grows with how many peers a service listens to, which is why StorageService's client
// ceiling was set where the service is still brisk rather than where a handle table runs out.
pub fn waitset_create() -> i64 {
	unsafe { syscall(SYS_WAITSET_CREATE, 0, 0, 0, 0) as i64 }
}

// Add an object to the set. Needs WAIT on the object and MANAGE on the set.
// Add an object to the set. Answers the member's KOID - which is what `waitset_wait` will report
// when it becomes ready - so a caller learns it at the moment it joins rather than paying
// `SYS_OBJECT_INFO_GET` per member to find out.
pub fn waitset_add(set: u64, object: u64) -> i64 {
	unsafe { syscall(SYS_WAITSET_ADD, set, object, 0, 0) as i64 }
}

// Take a member out of the set, BY KOID - the number `waitset_add` returned and `waitset_wait`
// answers with. A member whose peer has closed does NOT leave by itself: it becomes ready and says
// so, and this is how a caller retires it once it has dealt with that.
//
// It used to take the object's handle, which meant a caller had to still hold the handle to leave -
// and the natural thing to do with a dead peer is close it. Closing first left the member behind,
// and a closed peer is permanently readable, so the set woke on it forever. Taking the koid makes
// that ordering impossible to get wrong rather than merely documented.
pub fn waitset_remove(set: u64, koid: u64) -> i64 {
	unsafe { syscall(SYS_WAITSET_REMOVE, set, koid, 0, 0) as i64 }
}

// Block until any member is ready, returning its KOID.
//
// Not its index. An index only means something to a caller keeping a list in exactly the kernel's
// order, and a service's client table does not: it uses `swap_remove`, which permutes. That
// mismatch is what forced the first migration attempt to reconcile membership every pass instead of
// editing it where it changes, and the reconcile was measured as the entire cost of the change. A
// koid needs no mirror - map it to a client however you already index them.
pub fn waitset_wait(set: u64, deadline: u64, flags: u64) -> i64 {
	unsafe { syscall(SYS_WAITSET_WAIT, set, deadline, flags, 0) as i64 }
}

// TAKE THE DEVICE AT `index`, exclusively, and learn everything one binding needs.
//
// `device_acquire` is gone with the syscall behind it: it minted a `DeviceMemory` for anyone with
// the privilege who named an index, counted owners instead of having one, and answered with nothing
// the caller could later release the device by. This answers with a `ClaimGrant` - the key, the MMIO
// capability that goes on to the driver, and the claim handle that STAYS here.
//
// The claim handle carries neither RIGHT_TRANSFER nor RIGHT_DUPLICATE, so it cannot leave this
// process; closing it is a forced release of the device.
//
// `ERR_ALREADY_CLAIMED` means somebody else holds it, which is worth waiting on. `ERR_UNSUPPORTED`
// means it is quarantined or retired, which lasts the rest of the boot.
//
// `entry` is the registry entry this claim is made under - the program name of the candidate the
// caller is attempting, exactly as the manifest declares it. The kernel validates it against the
// table generated from the same manifest and stamps it, with the entry's DMA policy, on the grant.
// A name that does not fit the ABI field is refused here, before the kernel is asked.
pub fn device_claim(index: u64, privilege: u64, entry: &[u8]) -> Result<ClaimGrant, i64> {
	let Some(field) = abi::entry_name_field(entry) else {
		return Err(abi::ERR_INVALID);
	};
	let mut grant = ClaimGrant::default();
	let result: i64 = unsafe { syscall(SYS_DEVICE_CLAIM, index, privilege, &mut grant as *mut ClaimGrant as u64, field.as_ptr() as u64) as i64 };
	if result < 0 { Err(result) } else { Ok(grant) }
}

// End the binding this claim handle names, and answer with the state the device reached: one of the
// CLAIM_STATE_* codes - `FREE`, or `QUARANTINED` where the teardown could not be confirmed.
//
// Everything the binding derived stops working here, whatever process it ended up in: the MMIO
// mapping is torn out of the address space it was in, the MSI vectors are masked, and the IOMMU
// teardown is confirmed before any frame or vector goes back into circulation. Nothing asks the
// driver for anything.
pub fn device_release(claim: u64) -> i64 {
	unsafe { syscall(SYS_DEVICE_RELEASE, claim, 0, 0, 0) as i64 }
}

// Read a claim handle: which binding it names, what state the device is in, and whether the release
// has settled. The handle is waitable, so a manager parked in `wait_any` reads this once woken
// rather than polling it.
pub fn device_claim_info(claim: u64) -> Result<ClaimInfo, i64> {
	let mut info = ClaimInfo::default();
	let size: u64 = core::mem::size_of::<ClaimInfo>() as u64;
	let result: i64 = unsafe { syscall(SYS_DEVICE_CLAIM_INFO, claim, &mut info as *mut ClaimInfo as u64, size, 0) as i64 };
	if result < 0 { Err(result) } else { Ok(info) }
}

// Acquire an MSI-X Interrupt capability for device `index`: the kernel allocates a
// per-device LAPIC vector, programs the device's MSI-X table entry, and enables
// MSI-X, so the driver gets its own edge-triggered interrupt. Returns the Interrupt
// handle, or a negative error. The driver `wait`s on the handle for its device, then
// `interrupt_ack`s it (a no-op clear for MSI) and writes its MSI-X vector into the
// virtio transport (set_msix_vector).
// THE CLAIM IS THE AUTHORITY AND IT NAMES THE DEVICE. This took an index plus an ambient
// DeviceManager privilege, so nothing anywhere said which BINDING the vector belonged to - and
// ending that binding had no way to find it.
pub fn device_msix_acquire(claim: u64) -> i64 {
	unsafe { syscall(SYS_DEVICE_MSIX_ACQUIRE, claim, 0, 0, 0) as i64 }
}

// ONE RESOURCE OF A CLAIMED ROW, by kind and index - see `SYS_DEVICE_RESOURCE_ACQUIRE`: a port range by its
// position in the row's `DeviceInfo::ports`, a platform row's further MMIO range (`RESOURCE_KIND_MMIO`, from 1 -
// range 0 is the claim's own memory) or its wired line (`RESOURCE_KIND_LINE`, as an interrupt).
pub fn device_resource_acquire(claim: u64, kind: u64, index: u64) -> i64 {
	unsafe { syscall(SYS_DEVICE_RESOURCE_ACQUIRE, claim, kind, index, 0) as i64 }
}

// A CLAIMED PLATFORM ROW'S PROPERTY BLOCK into `buf`, through the claim or the register window minted from it -
// see `SYS_DEVICE_PROPERTIES`. The block's whole length (copying what fits), or a negative error:
// `ERR_UNSUPPORTED` for a row that has none.
pub fn device_properties(handle: u64, buf: &mut [u8]) -> i64 {
	unsafe { syscall(SYS_DEVICE_PROPERTIES, handle, buf.as_mut_ptr() as u64, buf.len() as u64, 0) as i64 }
}

// THE KERNEL CONSOLE'S OUTPUT through its tap - see `SYS_CONSOLE_TAP_READ`: at most `buf.len()` bytes out of
// the kernel's ring, in order, answered with how many and how many the ring's bound dropped since the last read;
// a negative error once the claim the tap came from was released or no longer holds the console's UART.
pub fn console_tap_read(tap: u64, buf: &mut [u8]) -> (i64, u64) {
	let mut dropped: u64 = 0;
	let n = unsafe { syscall(SYS_CONSOLE_TAP_READ, tap, buf.as_mut_ptr() as u64, buf.len() as u64, &mut dropped as *mut u64 as u64) as i64 };
	(n, dropped)
}

// ONE DECLARED REGISTER of a claimed row, by its index in the row's declaration, at exactly its width - see
// `SYS_DEVICE_REGISTER_READ` / `_WRITE`. The value, or a negative error.
pub fn device_register_read(registers: u64, which: u64) -> i64 {
	unsafe { syscall(SYS_DEVICE_REGISTER_READ, registers, which, 0, 0) as i64 }
}

pub fn device_register_write(registers: u64, which: u64, value: u32) -> i64 {
	unsafe { syscall(SYS_DEVICE_REGISTER_WRITE, registers, which, value as u64, 0) as i64 }
}

// A DEVELOPMENT BUILD'S KERNEL CONSOLE REQUEST - see `SYS_DEV_CONSOLE` - for a holder of the console input
// privilege. `ERR_BAD_SYSCALL` from a kernel built for any other image.
pub fn dev_console(privilege: u64, request: u64) -> i64 {
	unsafe { syscall(SYS_DEV_CONSOLE, privilege, request, 0, 0) as i64 }
}

// Grant a port range to this process: its threads may use those ports from their next access. 0, or a
// negative error (`ERR_UNSUPPORTED` on a machine with no port space).
pub fn port_range_map(range: u64) -> i64 {
	unsafe { syscall(SYS_PORT_RANGE_MAP, range, 0, 0, 0) as i64 }
}

// Take it back: 1 when every core confirmed, 0 when one did not answer in time (the ports are then retired
// for the boot), or a negative error.
pub fn port_range_unmap(range: u64) -> i64 {
	unsafe { syscall(SYS_PORT_RANGE_UNMAP, range, 0, 0, 0) as i64 }
}

// THE PORT INSTRUCTIONS, for a driver whose process mapped a range covering the port. A port outside every
// mapped range is a general protection fault that ends the process: the processor's own check, against the
// permission bitmap the kernel loads for this process on every core it runs on.
#[cfg(target_arch = "x86_64")]
pub mod port {
	#[inline]
	pub fn inb(port: u16) -> u8 {
		let value: u8;
		unsafe { core::arch::asm!("in al, dx", out("al") value, in("dx") port, options(nomem, nostack, preserves_flags)) };
		value
	}

	#[inline]
	pub fn inw(port: u16) -> u16 {
		let value: u16;
		unsafe { core::arch::asm!("in ax, dx", out("ax") value, in("dx") port, options(nomem, nostack, preserves_flags)) };
		value
	}

	#[inline]
	pub fn inl(port: u16) -> u32 {
		let value: u32;
		unsafe { core::arch::asm!("in eax, dx", out("eax") value, in("dx") port, options(nomem, nostack, preserves_flags)) };
		value
	}

	#[inline]
	pub fn outb(port: u16, value: u8) {
		unsafe { core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags)) };
	}

	#[inline]
	pub fn outw(port: u16, value: u16) {
		unsafe { core::arch::asm!("out dx, ax", in("dx") port, in("ax") value, options(nomem, nostack, preserves_flags)) };
	}

	#[inline]
	pub fn outl(port: u16, value: u32) {
		unsafe { core::arch::asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack, preserves_flags)) };
	}
}

// Reboot or power off the machine: `action` is POWER_REBOOT or POWER_OFF. On success
// the machine resets / powers off and this never returns; a negative error otherwise.
// Reboot or power the machine off. `power` must be a handle to the ROOT Domain carrying
// RIGHT_MANAGE - the capability the kernel checks, held by the components that are allowed to
// stop the machine and by nobody else. Diverges on success; returns ERR_ACCESS_DENIED without
// the capability, so a caller that was handed none fails instead of halting the system.
pub fn system_power(power: u64, action: u64) -> i64 {
	unsafe { syscall(SYS_SYSTEM_POWER, power, action, 0, 0) as i64 }
}

// Create a ProcessGroup over `processes`, so a pipeline can be signalled as the one job it is.
// Each handle must carry RIGHT_MANAGE - the same right signalling it individually needs - so a
// group cannot be assembled out of processes the caller could not already reach. Membership is
// sealed at creation: there is no join, and a stage cannot leave the job it belongs to.
// Returns the group handle, or a negative error.
pub fn process_group_create(processes: &[u64]) -> i64 {
	unsafe { syscall(SYS_PROCESS_GROUP_CREATE, processes.as_ptr() as u64, processes.len() as u64, 0, 0) as i64 }
}

// Deliver `signal` to every live member of a group. Authority is the group handle carrying
// RIGHT_MANAGE; being a member grants nothing, so one stage cannot signal its siblings.
pub fn process_group_signal(group: u64, signal: u64) -> i64 {
	unsafe { syscall(SYS_PROCESS_GROUP_SIGNAL, group, signal, 0, 0) as i64 }
}

// What each stage of a group finished as, in the order the group was created - for a pipeline, the
// order of the line. Fills `into` and returns how many entries were written.
//
// A CALLER SIZES THE ARRAY, which is why this takes a slice rather than answering a Vec: the shell
// knows how many stages it launched, and a stats call that allocated would be one more thing that
// can fail while reporting why something else did.
pub fn process_group_stats(group: u64, into: &mut [ProcessStats]) -> usize {
	if into.is_empty() {
		return 0;
	}
	let written: i64 = unsafe { syscall(SYS_PROCESS_GROUP_STATS, group, into.as_mut_ptr() as u64, into.len() as u64, 0) as i64 };
	if written > 0 { core::cmp::min(written as usize, into.len()) } else { 0 }
}

// Send a message transferring SEVERAL capabilities at once. The ordinary `send_blocking` moves
// exactly one, which is what stopped an interface op from handing over two - a pipeline stage
// needs its stdin AND its stdout, and no amount of interface design works around a transport
// that carries one.
//
// All or nothing: every handle is checked before anything is sent, so a list with one bad entry
// moves none of them. A partial transfer would leave the sender holding some of what it meant
// to give away and the receiver wired to half a graph.
pub fn send_caps(channel: u64, bytes: &[u8], handles: &[u64]) -> i64 {
	if handles.is_empty() || handles.len() > MAX_MESSAGE_CAPS {
		return ERR_INVALID;
	}
	let mut packed = [0u64; MAX_MESSAGE_CAPS + 1];
	packed[0] = handles.len() as u64;
	packed[1..=handles.len()].copy_from_slice(handles);
	unsafe { syscall(SYS_CHANNEL_SEND_CAPS, channel, bytes.as_ptr() as u64, bytes.len() as u64, packed.as_ptr() as u64) as i64 }
}

// What a CAPABILITY-AWARE blocking receive answers: a message with its bytes and every capability
// it carried, or Closed once the peer is gone.
pub enum ReceivedCaps {
	Message { len: usize, handles: wire::Handles },
	Closed,
}

// Receive one message into `buf`, blocking while the channel is empty, and TAKE EVERY CAPABILITY.
//
// THE ONE PRIMITIVE EVERY TYPED SERVER USES. `serve` and `serve_multi_ticked` called
// `recv_blocking` - `SYS_CHANNEL_RECV`, whose own kernel comment says it "takes the first and drops
// the rest" - and then built `Handles::from_slice(&[handle])`. So a client that legitimately sent
// stdin, stdout and stderr had two of them DESTROYED before the server's dispatch was reached: not
// refused, destroyed. Eleven hand-written dispatch loops did the same thing for the same reason.
//
// The single-handle receive stays for BOOTSTRAP, which is a hand-written protocol that carries one
// capability per message by its own design. Stream frames used to be the other exemption, on the
// grounds that they carry at most one "by construction" - a claim about a rule somewhere else, which
// stopped being true the moment `report_cardinality` was relaxed to accept several capabilities for
// replies. The frame transport carries a bounded list now, so a frame consumer uses this like every
// other typed path.
//
// A typed path may not use the single-handle receive, and `check-single-cap-receive.sh` is what keeps
// a new one from appearing.
pub fn recv_caps_blocking(channel: u64, buf: &mut [u8]) -> ReceivedCaps {
	let mut raw = [0u64; MAX_MESSAGE_CAPS];
	loop {
		let (len, count) = recv_message_caps(channel, buf, &mut raw);
		if len == ERR_WOULD_BLOCK {
			wait(channel, 0);
			continue;
		}
		if len < 0 {
			return ReceivedCaps::Closed;
		}
		// The kernel cannot report more than it is allowed to transfer, so this cannot fail -
		// and if it ever did, closing what arrived beats handing on a truncated list.
		let Some(handles) = wire::Handles::try_from_array(&raw, count) else {
			for &handle in raw[..count.min(MAX_MESSAGE_CAPS)].iter() {
				close(handle);
			}
			return ReceivedCaps::Closed;
		};
		return ReceivedCaps::Message { len: len as usize, handles };
	}
}

// What a capability-aware receive WITH A DEADLINE answers. `Closed` and `TimedOut` are two
// different facts and a caller that cannot tell them apart cannot act correctly on either: a closed
// channel is a peer that is gone, a timeout is a peer that is still there and has not answered.
pub enum DeadlineCaps {
	Message { len: usize, handles: wire::Handles },
	Closed,
	TimedOut,
}

// `recv_caps_blocking` with an absolute deadline in monotonic ticks (see `clock`).
//
// A SUPERVISOR CANNOT USE THE UNBOUNDED FORM. `recv_caps_blocking` waits forever, which is right
// for a server whose whole job is to answer its clients and wrong for a manager waiting on a
// process it started: a driver that never sends its `READY` would hold the manager for the life of
// the machine, and every other device would wait behind a device nobody is using.
//
// `deadline` of 0 means no deadline, matching `wait` - so a caller with no budget behaves exactly
// as it did before.
pub fn recv_caps_deadline(channel: u64, buf: &mut [u8], deadline: u64) -> DeadlineCaps {
	let mut raw = [0u64; MAX_MESSAGE_CAPS];
	loop {
		let (len, count) = recv_message_caps(channel, buf, &mut raw);
		if len == ERR_WOULD_BLOCK {
			// CHECKED BEFORE THE WAIT AND AFTER IT. Before, because a deadline already passed
			// must not buy one more wait; after, because `wait` returns for reasons other than
			// the deadline and a caller that trusted its return value alone would loop.
			if deadline != 0 && clock() >= deadline {
				return DeadlineCaps::TimedOut;
			}
			wait(channel, deadline);
			if deadline != 0 && clock() >= deadline {
				// One last look: the message may have arrived in the same tick the deadline
				// did, and reporting a timeout over a delivered answer would fail a bind that
				// actually succeeded.
				let (len, count) = recv_message_caps(channel, buf, &mut raw);
				if len == ERR_WOULD_BLOCK {
					return DeadlineCaps::TimedOut;
				}
				if len < 0 {
					return DeadlineCaps::Closed;
				}
				let Some(handles) = wire::Handles::try_from_array(&raw, count) else {
					for &handle in raw[..count.min(MAX_MESSAGE_CAPS)].iter() {
						close(handle);
					}
					return DeadlineCaps::Closed;
				};
				return DeadlineCaps::Message { len: len as usize, handles };
			}
			continue;
		}
		if len < 0 {
			return DeadlineCaps::Closed;
		}
		let Some(handles) = wire::Handles::try_from_array(&raw, count) else {
			for &handle in raw[..count.min(MAX_MESSAGE_CAPS)].iter() {
				close(handle);
			}
			return DeadlineCaps::Closed;
		};
		return DeadlineCaps::Message { len: len as usize, handles };
	}
}

// Receive one message and take every capability it carried, writing them into `handles` and
// returning (bytes, count). The ordinary receive takes the first and drops the rest, which is
// right for a receiver expecting one and silent loss for a receiver expecting more.
//
// Named apart from `recv_caps`, which drains a whole bootstrap sequence of named
// single-capability messages - a different thing that happens to be about capabilities too.
pub fn recv_message_caps(channel: u64, buf: &mut [u8], handles: &mut [u64; MAX_MESSAGE_CAPS]) -> (i64, usize) {
	let mut packed = [0u64; MAX_MESSAGE_CAPS + 1];
	let len = unsafe { syscall(SYS_CHANNEL_RECV_CAPS, channel, buf.as_mut_ptr() as u64, buf.len() as u64, packed.as_mut_ptr() as u64) as i64 };
	if len < 0 {
		return (len, 0);
	}
	let count = (packed[0] as usize).min(MAX_MESSAGE_CAPS);
	handles[..count].copy_from_slice(&packed[1..=count]);
	(len, count)
}

// `send_caps` with the blocking discipline of `send_blocking`: retry while the peer's queue is
// full, waiting for room rather than spinning. An empty list degrades to the ordinary
// single-handle send with no handle, so one call site serves both shapes.
#[unsafe(no_mangle)]
// Image-internal transport boundary consumed by ipc-client.lslib.
// `send_caps_blocking` that gives up at `deadline` (absolute ticks; 0 waits forever).
//
// A reply is the last place one client can stop a service: streams no longer block the loop while
// they transfer, but a client that fills its reply queue and stops reading held it on the answer.
// A caller that gets `Stalled` is expected to treat that client as gone rather than wait for it.
//
// No `no_mangle`: this one is called across the image only through the storage service's own crate,
// not through the shared-image transport boundary, and an exported symbol nothing imports is a
// symbol the image checker has to be told about.
pub fn send_caps_deadline(channel: u64, bytes: &[u8], handles: &[u64], deadline: u64) -> SendOutcome {
	unsafe {
		if handles.is_empty() {
			return send_deadline(channel, bytes, 0, deadline);
		}
		loop {
			let signed = send_caps(channel, bytes, handles);
			if signed != ERR_WOULD_BLOCK {
				return if signed == 0 { SendOutcome::Delivered } else { SendOutcome::Failed };
			}
			if deadline != 0 && clock() >= deadline {
				return SendOutcome::Stalled;
			}
			let waited: i64 = syscall(SYS_WAIT, channel, deadline, WAIT_WRITABLE | WAIT_PERIODIC, 0) as i64;
			if waited < 0 && waited != ERR_TIMED_OUT {
				return SendOutcome::Failed;
			}
		}
	}
}

// `try_send` for a message that carries a bounded LIST of capabilities.
//
// The frame path needs it: a stream producer must not block on a consumer that has stopped reading -
// that is what `try_send` was for - and a frame now carries what its element type declares rather
// than exactly one. Empty is the ordinary case and goes through `try_send`, because `send_caps`
// refuses an empty list by contract.
pub fn try_send_caps(channel: u64, bytes: &[u8], handles: &[u64]) -> bool {
	matches!(try_send_caps_outcome(channel, bytes, handles), SendOutcome::Delivered)
}

// The same, saying WHY it did not send - `Stalled` is "no room now" and `Failed` is "there is nobody
// there", which the storage service's stream pump acts on differently.
pub fn try_send_caps_outcome(channel: u64, bytes: &[u8], handles: &[u64]) -> SendOutcome {
	if handles.is_empty() {
		return try_send_outcome(channel, bytes, 0);
	}
	match send_caps(channel, bytes, handles) {
		0 => SendOutcome::Delivered,
		ERR_WOULD_BLOCK => SendOutcome::Stalled,
		_ => SendOutcome::Failed,
	}
}

// Send `bytes` and move SEVERAL handles, each with LESS AUTHORITY THAN THIS PROCESS HOLDS.
//
// THE MASKS ARE PER HANDLE, which is why this exists beside `send_blocking_attenuated`: the two
// halves of a completion pair travel in ONE reply and are not the same authority - the producer end
// may only SEND and the completion end may only RECEIVE and WAIT. Each receiver end gets the
// intersection of the handle's rights and its own mask; a mask naming a right the handle does not
// hold is not an error, because an intersection cannot widen.
//
// A send that fails leaves every one of this process's handles open at the same value with its
// rights unchanged, exactly as the unattenuated multi-cap send does.
pub fn send_caps_blocking_attenuated(channel: u64, bytes: &[u8], handles: &[u64], rights: &[u32]) -> bool {
	if handles.is_empty() || handles.len() > MAX_MESSAGE_CAPS || handles.len() != rights.len() {
		return false;
	}
	// `[count, CapTransfer * count]` in one buffer, because the four argument registers are already
	// spent on the channel, the payload and its length. Written as BYTES rather than as a struct
	// array so the layout the kernel reads is the one this side wrote, whatever the alignment of a
	// stack array happens to be on a given target.
	const ENTRY: usize = core::mem::size_of::<CapTransfer>();
	let mut buffer = [0u8; 8 + MAX_MESSAGE_CAPS * ENTRY];
	buffer[..8].copy_from_slice(&(handles.len() as u64).to_le_bytes());
	for (index, (handle, mask)) in handles.iter().zip(rights.iter()).enumerate() {
		let at = 8 + index * ENTRY;
		buffer[at..at + 8].copy_from_slice(&handle.to_le_bytes());
		buffer[at + 8..at + 12].copy_from_slice(&mask.to_le_bytes());
	}
	unsafe {
		loop {
			let result: u64 = syscall(SYS_CHANNEL_SEND_CAPS_ATTENUATED, channel, bytes.as_ptr() as u64, bytes.len() as u64, buffer.as_ptr() as u64);
			let signed: i64 = result as i64;
			if signed == ERR_WOULD_BLOCK {
				if wait_writable(channel) < 0 {
					yield_now();
				}
				continue;
			}
			return signed == 0;
		}
	}
}

#[unsafe(no_mangle)]
// Image-internal transport boundary consumed by ipc-client.lslib.
pub fn send_caps_blocking(channel: u64, bytes: &[u8], handles: &[u64]) -> bool {
	if handles.is_empty() {
		return send_blocking(channel, bytes, 0);
	}
	loop {
		let signed = send_caps(channel, bytes, handles);
		if signed == ERR_WOULD_BLOCK {
			if wait_writable(channel) < 0 {
				yield_now();
			}
			continue;
		}
		return signed == 0;
	}
}

// Deliberately carries only the bytes: the capabilities are written through an out-parameter
// instead of returned. Returning a `[u64; MAX_MESSAGE_CAPS]` inside the enum makes the return
// value large enough that aarch64 codegen moves it with a `memcpy` call, and `ipc-client` -
// this function's caller - is checked against an exact list of runtime imports.
pub enum ReceivedVecCaps {
	Message { bytes: alloc::vec::Vec<u8> },
	// The sender is done. THE ONLY ending that means end-of-file.
	Closed,
	// The receive itself failed - out of memory for the message, or the kernel refused it.
	//
	// SEPARATE FROM `Closed` for the reason `ReceivedVec::Failed` is separate: a consumer
	// accumulating a stream reads a failure as "that is all of it" and returns a SHORT answer as a
	// complete one. This enum folded the two together until the frame transport moved onto it, and
	// folding them would have undone that fix on every consumer the move touched.
	Failed,
	// The deadline passed with no message. Distinct from `Failed` because the peer is still there
	// and the request may yet have been acted on - which is exactly the difference a caller needs to
	// decide whether retrying is safe.
	TimedOut,
}

// `recv_vec_blocking` that keeps EVERY capability the message carried instead of the first.
// Sized exactly by peeking first, so a reply is never truncated to a guessed ceiling.
#[unsafe(no_mangle)]
// Image-internal transport boundary consumed by ipc-client.lslib.
pub fn recv_vec_caps_blocking(channel: u64, out: &mut wire::Handles) -> ReceivedVecCaps {
	recv_vec_caps_deadline(channel, out, 0)
}

// The same receive with an ABSOLUTE deadline in LAPIC ticks, `0` meaning none.
//
// A request/reply client that blocks forever is at the mercy of its peer: a service that accepts a
// request and never answers hangs the caller with no way out, which is why `Transport::call` now
// carries a deadline. Absolute rather than relative so a retry loop cannot extend its own budget by
// restarting the clock.
#[unsafe(no_mangle)]
// Image-internal transport boundary consumed by ipc-client.lslib.
pub fn recv_vec_caps_deadline(channel: u64, out: &mut wire::Handles, deadline: u64) -> ReceivedVecCaps {
	loop {
		let pending: i64 = channel_peek(channel);
		if pending == ERR_WOULD_BLOCK {
			if deadline != 0 && clock() >= deadline {
				return ReceivedVecCaps::TimedOut;
			}
			wait(channel, deadline);
			// `wait` returning on a deadline leaves the channel empty, so the next peek says
			// WOULD_BLOCK again; the check above is what ends the loop, not this call's answer.
			if deadline != 0 && clock() >= deadline {
				return ReceivedVecCaps::TimedOut;
			}
			continue;
		}
		if pending < 0 {
			return ReceivedVecCaps::Closed;
		}
		// Fallibly: a message size the peer chose must not be able to abort this process
		// through the allocation error handler.
		let mut bytes: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
		if bytes.try_reserve_exact(pending as usize).is_err() {
			return ReceivedVecCaps::Failed;
		}
		bytes.resize(pending as usize, 0);
		let mut handles = [0u64; MAX_MESSAGE_CAPS];
		let (len, count) = recv_message_caps(channel, &mut bytes, &mut handles);
		if len == ERR_WOULD_BLOCK {
			continue;
		}
		if len < 0 {
			// A refused receive is not an end-of-stream: the peer may still be there.
			return ReceivedVecCaps::Failed;
		}
		bytes.truncate(len as usize);
		// The kernel cannot report more than it may transfer, so this cannot fail; closing what
		// arrived beats handing on a truncated list if it ever did.
		let Some(taken) = wire::Handles::try_from_array(&handles, count) else {
			for &handle in handles[..count.min(MAX_MESSAGE_CAPS)].iter() {
				close(handle);
			}
			return ReceivedVecCaps::Failed;
		};
		*out = taken;
		return ReceivedVecCaps::Message { bytes };
	}
}

// Acknowledge a serviced device interrupt, re-arming its source so the next `wait`
// on the Interrupt handle blocks until the device interrupts again.
pub fn interrupt_ack(handle: u64) {
	unsafe {
		syscall(SYS_INTERRUPT_ACK, handle, 0, 0, 0);
	}
}

// Inject one byte into the kernel console input as a keystroke - used by the
// virtio-input keyboard driver. The console service drops keystrokes while its display is
// not focused. Returns 0 when the byte was taken, ERR_WOULD_BLOCK when it was not.
//
// `privilege` is a ConsoleInputSource capability, delegated down the boot chain to the one
// component that should be able to type into a privileged console. Without it the call is
// refused: typing at somebody else's shell is not something a process may do because it knows
// the syscall number.
pub fn console_feed(privilege: u64, byte: u8) -> i64 {
	unsafe { syscall(SYS_CONSOLE_FEED, byte as u64, 0, privilege, 0) as i64 }
}

// `console_feed` on the serial arrival path, which the console service accepts whether or
// not its display is focused - what a driven guest needs, since a runner typing into it
// has no display to focus.
pub fn console_feed_serial(privilege: u64, byte: u8) -> i64 {
	unsafe { syscall(SYS_CONSOLE_FEED, byte as u64, 1, privilege, 0) as i64 }
}

// Allocate a DmaBuffer of `size` bytes (pinned DMA memory charged to our Domain),
// returning its handle, or a negative error. The buffer names no device, so its frames are
// recycled as soon as it is dropped - correct for memory that is never handed to hardware.
pub fn dma_buffer_create(size: u64) -> i64 {
	unsafe { syscall(SYS_DMA_BUFFER_CREATE, size, 0, 0, 0) as i64 }
}

// The same, for a buffer whose physical address is about to be given to `device` (its DeviceMemory
// capability). NAME THE DEVICE for anything a device will write into: if this process dies still
// holding the buffer, the kernel keeps those frames out of circulation until somebody resets that
// device, instead of handing them to whoever allocates next while a descriptor still points at
// them. There is no IOMMU, so nothing else stops that write.
pub fn dma_buffer_create_for(device: u64, size: u64) -> i64 {
	unsafe { syscall(SYS_DMA_BUFFER_CREATE, size, device, 0, 0) as i64 }
}

// "I have reset this device." Releases the DMA frames the kernel is holding for it - the frames of
// a driver that died before this one. Call it once, straight after the reset that starts bring-up.
pub fn device_quiesced(device: u64) -> i64 {
	unsafe { syscall(SYS_DEVICE_QUIESCED, device, 0, 0, 0) as i64 }
}

// Map a DmaBuffer into our address space, returning its virtual base (or a
// negative error). The driver fills the virtqueue rings through this mapping.
//
// # Safety
// The returned base is the buffer's mapping and is valid for the buffer's whole size while the
// mapping is live; the caller must not use it after `dma_buffer_unmap` for the same handle.
pub unsafe fn dma_buffer_map(handle: u64) -> i64 {
	unsafe { syscall(SYS_DMA_BUFFER_MAP, handle, 0, 0, 0) as i64 }
}

// Unmap a DmaBuffer from our address space, returning 0 or a negative error.
//
// SAFE, for the reason `unmap_object` gives: the address this invalidates was handed out by
// `dma_buffer_map`, and reaching through it afterwards is an `unsafe` dereference that carries the
// obligation. Programming a device to touch the span is likewise `unsafe` at the descriptor write.
pub fn dma_buffer_unmap(handle: u64) -> i64 {
	unsafe { syscall(SYS_DMA_BUFFER_UNMAP, handle, 0, 0, 0) as i64 }
}

// The physical base address of a DmaBuffer - the address a driver programs into
// its device for DMA.
//
// # Safety
// The returned address is what a DEVICE dereferences, not this process. Writing it into a
// descriptor makes the device read or write that span, so it must name a buffer this process owns.
pub unsafe fn dma_buffer_phys(handle: u64) -> u64 {
	unsafe { syscall(SYS_DMA_BUFFER_PHYS, handle, 0, 0, 0) }
}

// Map the boot framebuffer into this process and read its geometry into `fb`,
// returning the mapped virtual base (the raw pixel buffer pointer), or a negative
// error. Hands the display to the caller - the kernel console stops drawing to it -
// so only the ConsoleService should call it (once; a second call fails).
//
// # Safety
// The `base` this fills in is a mapping of the scanout, valid for the reported stride times
// height while the framebuffer is mapped; writing outside that span is writing somebody else's memory.
pub unsafe fn framebuffer_map(privilege: u64, fb: &mut Framebuffer) -> i64 {
	unsafe { syscall(SYS_FRAMEBUFFER_MAP, fb as *mut Framebuffer as u64, core::mem::size_of::<Framebuffer>() as u64, privilege, 0) as i64 }
}

// Copy the kernel boot console's log text into `buf`, returning the number of bytes
// written (0 when there is no boot console). The kernel and the ConsoleService share
// the same `term` stack, so the boot log is handed across as logical text and replayed
// into VT 1's model at takeover - it stays on screen and in the scrollback afterwards.
pub fn console_readlog(buf: &mut [u8]) -> i64 {
	unsafe { syscall(SYS_CONSOLE_READLOG, buf.as_mut_ptr() as u64, buf.len() as u64, 0, 0) as i64 }
}

// The physical address backing byte `offset` of a DmaBuffer. A buffer larger than
// one page is mapped contiguously in virtual space but its physical frames are
// scattered, so a driver that carves it into several device buffers asks for each
// one's true physical address by its offset rather than adding to the base.
//
// # Safety
// As `dma_buffer_phys`, and `offset` must be inside the buffer: the device is given
// `base + offset` and the kernel does not re-check what a descriptor then covers.
pub unsafe fn dma_buffer_phys_at(handle: u64, offset: u64) -> u64 {
	unsafe { syscall(SYS_DMA_BUFFER_PHYS, handle, offset, 0, 0) }
}

// Allocate a DmaBuffer of `size` bytes and map it, returning its (handle, virtual
// base, physical base): a driver fills the ring/buffer through `virt` and points its
// device at `phys`. None on allocation or mapping failure. The returned handle keeps
// the pinned buffer alive for the life of the driver.
//
// # Safety
// The virtual base is valid for `size` bytes while the buffer is mapped, and the physical base
// is what a device dereferences - see `dma_buffer_map` and `dma_buffer_phys`.
pub unsafe fn dma_buffer(size: u64) -> Option<(u64, u64, u64)> {
	unsafe { dma_buffer_for(0, size) }
}

// `dma_buffer`, naming the device the physical address is for - see `dma_buffer_create_for`.
// `device` 0 means no device, which is what `dma_buffer` passes.
//
// # Safety
// As `dma_buffer`, with the buffer bound to `device` for its DMA lifetime.
pub unsafe fn dma_buffer_for(device: u64, size: u64) -> Option<(u64, u64, u64)> {
	unsafe { dma_buffer_mapped(dma_buffer_create_for(device, size)) }
}

// The same, for a device that puts only 32 address bits on the bus - EHCI, OHCI, UHCI: the buffer's frames, and its
// device address where the device is translated, are below 4 GiB.
pub fn dma_buffer_create_below_4g(device: u64, size: u64) -> i64 {
	unsafe { syscall(SYS_DMA_BUFFER_CREATE, size, device, DMA_BUFFER_BELOW_4G, 0) as i64 }
}

/// # Safety
/// As `dma_buffer_for`.
pub unsafe fn dma_buffer_below_4g(device: u64, size: u64) -> Option<(u64, u64, u64)> {
	unsafe { dma_buffer_mapped(dma_buffer_create_below_4g(device, size)) }
}

// A created buffer's handle, mapped, with its virtual base and its device address.
unsafe fn dma_buffer_mapped(handle: i64) -> Option<(u64, u64, u64)> {
	unsafe {
		if handle < 0 {
			return None;
		}
		let virt: i64 = dma_buffer_map(handle as u64);
		if sys_is_err(virt as u64) {
			return None;
		}
		let phys: u64 = dma_buffer_phys(handle as u64);
		Some((handle as u64, virt as u64, phys))
	}
}

// Spawn a new ring-3 process from an ELF image and start it. `bootstrap` is an
// object handle (0 = none) moved out of this process's table into the child's and
// delivered to the child's first thread in rdi - the way a process is endowed with
// its initial capability. Returns the child Process handle, or a negative error.
pub fn spawn(elf: &[u8], bootstrap: u64) -> i64 {
	spawn_in(elf, bootstrap, 0)
}

// Map one dependency into a process returned by SYS_PROCESS_CREATE. ProcessService
// calls this in topological order before loading the main image; no thread or stack is
// created by a module load.
//
// # Safety
// `bias` places the module inside the target process's address space; the caller is
// responsible for the placement not overlapping anything already loaded there.
pub unsafe fn process_load_module(process: u64, elf: &[u8], bias: u64) -> i64 {
	unsafe { syscall(SYS_PROCESS_LOAD_MODULE, process, elf.as_ptr() as u64, elf.len() as u64, bias) as i64 }
}

pub fn process_create(domain: u64) -> i64 {
	unsafe { syscall(SYS_PROCESS_CREATE, domain, 0, 0, 0) as i64 }
}

/// A handle to THIS process, carrying MANAGE - which is what making a thread of your own needs.
///
/// `SYS_THREAD_CREATE` has always taken a caller-chosen entry and stack top, so a second thread was
/// expressible; what no program could do was NAME ITSELF to that syscall. Every other caller in
/// this tree is a spawner naming a child.
///
/// WHAT IT DOES NOT GET YOU IS CODE. Loading an image or a module into the process this names is
/// refused - see the kernel's `sys_process_load` - because mapping executable pages into yourself
/// is the one authority in MANAGE that would mean something new, and it is not the one anybody
/// asked for.
pub fn process_self() -> i64 {
	unsafe { syscall(SYS_PROCESS_SELF, 0, 0, 0, 0) as i64 }
}

pub fn process_load_main(process: u64, elf: &[u8]) -> i64 {
	unsafe { syscall(SYS_PROCESS_LOAD, process, elf.as_ptr() as u64, elf.len() as u64, 0) as i64 }
}

pub fn process_start(process: u64, entry: u64, bootstrap: u64) -> i64 {
	let thread = process_prepare(process, entry, bootstrap);
	if thread < 0 {
		return thread;
	}
	let started = process_release(thread as u64);
	if started < 0 { started } else { process as i64 }
}

// Create the process's first thread WITHOUT starting it, returning the handle that starts it.
// This is the start gate a pipeline needs: every stage of `a | b | c` must exist and have its
// endpoints installed before ANY of them runs, or an early stage writes into a consumer that
// has not been handed its reader yet.
//
// The gate is not new mechanism, which is worth stating because it was assumed to be: the
// kernel has always had `SYS_THREAD_CREATE` and `SYS_THREAD_START` as separate capability-gated
// steps, and `process_start` merely calls them back to back. What was missing was a way to hold
// the two apart, which is this pair.
//
// The returned handle is the authority to start that one stage and nothing else. Dropping it
// leaves a process that never runs, which is exactly what a failed transaction wants: no stage
// observes a half-built graph because no stage has run.
pub fn process_prepare(process: u64, entry: u64, bootstrap: u64) -> i64 {
	unsafe { syscall(SYS_THREAD_CREATE, process, entry, USER_STACK_TOP, bootstrap) as i64 }
}

// Start a thread prepared by `process_prepare`, consuming the handle. Releasing every prepared
// stage in turn is what makes the graph go live at once rather than piecemeal.
pub fn process_release(thread: u64) -> i64 {
	unsafe {
		let started = syscall(SYS_THREAD_START, thread, 0, 0, 0);
		close(thread);
		if sys_is_err(started) { started as i64 } else { 0 }
	}
}

// Spawn a new ring-3 process from an ELF image into a Domain and start it, like
// `spawn` but accounting the child to `domain` (0 = the spawner's own Domain). The
// Domain handle must carry the MANAGE right; the child's image, stack and every
// allocation it later makes are charged to that Domain (and its ancestors), so a
// manager can launch a governed component under a bounded sub-Domain it controls and
// the kernel contains the component's resource use to that Domain. Returns the child
// Process handle, or a negative error.
pub fn spawn_in(elf: &[u8], bootstrap: u64, domain: u64) -> i64 {
	let (process, thread) = match spawn_prepared_in(elf, bootstrap, domain) {
		Ok(pair) => pair,
		Err(refused) => return refused,
	};
	let started = process_release(thread);
	if started < 0 {
		close(process);
		return started;
	}
	process as i64
}

// Load a static program into a Domain and leave it STOPPED, returning its process and the
// token that starts it. `spawn_in` is this followed by a release, which keeps the two paths
// from diverging in how a process is built - the same reason the dynamic loader prepares and
// lets its caller decide. A refusal is the kernel's own code, because whether to try again
// is a question about which step refused and why; the bootstrap is then still the caller's.
pub fn spawn_prepared_in(elf: &[u8], bootstrap: u64, domain: u64) -> Result<(u64, u64), i64> {
	let process = process_create(domain);
	if process < 0 {
		return Err(process);
	}
	let process = process as u64;
	let entry = process_load_main(process, elf);
	if entry < 0 {
		close(process);
		return Err(entry);
	}
	let thread = process_prepare(process, entry as u64, bootstrap);
	if thread < 0 {
		close(process);
		return Err(thread);
	}
	Ok((process, thread as u64))
}

// Create a child Domain of the caller's Domain with the given resource caps (memory
// and IPC/DMA in bytes, handles and threads as counts; u64::MAX = uncapped) and
// return its handle, or a negative error. The child's limits bind in addition to
// every ancestor's, so it can only subdivide its parent's budget. A ResourceManager
// makes one of these to host a governed component, then sets and adjusts its caps
// with `domain_set_limit` and observes usage with `domain_stats`.
pub fn domain_create(memory: u64, handles: u64, threads: u64) -> i64 {
	unsafe { syscall(SYS_DOMAIN_CREATE, memory, handles, threads, 0) as i64 }
}

// The same, as a child of `parent` - a Domain the caller holds MANAGE on - rather than of the caller's own.
pub fn domain_create_in(parent: u64, memory: u64, handles: u64, threads: u64) -> i64 {
	unsafe { syscall(SYS_DOMAIN_CREATE, memory, handles, threads, parent) as i64 }
}

// FREEZE (or thaw) a Domain's whole subtree: every thread parked where job control's stop is enforced, on a flag of its
// own. Answers once no thread of the subtree runs user code, within the kernel's bound; MANAGE on the Domain.
pub fn domain_freeze(domain: u64, on: bool) -> i64 {
	unsafe { syscall(SYS_DOMAIN_FREEZE, domain, u64::from(on), 0, 0) as i64 }
}

// Kill a Domain and everything beneath it: every process accounted to it and to its child
// Domains is terminated. The handle must carry MANAGE, which only its owner has.
//
// BULK TERMINATION IS WHAT A DOMAIN IS FOR. The alternative is a supervisor holding a Process
// handle per member and walking them by hand, which is a list that can be wrong; a Domain cannot
// be missing one of its own members. SystemManager tears down the control-plane branch this way
// when the branch loses its supervisor.
pub fn domain_kill(domain: u64) -> i64 {
	unsafe { syscall(SYS_DOMAIN_KILL, domain, 0, 0, 0) as i64 }
}

// Set one resource counter's limit on a Domain (handle must carry the MANAGE right):
// `prop` is one of the PROP_*_LIMIT selectors and `limit` the new cap (u64::MAX =
// uncapped). Returns 0 on success or a negative error. The cap takes effect at once -
// the next over-budget allocation in the Domain fails with ERR_RESOURCE_EXHAUSTED.
pub fn domain_set_limit(domain: u64, prop: u64, limit: u64) -> i64 {
	unsafe { syscall(SYS_OBJECT_PROPERTY_SET, domain, prop, limit, 0) as i64 }
}

// Label an object (max 64 bytes of UTF-8); the handle must carry RIGHT_MANAGE. What this
// is for is a fault message that can say which program died: an image staged on the volume
// carries its own name in its identity note and the kernel reads it there, but the static
// programs in the init package carry no note, so the only place their name exists is in the
// package entry the launcher looked them up by.
pub fn set_object_name(handle: u64, name: &str) -> i64 {
	unsafe { syscall(SYS_OBJECT_PROPERTY_SET, handle, PROP_NAME, name.as_ptr() as u64, name.len() as u64) as i64 }
}

// Read the live per-Domain resource counters behind a Domain `handle` (the used,
// high-water and limit of memory plus the other resource counters). The handle must carry
// RIGHT_READ. Returns None if the handle is unknown or not a Domain; a ResourceManager
// uses this to observe a governed Domain's usage against the budgets it set.
// What one device's claim is doing, for a manager that holds no handle on it.
//
// The reconstruction path: a new DeviceManager arrives after the old one died and must read each
// claim's state BEFORE binding rather than assuming it is free. `Releasing` is a legitimate answer
// and NOT a refusal - treating it as one would be a permanent `Failed` for a state that was about
// to clear on its own, because a claim refused is classified as not retryable.
pub fn device_claim_snapshot(index: u64, privilege: u64) -> Option<DeviceClaimSnapshot> {
	unsafe {
		let mut snapshot: DeviceClaimSnapshot = DeviceClaimSnapshot::default();
		let size: u64 = core::mem::size_of::<DeviceClaimSnapshot>() as u64;
		let ok: i64 = syscall(SYS_DEVICE_CLAIM_SNAPSHOT, index, privilege, &mut snapshot as *mut DeviceClaimSnapshot as u64, size) as i64;
		if ok < 0 { None } else { Some(snapshot) }
	}
}

pub fn domain_stats(handle: u64) -> Option<DomainStats> {
	unsafe {
		let mut stats: DomainStats = DomainStats::default();
		let size: u64 = core::mem::size_of::<DomainStats>() as u64;
		let ok: i64 = syscall(SYS_DOMAIN_STATS_GET, handle, &mut stats as *mut DomainStats as u64, size, 0) as i64;
		if ok == 1 { Some(stats) } else { None }
	}
}

// Deliver a signal to a process via its Process handle (which must carry the MANAGE
// right - `spawn` returns one that does). The kernel applies the default disposition:
// SIG_INT / SIG_TERM / SIG_KILL terminate it, SIG_STOP suspends it, SIG_CONT resumes a
// suspended one. Returns 0 on success or a negative error.
pub fn signal(process: u64, signal: u64) -> i64 {
	unsafe { syscall(SYS_PROCESS_SIGNAL, process, signal, 0, 0) as i64 }
}

// The PKGARCH1 archive reader (`abi::Package`, re-exported above via `pub use
// abi::*`) is the single decoder for the format, shared with the kernel.

// A canonical location on a volume: the resolver's view of a vol:// URI, split
// into the volume name and the path within it. The URI is just the wire form;
// this pair is what the StorageService resolves against.
pub struct VolumePath<'a> {
	pub volume: &'a [u8],
	pub path: RelativePath<'a>,
}

impl<'a> VolumePath<'a> {
	// Parse "vol://<volume>/<path>" into its components. Returns None if the scheme
	// is missing, the volume is empty, or the path is not a valid relative path.
	pub fn parse(uri: &'a [u8]) -> Option<VolumePath<'a>> {
		const SCHEME: &[u8] = b"vol://";
		if uri.len() < SCHEME.len() || &uri[..SCHEME.len()] != SCHEME {
			return None;
		}
		let rest: &[u8] = &uri[SCHEME.len()..];
		let slash: usize = rest.iter().position(|&b: &u8| b == b'/')?;
		let volume: &[u8] = &rest[..slash];
		if volume.is_empty() {
			return None;
		}
		let path: RelativePath<'a> = RelativePath::parse(&rest[slash + 1..])?;
		Some(VolumePath { volume, path })
	}
}

// A path within a volume: a sequence of validated, non-empty segments separated by
// '/'. It is constructed only through validation, so it can never hold an empty
// segment, "." or ".." - path traversal has nowhere to arise. The authority to read
// is the capability, not the string; this is just the canonical name to resolve.
pub struct RelativePath<'a> {
	raw: &'a [u8],
}

impl<'a> RelativePath<'a> {
	// Validate `raw` as a relative path: one or more '/'-separated segments, each
	// non-empty and neither "." nor "..", with no NUL or backslash byte. Returns
	// None if any segment is invalid.
	pub fn parse(raw: &'a [u8]) -> Option<RelativePath<'a>> {
		if raw.is_empty() {
			return None;
		}
		for seg in raw.split(|&b: &u8| b == b'/') {
			if seg.is_empty() || seg == b"." || seg == b".." {
				return None;
			}
			for &c in seg {
				if c == 0 || c == b'\\' {
					return None;
				}
			}
		}
		Some(RelativePath { raw })
	}

	// The path's canonical bytes, e.g. for an exact archive lookup.
	pub fn as_bytes(&self) -> &'a [u8] {
		self.raw
	}

	// The path's segments, in order.
	pub fn segments(&self) -> impl Iterator<Item = &'a [u8]> {
		self.raw.split(|&b: &u8| b == b'/')
	}
}
