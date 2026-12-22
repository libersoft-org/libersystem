//! SEVERAL PROGRAMS ON ONE KERNEL, each a thread of its own: what a program's runtime asks for is done under one lock, and a
//! program that waits sleeps until somebody has done something. The kernel is the one ServiceManager is tested on.

use super::kernel::{Kernel, OUTSIDE, Pid};
use abi::*;
use std::cell::Cell;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

static KERNEL: Mutex<Option<(Kernel, Instant)>> = Mutex::new(None);
static MOVED: Condvar = Condvar::new();

thread_local! { static ME: Cell<Pid> = const { Cell::new(OUTSIDE) }; }

// THE FIRST CALL MAKES IT: every scenario is a process of its own.
fn kernel() -> MutexGuard<'static, Option<(Kernel, Instant)>> {
	let mut held = KERNEL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
	held.get_or_insert_with(|| (Kernel::new(), Instant::now()));
	held
}

// For whoever calls, at the tick it is now.
fn enter<'a>(held: &'a mut MutexGuard<'static, Option<(Kernel, Instant)>>) -> &'a mut Kernel {
	let (kernel, began) = held.as_mut().unwrap();
	kernel.now = 100 + began.elapsed().as_millis() as u64 / 10;
	kernel.running = ME.get();
	kernel
}

pub fn with<T>(what: impl FnOnce(&mut Kernel) -> T) -> T {
	let done = what(enter(&mut kernel()));
	MOVED.notify_all();
	done
}

// WHAT THE RUNTIME CALLS where the real one traps into the kernel.
#[unsafe(no_mangle)]
unsafe extern "Rust" fn supervision_syscall(number: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
	if number == SYS_USER_EXIT {
		with(|kernel| kernel.end(kernel.running));
		loop {
			std::thread::park();
		}
	}
	if let Some(done) = with(|kernel| unsafe { kernel.syscall(number, a0, a1, a2, a3) }) {
		return done;
	}
	// ROOM IN A FULL QUEUE IS ASKED FOR AGAIN AND NOT WAITED FOR: its reader is another thread, which is about to read.
	if number == SYS_WAIT && a2 == WAIT_WRITABLE {
		std::thread::sleep(Duration::from_millis(1));
		return 0;
	}
	let (handles, deadline) = if number == SYS_WAIT { (vec![a0], a1) } else { (unsafe { core::slice::from_raw_parts(a0 as *const u64, a1 as usize) }.to_vec(), a2) };
	let mut held = kernel();
	loop {
		let now = enter(&mut held);
		for (at, &handle) in handles.iter().enumerate() {
			match now.ready(ME.get(), handle) {
				Ok(true) => return at as u64,
				Ok(false) => {}
				Err(error) => return error as u64,
			}
		}
		if deadline != 0 && now.now >= deadline {
			return ERR_TIMED_OUT as u64;
		}
		held = MOVED.wait_timeout(held, Duration::from_millis(20)).unwrap_or_else(|poisoned| poisoned.into_inner()).0;
	}
}

/// A program running on its own with `bootstrap` as the channel it is started with, and with `given` besides: which it is.
pub fn start(name: &str, bootstrap: u64, given: &[u64], program: impl FnOnce(u64) + Send + 'static) -> Pid {
	let pid = with(|kernel| {
		let (_, pid) = kernel.load(kernel.running, name, OUTSIDE, bootstrap);
		given.iter().for_each(|handle| kernel.adopt(*handle, pid));
		kernel.start(pid);
		pid
	});
	std::thread::spawn(move || {
		ME.set(pid);
		program(with(|kernel| kernel.bootstrap(pid)));
		with(|kernel| kernel.end(pid));
	});
	pid
}

/// Wait until `pid` has ended.
pub fn ended(pid: Pid) {
	let begun = Instant::now();
	while !with(|kernel| kernel.has_ended(pid)) {
		assert!(begun.elapsed() < Duration::from_secs(20), "{} has not ended", with(|kernel| String::from(kernel.name(pid))));
		std::thread::sleep(Duration::from_millis(2));
	}
}
