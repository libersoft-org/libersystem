use crate::{arch, sched, smp};

crate::tagged_test!(scheduler_multiplexes_threads, [Scheduler, Smoke], id = "kernel.sched.scheduler_multiplexes_threads", covers = ["kernel"]);
fn scheduler_multiplexes_threads() {
	use core::sync::atomic::{AtomicU32, Ordering};
	static COUNTER: AtomicU32 = AtomicU32::new(0);
	static DONE: AtomicU32 = AtomicU32::new(0);
	extern "C" fn worker(iterations: u64) {
		// Yield between increments so the threads genuinely interleave rather
		// than each running to completion in one go.
		for _ in 0..iterations {
			COUNTER.fetch_add(1, Ordering::SeqCst);
			sched::yield_now();
		}
		DONE.fetch_add(1, Ordering::SeqCst);
	}
	let threads = 4u32;
	let iterations = 10u32;
	for _ in 0..threads {
		sched::spawn(worker, iterations as u64);
	}
	sched::run_until_idle();
	assert_eq!(DONE.load(Ordering::SeqCst), threads);
	assert_eq!(COUNTER.load(Ordering::SeqCst), threads * iterations);
}

// A CONTEXT SWITCH DOES NOT LOSE THE FLOATING-POINT STATE IT IS RESPONSIBLE FOR, on every target.
//
// One id, three bodies, because the three backends save DIFFERENT sets and a test that asked about
// the wrong one would be asking about something the kernel never promised: x86_64 saves the whole
// FPU/SSE state with `fxsave64`, aarch64 the callee-saved `d8..d15`, riscv64 the callee-saved
// `fs0..fs11`. Neither of the latter two saves vector registers or the FP control word, so the id
// lost the `xmm` it used to carry - what is asserted is that the saved set survives, and the saved
// set is the backend's to name. Getting this wrong is silent data corruption, which is why it is
// worth asserting on the two targets that had no equivalent at all.
crate::tagged_test!(
	#[cfg(target_arch = "x86_64")]
	scheduler_preserves_saved_fp_state,
	[Scheduler],
	id = "kernel.sched.scheduler_preserves_saved_fp_state",
	covers = ["kernel"]
);
#[cfg(target_arch = "x86_64")]
fn scheduler_preserves_saved_fp_state() {
	use core::arch::asm;
	use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
	static FAILED: AtomicBool = AtomicBool::new(false);
	static DONE: AtomicU32 = AtomicU32::new(0);
	extern "C" fn worker(value: u64) {
		unsafe { asm!("movq xmm15, {}", in(reg) value, options(nostack, preserves_flags)) };
		for _ in 0..64 {
			sched::yield_now();
			let mut observed: u64;
			unsafe { asm!("movq {}, xmm15", out(reg) observed, options(nostack, preserves_flags)) };
			if observed != value {
				FAILED.store(true, Ordering::SeqCst);
			}
		}
		DONE.fetch_add(1, Ordering::SeqCst);
	}
	FAILED.store(false, Ordering::SeqCst);
	DONE.store(0, Ordering::SeqCst);
	sched::spawn(worker, 0x1122_3344_5566_7788);
	sched::spawn(worker, 0x8877_6655_4433_2211);
	sched::run_until_idle();
	assert_eq!(DONE.load(Ordering::SeqCst), 2);
	assert!(!FAILED.load(Ordering::SeqCst), "one thread observed another thread's XMM state");
}

crate::tagged_test!(
	#[cfg(target_arch = "aarch64")]
	scheduler_preserves_saved_fp_state,
	[Scheduler],
	id = "kernel.sched.scheduler_preserves_saved_fp_state",
	covers = ["kernel"]
);
#[cfg(target_arch = "aarch64")]
fn scheduler_preserves_saved_fp_state() {
	use core::arch::asm;
	use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
	static FAILED: AtomicBool = AtomicBool::new(false);
	static DONE: AtomicU32 = AtomicU32::new(0);
	// `d8` and `d15` are the ends of the callee-saved range `switch_context` stores, so a switch
	// that dropped the block or mis-sized the frame shows up on one of them.
	extern "C" fn worker(value: u64) {
		unsafe {
			asm!("fmov d8, {}", "fmov d15, {}", in(reg) value, in(reg) !value, options(nostack, preserves_flags));
		}
		for _ in 0..64 {
			sched::yield_now();
			let low: u64;
			let high: u64;
			unsafe {
				asm!("fmov {}, d8", "fmov {}, d15", out(reg) low, out(reg) high, options(nostack, preserves_flags));
			}
			if low != value || high != !value {
				FAILED.store(true, Ordering::SeqCst);
			}
		}
		DONE.fetch_add(1, Ordering::SeqCst);
	}
	FAILED.store(false, Ordering::SeqCst);
	DONE.store(0, Ordering::SeqCst);
	sched::spawn(worker, 0x1122_3344_5566_7788);
	sched::spawn(worker, 0x8877_6655_4433_2211);
	sched::run_until_idle();
	assert_eq!(DONE.load(Ordering::SeqCst), 2);
	assert!(!FAILED.load(Ordering::SeqCst), "one thread observed another thread's d8/d15 state");
}

crate::tagged_test!(
	#[cfg(target_arch = "riscv64")]
	scheduler_preserves_saved_fp_state,
	[Scheduler],
	id = "kernel.sched.scheduler_preserves_saved_fp_state",
	covers = ["kernel"]
);
#[cfg(target_arch = "riscv64")]
fn scheduler_preserves_saved_fp_state() {
	use core::arch::asm;
	use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
	static FAILED: AtomicBool = AtomicBool::new(false);
	static DONE: AtomicU32 = AtomicU32::new(0);
	// `fs0` and `fs11` are the ends of the callee-saved range `switch_context` stores.
	extern "C" fn worker(value: u64) {
		unsafe {
			asm!("fmv.d.x fs0, {}", "fmv.d.x fs11, {}", in(reg) value, in(reg) !value, options(nostack, preserves_flags));
		}
		for _ in 0..64 {
			sched::yield_now();
			let low: u64;
			let high: u64;
			unsafe {
				asm!("fmv.x.d {}, fs0", "fmv.x.d {}, fs11", out(reg) low, out(reg) high, options(nostack, preserves_flags));
			}
			if low != value || high != !value {
				FAILED.store(true, Ordering::SeqCst);
			}
		}
		DONE.fetch_add(1, Ordering::SeqCst);
	}
	FAILED.store(false, Ordering::SeqCst);
	DONE.store(0, Ordering::SeqCst);
	sched::spawn(worker, 0x1122_3344_5566_7788);
	sched::spawn(worker, 0x8877_6655_4433_2211);
	sched::run_until_idle();
	assert_eq!(DONE.load(Ordering::SeqCst), 2);
	assert!(!FAILED.load(Ordering::SeqCst), "one thread observed another thread's fs0/fs11 state");
}

crate::tagged_test!(preemption_preempts_a_cpu_bound_thread, [Scheduler], id = "kernel.sched.preemption_preempts_a_cpu_bound_thread", covers = ["kernel"]);
fn preemption_preempts_a_cpu_bound_thread() {
	use core::sync::atomic::{AtomicBool, Ordering};
	static STOP: AtomicBool = AtomicBool::new(false);
	static MATE_RAN: AtomicBool = AtomicBool::new(false);
	// A CPU-bound thread that never yields: it spins until another thread sets STOP.
	// Only timer-driven preemption can let that other thread run, so without
	// preemption this spins forever and hangs the test.
	extern "C" fn hog(_arg: u64) {
		while !STOP.load(Ordering::SeqCst) {
			core::hint::spin_loop();
		}
	}
	// The cohabiting thread records that it ran, then releases the hog so the run
	// queue can drain.
	extern "C" fn mate(_arg: u64) {
		MATE_RAN.store(true, Ordering::SeqCst);
		STOP.store(true, Ordering::SeqCst);
	}
	STOP.store(false, Ordering::SeqCst);
	MATE_RAN.store(false, Ordering::SeqCst);
	// Both land on this core's run queue; the hog runs first and never yields.
	sched::spawn(hog, 0);
	sched::spawn(mate, 0);
	sched::run_until_idle();
	assert!(MATE_RAN.load(Ordering::SeqCst), "the cohabiting thread never ran: the never-yielding thread was not preempted");
}

crate::tagged_test!(a_remote_spawn_wakes_a_halted_core_without_waiting_for_the_tick, [Scheduler], id = "kernel.sched.a_remote_spawn_wakes_a_halted_core_without_waiting_for_the_tick", covers = ["kernel"]);
fn a_remote_spawn_wakes_a_halted_core_without_waiting_for_the_tick() {
	use core::sync::atomic::{AtomicU64, Ordering};
	static RAN_AT: AtomicU64 = AtomicU64::new(0);
	extern "C" fn stamp(_arg: u64) {
		RAN_AT.store(1, Ordering::SeqCst);
	}
	// THE THREAD IS GONE, not merely finished: its core has dropped it, so its Domain charge is back and the
	// next test starts from a machine this one left as it found it.
	fn gone(thread: alloc::sync::Arc<crate::object::thread::Thread>) {
		let mut spins = 0u64;
		while alloc::sync::Arc::strong_count(&thread) > 1 {
			core::hint::spin_loop();
			spins += 1;
			assert!(spins < 20_000_000_000, "a finished remote spawn was never reaped by its core");
		}
	}
	// Spin until the stamp, for at most `ticks` ticks; whether it came.
	fn ran_within(ticks: u64) -> bool {
		let give_up = arch::apic::ticks() + ticks;
		while RAN_AT.load(Ordering::SeqCst) == 0 {
			if arch::apic::ticks() >= give_up {
				return false;
			}
			core::hint::spin_loop();
		}
		true
	}
	if smp::cpu_count() < 2 {
		return;
	}
	// THE WAKE IS THE ONLY THING THAT BRINGS AN IDLE CORE TO QUEUED WORK NOW. It used to be the faster of two:
	// a halted core without the IPI picked the thread up at its next 100 Hz tick, so this test measured the
	// IPI's saving against half a tick period - which emulation made a coin toss, and the history of this test
	// is three attempts at a threshold. An idle core's timer is a one-shot for nothing at all now, so the
	// property is exact rather than a margin: WITH the wake the thread runs, and WITHOUT it it does not run
	// until the wake is sent.
	//
	// A warmup trip whose result is not counted: the first cross-core spawn pays one-time costs.
	RAN_AT.store(0, Ordering::SeqCst);
	let warmup = sched::spawn_on(1, stamp, 0);
	assert!(ran_within(1_000), "a woken remote spawn ran");
	gone(warmup);
	// Twenty woken trips, each of which must arrive.
	let start = arch::tsc::now();
	for _ in 0..20 {
		RAN_AT.store(0, Ordering::SeqCst);
		let thread = sched::spawn_on(1, stamp, 0);
		assert!(ran_within(1_000), "every woken remote spawn runs");
		gone(thread);
	}
	let woken = arch::tsc::now().wrapping_sub(start);
	crate::serial_println!("    twenty woken remote spawns: {woken} cycles");
	// THE CONTROL. Nothing else may wake core 1 meanwhile: output left in the serial ring caps an idle
	// core's sleep at a tick, so the ring is emptied first and core 1 given time to settle into a halt
	// with no timer at all - and nothing is printed until the control is over.
	arch::serial::drain_sync();
	let settle = arch::apic::ticks() + 3;
	while arch::apic::ticks() < settle {
		core::hint::spin_loop();
	}
	RAN_AT.store(0, Ordering::SeqCst);
	let control = sched::spawn_on_unwoken(1, stamp, 0);
	let unwoken_ran = ran_within(10);
	// AND NOW THE WAKE, which is all that is missing.
	crate::idle::wake_core(1);
	let woken_ran = ran_within(1_000);
	gone(control);
	assert!(!unwoken_ran, "a thread queued on an idle core without the wake ran within ten ticks - the core is still taking a tick it should not");
	assert!(woken_ran, "and it ran once the wake was sent");
	crate::serial_println!("    an unwoken remote spawn waited ten ticks unrun on an idle core, and ran once woken");
}

crate::tagged_test!(a_bounded_drain_gives_up_on_a_thread_that_keeps_requeueing_itself, [Scheduler, Kernel], id = "kernel.sched.a_bounded_drain_gives_up_on_a_thread_that_keeps_requeueing_itself", covers = ["kernel"]);
fn a_bounded_drain_gives_up_on_a_thread_that_keeps_requeueing_itself() {
	// THE HALF A CAPPED WAIT DOES NOT COVER.
	//
	// `run_until_idle` is `while !run_queue.is_empty() { reschedule(Requeue) }` and only THEN a
	// bounded wait. A thread that yields and requeues itself keeps the queue non-empty for as long
	// as it likes, so a caller that bounded only the wait would have bounded nothing against exactly
	// the workload a boot failing to settle produces.
	//
	// AND THE DRAIN CANNOT CHECK ITS OWN DEADLINE EITHER, which is what this test proved by hanging
	// for three minutes when it was written that way: `reschedule` stashes the pump's stack in the
	// core's IDLE slot rather than requeueing it as a thread, so the pump resumes only when
	// `pop_front()` finds nothing. The deadline lives on `CpuSched` and is read where the switch is
	// decided.
	use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
	static STOP: AtomicBool = AtomicBool::new(false);
	static SPINS: AtomicU64 = AtomicU64::new(0);
	extern "C" fn yielder(_arg: u64) {
		while !STOP.load(Ordering::SeqCst) {
			SPINS.fetch_add(1, Ordering::SeqCst);
			sched::yield_now();
		}
	}
	STOP.store(false, Ordering::SeqCst);
	SPINS.store(0, Ordering::SeqCst);
	sched::spawn(yielder, 0);
	let deadline = arch::apic::ticks() + 3;
	let idled = sched::run_until_idle_until(deadline);
	assert!(!idled, "a thread that requeues itself never lets the queue empty, so this cannot have idled");
	assert!(arch::apic::ticks() >= deadline, "and it came back because the deadline passed");
	assert!(SPINS.load(Ordering::SeqCst) > 0, "the thread did run - this is a bounded drain, not a refused spawn");
	// Let it finish so the queue is clean for whatever runs next.
	STOP.store(true, Ordering::SeqCst);
	sched::run_until_idle();

	// A SOLE NON-YIELDING THREAD must give the bootstrap caller its deadline too. Its finite fallback makes a
	// kernel with the old sole-thread timer shortcut fail this assertion rather than hang the test suite.
	static BUSY_ENDED: AtomicBool = AtomicBool::new(false);
	static BUSY_UNTIL: AtomicU64 = AtomicU64::new(0);
	extern "C" fn busy(_arg: u64) {
		while !STOP.load(Ordering::SeqCst) && arch::apic::ticks() < BUSY_UNTIL.load(Ordering::SeqCst) {
			core::hint::spin_loop();
		}
		BUSY_ENDED.store(true, Ordering::SeqCst);
	}
	STOP.store(false, Ordering::SeqCst);
	BUSY_ENDED.store(false, Ordering::SeqCst);
	let worker = sched::spawn(busy, 0);
	let deadline = arch::apic::ticks() + 3;
	let fallback = deadline + 20;
	BUSY_UNTIL.store(fallback, Ordering::SeqCst);
	let idled = sched::run_until_idle_until(deadline);
	let returned_at = arch::apic::ticks();
	let ended_before_stop = BUSY_ENDED.load(Ordering::SeqCst);
	STOP.store(true, Ordering::SeqCst);
	sched::run_until_idle_until(fallback + 3);
	assert!(BUSY_ENDED.load(Ordering::SeqCst), "the finite busy worker was stopped and drained");
	drop(worker);
	assert!(!idled, "a sole busy thread did not let the bounded drain idle");
	assert!(returned_at >= deadline && returned_at < fallback, "the pump returned at its deadline, before the busy worker's fallback: deadline {deadline}, returned {returned_at}, fallback {fallback}");
	assert!(!ended_before_stop, "the bounded pump returned while its sole non-yielding worker was still running");
}

crate::tagged_test!(a_drain_that_never_empties_still_expires_timed_waits, [Scheduler, Kernel], id = "kernel.sched.a_drain_that_never_empties_still_expires_timed_waits", covers = ["kernel"]);
fn a_drain_that_never_empties_still_expires_timed_waits() {
	// THE BOOT CORE THAT NEVER IDLES. Deadlines are scanned only by the bounded drain, and only once
	// its queue is empty - so a core kept busy by a thread that always requeues itself never reached a
	// scan, and every timed wait on the machine waited for ever: a capture loop's half-second sleep,
	// every RPC deadline behind it. A window that ends with the queue still full scans before it
	// returns, so the sleeper here wakes while the yielder is still running.
	use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
	static STOP: AtomicBool = AtomicBool::new(false);
	static WOKE: AtomicBool = AtomicBool::new(false);
	static SPINS: AtomicU64 = AtomicU64::new(0);
	extern "C" fn yielder(_arg: u64) {
		while !STOP.load(Ordering::SeqCst) {
			SPINS.fetch_add(1, Ordering::SeqCst);
			sched::yield_now();
		}
	}
	extern "C" fn sleeper(_arg: u64) {
		// A koid nothing ever signals, so only the deadline can end this wait.
		sched::block_on(u64::MAX, arch::apic::ticks() + 2);
		WOKE.store(true, Ordering::SeqCst);
	}
	STOP.store(false, Ordering::SeqCst);
	WOKE.store(false, Ordering::SeqCst);
	SPINS.store(0, Ordering::SeqCst);
	sched::spawn(yielder, 0);
	sched::spawn(sleeper, 0);
	for _ in 0..8 {
		let idled = sched::run_until_idle_until(arch::apic::ticks() + 1);
		assert!(!idled, "the yielder keeps the queue from emptying, so no window can idle");
		if WOKE.load(Ordering::SeqCst) {
			break;
		}
	}
	let woke = WOKE.load(Ordering::SeqCst);
	let spins = SPINS.load(Ordering::SeqCst);
	STOP.store(true, Ordering::SeqCst);
	sched::run_until_idle();
	assert!(spins > 0, "the yielder did run, so the queue really was busy");
	assert!(woke, "a timed wait expired while its core never emptied its queue");
	crate::serial_println!("    a two-tick wait woke within eight one-tick windows of a queue that never emptied");
}

crate::tagged_test!(a_bounded_wait_wakes_on_the_callers_window_and_not_the_nearest_timer, [Scheduler, Kernel], id = "kernel.sched.a_bounded_wait_wakes_on_the_callers_window_and_not_the_nearest_timer", covers = ["kernel"]);
fn a_bounded_wait_wakes_on_the_callers_window_and_not_the_nearest_timer() {
	// THE OTHER HALF: a thread that WAITS past the window.
	//
	// With nothing runnable, the wait sleeps to the nearest progress deadline - and if that is
	// further away than the caller's window, sleeping to it overshoots by the difference. So the
	// wait sleeps to whichever comes first, and this is the case where they differ.
	use core::sync::atomic::{AtomicBool, Ordering};
	static WOKE: AtomicBool = AtomicBool::new(false);
	extern "C" fn sleeper(_arg: u64) {
		// A koid nothing ever signals, so only the deadline can end this wait.
		sched::block_on(u64::MAX, arch::apic::ticks() + 500);
		WOKE.store(true, Ordering::SeqCst);
	}
	WOKE.store(false, Ordering::SeqCst);
	sched::spawn(sleeper, 0);
	// Let it reach the block, so the run queue is empty and the wait is what runs.
	let settle = arch::apic::ticks() + 2;
	sched::run_until_idle_until(settle);
	let deadline = arch::apic::ticks() + 3;
	let idled = sched::run_until_idle_until(deadline);
	let after = arch::apic::ticks();
	assert!(!idled, "a thread blocked on a far deadline is not an idle machine");
	assert!(after >= deadline, "the wait returned at the window");
	assert!(after < deadline + 100, "and NOT at the sleeper's own deadline, which is hundreds of ticks away: got {after}, window ended at {deadline}");
	assert!(!WOKE.load(Ordering::SeqCst), "the sleeper has not been woken - this measured the wait, not its subject");
}

crate::tagged_test!(scheduler_runs_across_cores, [Scheduler], id = "kernel.sched.scheduler_runs_across_cores", covers = ["kernel"]);
fn scheduler_runs_across_cores() {
	use core::sync::atomic::{AtomicU32, Ordering};
	static CROSS: AtomicU32 = AtomicU32::new(0);
	extern "C" fn application_processor_worker(_arg: u64) {
		CROSS.fetch_add(1, Ordering::SeqCst);
	}
	// Spawn one thread onto every application processor; each runs the worker in
	// its idle loop. With a single core this is a no-op and the test trivially
	// holds.
	let other_cores = smp::cpu_count() - 1;
	for cpu in 1..smp::cpu_count() {
		sched::spawn_on(cpu, application_processor_worker, 0);
	}
	// Wait (bounded) for every AP to run its thread on its own core.
	let mut spins = 0u64;
	while (CROSS.load(Ordering::SeqCst) as usize) < other_cores {
		core::hint::spin_loop();
		spins += 1;
		assert!(spins < 2_000_000_000, "AP threads did not run");
	}
	assert_eq!(CROSS.load(Ordering::SeqCst) as usize, other_cores);
}

crate::tagged_test!(a_listed_thread_says_whether_it_ran_and_where_it_resumes, [Scheduler, Kernel], id = "kernel.sched.a_listed_thread_says_whether_it_ran_and_where_it_resumes", covers = ["kernel"]);
fn a_listed_thread_says_whether_it_ran_and_where_it_resumes() {
	// WHAT THE LIST OF A BOOT THAT STOPPED SAYS ABOUT A THREAD, checked against a thread whose history is known.
	//
	// The fifth aarch64 stall (2026-11-13) left SystemManager's one thread queued on the boot core for a whole window
	// with nothing parked anywhere, and the list could not say whether that thread had never run or had run and got
	// nowhere - two different defects. Now each listed thread says how often a core switched to it and where it would
	// resume, and a thread created and never started, which no run queue and no wait holds, is named by a walk of
	// every Domain. Each half is asked here of a thread that is first only created - in a CHILD Domain, which a walk
	// of the root's own processes would pass over - and then started and run.
	use crate::object::KernelObject;
	use crate::object::address_space::AddressSpace;
	use crate::object::domain::Domain;
	use crate::object::process::Process;
	use core::sync::atomic::{AtomicBool, Ordering};
	static STOP: AtomicBool = AtomicBool::new(false);
	extern "C" fn yielder(_arg: u64) {
		while !STOP.load(Ordering::SeqCst) {
			sched::yield_now();
		}
	}
	STOP.store(false, Ordering::SeqCst);
	let domain = Domain::new_child(&sched::root_domain(), 64 << 20, 64, 8).expect("a child Domain");
	let process = Process::new(AddressSpace::kernel(), domain).expect("a test process");
	let thread = sched::thread_create_suspended(process, yielder, 0).expect("a suspended thread");
	let koid = thread.header().koid();
	let mut found = [0u64; 64];

	assert_eq!(thread.run_record(), (0, 0), "a thread no core has switched to says it never ran");
	assert_eq!(arch::context::resume_point(thread.kstack_ptr_load()), arch::context::trampoline_address(), "and it resumes at its first instruction");
	let listed = sched::unstarted_threads(&mut found);
	assert!(found[..listed.min(found.len())].contains(&koid), "a thread created and never started, in a child Domain, is named by the walk ({listed} named)");

	let before = arch::apic::ticks();
	assert!(sched::thread_start(thread.clone()), "started");
	let listed = sched::unstarted_threads(&mut found);
	assert!(!found[..listed.min(found.len())].contains(&koid), "and once started it is no longer named as never started");
	// It yields on every pass, so the bounded drain hands it the core and takes it back at the deadline - queued again,
	// parked inside its yield.
	sched::run_until_idle_until(arch::apic::ticks() + 3);
	let (runs, last) = thread.run_record();
	assert!(runs > 0, "a thread the drain ran says a core switched to it");
	assert!(last >= before, "at a tick of this run: {last}, the test began at {before}");
	assert_ne!(arch::context::resume_point(thread.kstack_ptr_load()), arch::context::trampoline_address(), "and a thread that ran resumes where it stopped, not at its first instruction");

	STOP.store(true, Ordering::SeqCst);
	sched::run_until_idle();
}

// A LOOP A TICK CAN BE FOUND IN, with its bounds: `tick_probe_spin(flag)` goes round while the word at `flag` is zero.
// Assembly, so the loop is these instructions whatever the build's optimisation: the test kernel is unoptimised, and a
// loop written in Rust would spend its time in calls, where the tick would find it instead.
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(".section .text.tick_probe_spin, \"ax\"", ".balign 4", ".global tick_probe_spin", "tick_probe_spin:", "1:", "ldr x1, [x0]", "cbz x1, 1b", "ret", ".global tick_probe_spin_end", "tick_probe_spin_end:", ".previous");
#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(".section .text.tick_probe_spin, \"ax\"", ".balign 4", ".global tick_probe_spin", "tick_probe_spin:", "1:", "ld t0, 0(a0)", "beqz t0, 1b", "ret", ".global tick_probe_spin_end", "tick_probe_spin_end:", ".previous");
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(".section .text.tick_probe_spin, \"ax\"", ".balign 16", ".global tick_probe_spin", "tick_probe_spin:", "2:", "pause", "cmp qword ptr [rdi], 0", "je 2b", "ret", ".global tick_probe_spin_end", "tick_probe_spin_end:", ".previous");

unsafe extern "C" {
	fn tick_probe_spin(flag: *const u64);
	static tick_probe_spin_end: u8;
}

crate::tagged_test!(a_listed_thread_says_where_the_tick_found_it, [Scheduler, Kernel], id = "kernel.sched.a_listed_thread_says_where_the_tick_found_it", covers = ["kernel"]);
fn a_listed_thread_says_where_the_tick_found_it() {
	// WHERE A THREAD THAT GOT NOWHERE WENT ROUND, asked of a thread whose loop is known (2026-11-15).
	//
	// The sixth aarch64 stall's list said SystemManager's thread was switched to 38912 times in its window and never
	// waited, and could not say where it went round. Now each listed thread says where the ticks found it - the last
	// four instructions, the link register, the stack pointer - and, for one a tick took off its core, the code on its
	// stack above that point; each core says how many system calls it dispatched and the last one's number; and every
	// process is listed by its Domain with its threads, so one stopped before its first thread is named. Each is asked
	// here: of a kernel thread going round a loop of known bounds, called through two known functions, in a process of a
	// child Domain beside a process given no thread at all.
	use crate::object::KernelObject;
	use crate::object::address_space::AddressSpace;
	use crate::object::domain::Domain;
	use crate::object::process::Process;
	use core::sync::atomic::{AtomicU64, Ordering};
	static RELEASE: AtomicU64 = AtomicU64::new(0);
	static ROUNDS: AtomicU64 = AtomicU64::new(0);
	extern "C" fn spinner(_arg: u64) {
		// TWO KILOBYTES OF STACK between the thread's first frames and the loop, so the code on the stack nearest the
		// loop - the return into this function, which `near` keeps - lies far below the stack's top: a read begun
		// anywhere but at the stack pointer the tick found would meet the bootstrap's frames there instead.
		let pad = core::hint::black_box([0u8; 2048]);
		near(RELEASE.as_ptr());
		core::hint::black_box(&pad);
		ROUNDS.fetch_add(1, Ordering::SeqCst);
	}
	extern "C" fn near(flag: *const u64) {
		// SAFETY: the flag is a static, read by the loop until the test releases it.
		unsafe { tick_probe_spin(flag) };
		// After the loop, so the call above is no tail call: this frame keeps its return into the spinner.
		ROUNDS.fetch_add(0, Ordering::SeqCst);
	}
	RELEASE.store(0, Ordering::SeqCst);
	ROUNDS.store(0, Ordering::SeqCst);
	let domain = Domain::new_child(&sched::root_domain(), 64 << 20, 64, 8).expect("a child Domain");
	let process = Process::new(AddressSpace::kernel(), domain.clone()).expect("a test process");
	let empty = Process::new(AddressSpace::kernel(), domain).expect("a process with no thread");
	let thread = sched::thread_create_suspended(process.clone(), spinner, 0).expect("a suspended thread");

	assert_eq!(sched::process_listed(process.header().koid()), Some(1), "a process in a child Domain is listed with its one thread");
	assert_eq!(sched::process_listed(empty.header().koid()), Some(0), "and a process given no thread is listed with none");

	assert!(sched::thread_start(thread.clone()), "started");
	// Until the ticks have found it going round, and one of them took it off this core.
	let mut drains = 0;
	while !(thread.tick_record().preempted && thread.tick_record().count >= 2) {
		sched::run_until_idle_until(arch::apic::ticks() + 3);
		drains += 1;
		assert!(drains < 100, "no tick found the spinner and took it off its core in {drains} drains");
	}
	let record = thread.tick_record();
	let start = tick_probe_spin as *const () as usize as u64;
	let end = &raw const tick_probe_spin_end as u64;
	assert!(!record.user, "a kernel thread is found in the kernel");
	assert!((start..end).contains(&record.at[0]) && (start..end).contains(&record.at[1]), "the last two ticks found it in its loop ({start:#x}..{end:#x}): {:#x}, {:#x}", record.at[0], record.at[1]);
	#[cfg(not(target_arch = "x86_64"))]
	{
		let caller = near as *const () as usize as u64;
		assert!((caller..caller + 256).contains(&record.link), "its link register holds the return into the function that called the loop ({caller:#x}): {:#x}", record.link);
	}
	// The code on its stack above the loop names the spinner, two kilobytes below the stack's top: the return `near`
	// keeps, which only a read from the stack pointer the tick found reaches.
	let mut callers = [0u64; 8];
	let found = sched::callers_of(&thread, &record, &mut callers);
	let caller = spinner as *const () as usize as u64;
	let (base, bytes) = thread.kstack_region();
	assert!(record.sp + 2048 <= base + bytes as u64, "the loop runs two kilobytes below the top of the stack: {:#x} in {base:#x}..{:#x}", record.sp, base + bytes as u64);
	assert!(callers[..found].iter().any(|at| (caller..caller + 1024).contains(at)), "the code on its stack above the loop names the spinner that called it through `near` ({caller:#x}): {:x?}", &callers[..found]);

	// And a core counts the system calls it dispatches, and keeps the last one's number.
	let cpu = sched::current_cpu_id();
	let (before, _) = sched::syscalls_on(cpu);
	// SAFETY: SYS_CLOCK_MONO_NS takes no argument and answers the clock - a call whose number is not zero, which an
	// unrecorded number would read as.
	unsafe { arch::syscall::invoke(crate::syscall::SYS_CLOCK_MONO_NS, 0, 0, 0, 0) };
	let (after, last) = sched::syscalls_on(cpu);
	assert_eq!((after - before, last), (1, crate::syscall::SYS_CLOCK_MONO_NS), "a system call dispatched on this core is counted on it, with its number");

	// And the lists themselves, as a boot that stopped prints them - for the log, not asserted here.
	sched::dump_cores("the tick-record test");
	sched::dump_processes("the tick-record test");

	RELEASE.store(1, Ordering::SeqCst);
	sched::run_until_idle();
	assert_eq!(ROUNDS.load(Ordering::SeqCst), 1, "the spinner left its loop once released");
}
