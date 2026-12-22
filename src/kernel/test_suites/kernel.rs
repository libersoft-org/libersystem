use super::*;

tagged_test!(a_translation_is_not_a_permission, [Memory, Syscall], id = "kernel.kernel.a_translation_is_not_a_permission", covers = ["kernel"]);
fn a_translation_is_not_a_permission() {
	// `user_buf_ok` asked only whether an address TRANSLATED. A ring-3 caller could
	// therefore hand the kernel a pointer into a page it cannot itself reach - a
	// kernel-only page in its own address space - and the kernel would read or write it on
	// the caller's behalf. And a read-only page was accepted as the destination of a
	// copy-out, where the write faults in ring 0, which this kernel stops on.
	use crate::arch::paging::{PRESENT, USER, WRITABLE, translate_flags};
	use crate::object::address_space::AddressSpace;

	let space = AddressSpace::create().expect("address space");
	let frame = crate::mem::frame::allocate().expect("a frame");
	let at = 0x50_0000u64;

	// kernel-only: present, not USER.
	space.try_map(at, frame, PRESENT | WRITABLE).expect("a kernel mapping");
	let flags = translate_flags_in(&space, at);
	assert!(flags.is_some_and(|f| f & PRESENT != 0), "the page is mapped");
	assert!(flags.is_some_and(|f| f & USER == 0), "and it is not reachable from ring 3");
	assert_eq!(space.unmap(at), Some(frame));

	// user, read-only: reachable, not writable.
	space.try_map(at, frame, PRESENT | USER).expect("a read-only user mapping");
	let flags = translate_flags_in(&space, at);
	assert!(flags.is_some_and(|f| f & USER != 0), "a user page is reachable");
	assert!(flags.is_some_and(|f| f & WRITABLE == 0), "and a read-only one is not a destination");
	assert_eq!(space.unmap(at), Some(frame));

	// and an unmapped address answers nothing at all.
	assert!(translate_flags_in(&space, at).is_none(), "an unmapped address has no flags");
	assert!(translate_flags(0x7fff_0000_0000).is_none(), "nor does one nothing ever mapped");

	unsafe { crate::mem::frame::deallocate(frame) };
}

// `translate_flags` reads the ACTIVE tables, so a mapping made in another address space
// has to be looked at with that space installed. Switching is what a real caller does
// implicitly by being the thread that owns the space.
fn translate_flags_in(space: &alloc::sync::Arc<crate::object::address_space::AddressSpace>, va: u64) -> Option<u64> {
	let previous = crate::arch::context::read_cr3();
	unsafe { crate::arch::context::write_cr3(space.cr3()) };
	let flags = crate::arch::paging::translate_flags(va);
	unsafe { crate::arch::context::write_cr3(previous) };
	flags
}

tagged_test!(a_shootdown_is_answered_by_every_other_core, [Memory, Scheduler, Smp], id = "kernel.kernel.a_shootdown_is_answered_by_every_other_core", covers = ["kernel"]);
fn a_shootdown_is_answered_by_every_other_core() {
	// Every port invalidated its OWN translations and told nobody, so a frame could go
	// back to the allocator while another core still held a translation for it - and that
	// core went on writing through it into whatever the frame became next.
	//
	// What this asserts is the property that makes the frame safe to release: the request
	// RETURNS, and it returns because every other core answered rather than because the
	// wait gave up. A shootdown that times out prints; a shootdown that completes does
	// not, so the run is silent when this passes.
	let cores = crate::smp::cpu_count();
	// Ten in a row, so a single lucky interleaving does not carry the test.
	for _ in 0..10 {
		crate::mem::tlb::shootdown();
	}
	assert!(cores >= 1, "the machine reports at least one core");
	// and it is safe from a core with nothing else to do, which is the state most of the
	// other cores are in when a process is torn down.
	crate::sched::run_until_idle();
	crate::mem::tlb::shootdown();
}

tagged_test!(a_capability_transfer_moves_it_exactly_once, [Process, Syscall, Ipc], id = "kernel.kernel.a_capability_transfer_moves_it_exactly_once", covers = ["kernel"]);
fn a_capability_transfer_moves_it_exactly_once() {
	// A transfer was a clone under the lock, a send, and then a re-lookup and a `close`
	// whose result was DISCARDED. Two ways that mints a capability without the
	// `DUPLICATE` right, and the second needs no race at all: name the same handle twice
	// in one batch and each is cloned independently, then the close runs twice and the
	// second failure is thrown away.
	use crate::object::channel::Channel;
	use crate::object::handle::{Handle, HandleTable};
	use crate::object::rights::Rights;

	let mut table = HandleTable::new();
	let (carried, _peer) = Channel::create();
	let handle = table.insert_object(carried, Rights::ALL);

	// Taking it MOVES it: the handle is dead immediately, with no window in which it
	// still names anything.
	let cap = table.take(handle, Rights::TRANSFER).expect("the first take succeeds");
	assert!(table.take(handle, Rights::TRANSFER).is_err(), "a taken handle names nothing");
	assert!(table.rights_of(handle).is_err(), "and cannot be inspected either");

	// Putting it back gives a NEW handle - the old slot generation died with the take -
	// which is the honest outcome of a move that had to be undone.
	let returned = table.put_back(cap);
	assert_ne!(returned.raw(), handle.raw(), "a returned capability arrives under a new handle");
	assert!(table.rights_of(returned).is_ok(), "and that handle works");

	// The duplicate-in-one-batch case. The syscall refuses it on this predicate, which is
	// tested directly rather than through the call: this context has no current thread,
	// so the syscall cannot reach its own check.
	assert!(crate::syscall::has_repeat(&[7, 9, 7]), "a repeated handle is a repeat");
	assert!(crate::syscall::has_repeat(&[4, 4]), "even two of them");
	assert!(!crate::syscall::has_repeat(&[1, 2, 3, 4]), "and distinct handles are not");
	assert!(!crate::syscall::has_repeat(&[]), "nor is an empty array");
	let _ = Handle::from_raw(returned.raw());
}

tagged_test!(mapping_over_a_live_page_is_refused_not_performed, [Memory, Process], id = "kernel.kernel.mapping_over_a_live_page_is_refused_not_performed", covers = ["kernel"]);
fn mapping_over_a_live_page_is_refused_not_performed() {
	// The leaf write was unconditional, so mapping over an existing page silently
	// replaced it and the frame that was there was simply lost - no owner, no error, no
	// way to notice. A second process load overwrote the first, two stack faults could
	// overwrite each other, and one loader's rollback could unmap another's page.
	use crate::arch::paging::{PRESENT, USER, WRITABLE};
	use crate::object::address_space::AddressSpace;

	let space = AddressSpace::create().expect("address space");
	let first = crate::mem::frame::allocate().expect("a frame");
	let second = crate::mem::frame::allocate().expect("another frame");
	let at = 0x40_0000u64;

	assert!(space.try_map(at, first, PRESENT | USER | WRITABLE).is_ok(), "the first mapping is made");
	assert!(space.try_map(at, second, PRESENT | USER | WRITABLE).is_err(), "the second must be refused, not performed");
	// and the first mapping is untouched, which is the half that matters: a refusal that
	// damaged the existing entry would be no better than the overwrite.
	assert_eq!(space.unmap(at), Some(first), "the original frame is still the one mapped there");
	// with the page free again, the same address maps fine - the refusal is about the
	// mapping being live, not about the address.
	assert!(space.try_map(at, second, PRESENT | USER | WRITABLE).is_ok(), "an unmapped address still maps");
	assert_eq!(space.unmap(at), Some(second));

	unsafe { crate::mem::frame::deallocate(first) };
	unsafe { crate::mem::frame::deallocate(second) };
}

tagged_test!(duplicating_a_handle_is_charged_like_any_other_install, [Process, Syscall], id = "kernel.kernel.duplicating_a_handle_is_charged_like_any_other_install", covers = ["kernel"]);
fn duplicating_a_handle_is_charged_like_any_other_install() {
	// `duplicate` finished with the UNBOUNDED insert, so a process holding one duplicable
	// handle could pass its handle limit indefinitely just by asking. Worse than the count
	// itself: other checks bound themselves by "how many handles the caller holds", which
	// made them bounded by nothing.
	use crate::object::channel::Channel;
	use crate::object::domain::Domain;
	use crate::object::handle::{Handle, HandleError, HandleTable};
	use crate::object::rights::Rights;

	// a domain whose handle limit is four, so the quota is reached in a few steps.
	let domain = Domain::new_child(&Domain::root(), u64::MAX, 4, u64::MAX).expect("a live parent takes a child");
	let mut table = HandleTable::new();
	table.set_domain(domain);
	let (channel, _peer) = Channel::create();
	let first = table.try_insert_object(channel, Rights::ALL).expect("the first handle fits");

	// duplicate until the quota says no, and it must say no rather than growing forever.
	let mut made = 0;
	loop {
		match table.duplicate(first, Rights::ALL) {
			Ok(_) => {
				made += 1;
				assert!(made < 64, "duplicate must stop at the quota, not run away");
			}
			Err(HandleError::LimitReached) => break,
			Err(other) => panic!("unexpected error from duplicate: {other:?}"),
		}
	}
	assert_eq!(made, 3, "one original plus three duplicates fills a limit of four");
	let _ = table.close(Handle::from_raw(first.raw()));
}

tagged_test!(the_last_thread_out_is_decided_by_a_counter_not_a_snapshot, [Process, Scheduler], id = "kernel.kernel.the_last_thread_out_is_decided_by_a_counter_not_a_snapshot", covers = ["kernel"]);
fn the_last_thread_out_is_decided_by_a_counter_not_a_snapshot() {
	// Whether a thread is the last one out was read from a snapshot of the OTHER live
	// threads. Two threads exiting at the same time each saw the other, neither called
	// itself the last, and the process was never finalised - alive forever, with `wait`
	// never returning and its handles never closing.
	//
	// The interleaving that does it cannot be forced from here, so what is tested is the
	// property that makes it impossible: the decision is a counter, and exactly one caller
	// gets it however many arrive.
	use crate::object::address_space::AddressSpace;
	use crate::object::process::Process;

	extern "C" fn nothing(_: u64) {}

	let space = AddressSpace::create().expect("address space");
	let process = Process::new(space, crate::object::domain::Domain::root()).expect("a test process");

	// four threads registered, four exits, exactly one "you were the last".
	let threads: alloc::vec::Vec<_> = (0..4).map(|_| crate::object::thread::Thread::new(nothing, 0, process.clone()).expect("a thread")).collect();
	assert_eq!(threads.len(), 4);
	let lasts = (0..4).filter(|_| process.thread_exited()).count();
	assert_eq!(lasts, 1, "exactly one thread may be told it was the last");

	// and it is the final one, not whichever ran first.
	let process2 = Process::new(AddressSpace::create().expect("address space"), crate::object::domain::Domain::root()).expect("a test process");
	let _t: alloc::vec::Vec<_> = (0..2).map(|_| crate::object::thread::Thread::new(nothing, 0, process2.clone()).expect("a thread")).collect();
	assert!(!process2.thread_exited(), "the first of two is not the last");
	assert!(process2.thread_exited(), "the second of two is");
}

tagged_test!(a_syscall_may_not_ask_the_kernel_for_an_unbounded_allocation, [Syscall, Memory], id = "kernel.kernel.a_syscall_may_not_ask_the_kernel_for_an_unbounded_allocation", covers = ["kernel"]);
fn a_syscall_may_not_ask_the_kernel_for_an_unbounded_allocation() {
	// Every allocation the kernel sizes from a userspace number used to be a plain `vec!`
	// with no ceiling above it: one syscall could name a length and the kernel would try
	// to satisfy it, answering exhaustion through the allocation-error handler rather
	// than with an error code.
	//
	// The buffer here is deliberately real and small - what is being tested is that the
	// LENGTH is refused before anything is allocated, so `user_buf_ok` never even runs.
	// Every one of these is refused on the LENGTH alone, before a handle is resolved or a
	// lock is taken - which is why the handle below is 0 and the buffer is 64 bytes.
	let buf = [0u8; 64];

	assert_eq!(crate::syscall::syscall_dispatch(abi::SYS_CHANNEL_SEND, 0, buf.as_ptr() as u64, abi::MAX_MESSAGE_BYTES as u64 + 1, 0) as i64, crate::syscall::ERR_INVALID, "a message larger than the ABI allows is refused, not attempted");
	assert_eq!(crate::syscall::syscall_dispatch(abi::SYS_PROCESS_LOAD, 0, buf.as_ptr() as u64, abi::MAX_ELF_BYTES as u64 + 1, 0) as i64, crate::syscall::ERR_INVALID, "an ELF larger than the ABI allows is refused before the handle is even resolved");
	assert_eq!(crate::syscall::syscall_dispatch(abi::SYS_WAIT_ANY, buf.as_ptr() as u64, abi::MAX_WAIT_HANDLES as u64 + 1, 0, 0) as i64, crate::syscall::ERR_INVALID, "a wait set larger than the ABI allows is refused");
	// That the ceilings do not simply refuse everything is not asserted here - this
	// context has no current thread, so an ordinary send cannot get far enough to tell
	// the size check apart from the thread lookup. It is covered by the rest of the
	// suite, which sends real messages through these same paths in every service test.
}

tagged_test!(a_cpu_bound_ring3_thread_is_preempted, [Scheduler, Process], id = "kernel.kernel.a_cpu_bound_ring3_thread_is_preempted", covers = ["kernel"]);
fn a_cpu_bound_ring3_thread_is_preempted() {
	use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
	use mem::frame::{self, PAGE_SIZE};
	// The spinner's shared data page sits at a fixed USER address clear of the test
	// code and stack pages: [0] = stop flag, [8] = liveness counter.
	const SPIN_FLAG_VA: u64 = 0x0000_0000_4000_2000;
	static SPIN_FLAG_PHYS: AtomicU64 = AtomicU64::new(0);
	static SPIN_DONE: AtomicBool = AtomicBool::new(false);
	// Host thread for the ring-3 spinner: maps code + stack + the shared data page,
	// publishes the data frame for the releaser, and drops to ring 3. The spinner
	// makes NO syscall until released, so without ring-3 preemption it would own
	// this core forever and the test would hang.
	extern "C" fn spinner_body(_arg: u64) {
		let code = frame::allocate().expect("user code frame");
		let stack = frame::allocate().expect("user stack frame");
		let data = frame::allocate().expect("user data frame");
		// Zero the data page so the stop flag starts clear (a recycled frame is not).
		unsafe { core::ptr::write_bytes((mem::hhdm_offset() + data) as *mut u8, 0, PAGE_SIZE as usize) };
		let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
		arch::paging::map_page(USER_CODE_VA, code, flags);
		arch::paging::map_page(USER_STACK_VA, stack, flags | arch::paging::NO_EXECUTE);
		arch::paging::map_page(SPIN_FLAG_VA, data, flags | arch::paging::NO_EXECUTE);
		let program = arch::usermode::program_spin_bytes();
		unsafe {
			arch::paging::copy_to_user_page(USER_CODE_VA, program);
		}
		SPIN_FLAG_PHYS.store(data, Ordering::SeqCst);
		unsafe {
			arch::usermode::enter(USER_CODE_VA, USER_STACK_VA + PAGE_SIZE, SPIN_FLAG_VA);
		}
		arch::paging::unmap_page(USER_CODE_VA);
		arch::paging::unmap_page(USER_STACK_VA);
		arch::paging::unmap_page(SPIN_FLAG_VA);
		unsafe { frame::deallocate(code) };
		unsafe { frame::deallocate(stack) };
		unsafe { frame::deallocate(data) };
		SPIN_DONE.store(true, Ordering::SeqCst);
	}
	// The releaser waits until the spinner's counter demonstrably grows - proof the
	// ring-3 loop is running AND being preempted (this kernel thread shares the same
	// core) - then raises the stop flag through the frame's kernel mapping.
	extern "C" fn releaser(_arg: u64) {
		let data = loop {
			let phys = SPIN_FLAG_PHYS.load(Ordering::SeqCst);
			if phys != 0 {
				break phys;
			}
			core::hint::spin_loop();
		};
		let flag = (mem::hhdm_offset() + data) as *mut u64;
		let counter = unsafe { flag.add(1) };
		let start = unsafe { counter.read_volatile() };
		while unsafe { counter.read_volatile() } < start.wrapping_add(1000) {
			core::hint::spin_loop();
		}
		unsafe { flag.write_volatile(1) };
	}
	SPIN_FLAG_PHYS.store(0, Ordering::SeqCst);
	SPIN_DONE.store(false, Ordering::SeqCst);
	// Both threads land on this core: the spinner never yields in ring 3, the
	// releaser never yields in ring 0 - only the timer can interleave them, and the
	// spinner's half of that needs ring-3 preemption.
	sched::spawn(spinner_body, 0);
	sched::spawn(releaser, 0);
	sched::run_until_idle();
	assert!(SPIN_DONE.load(Ordering::SeqCst), "the ring-3 spinner never finished: ring 3 was not preempted");
}

tagged_test!(a_listed_ring3_thread_says_where_the_tick_found_it, [Scheduler, Process], id = "kernel.kernel.a_listed_ring3_thread_says_where_the_tick_found_it", covers = ["kernel"]);
fn a_listed_ring3_thread_says_where_the_tick_found_it() {
	// AND A THREAD THE TICK FOUND IN USERSPACE (2026-11-15), which is where the sixth aarch64 stall's SystemManager thread
	// must have been going round: a system call runs with interrupts masked on every port, so a tick finds a program's
	// thread only in the program's own code. The scheduler's list must say where in it, and read the user stack - in the
	// thread's own address space - for the code above that point. Asked of the ring-3 spinner the preemption test runs,
	// in a process with an address space of its own, which the list reads from this one; and given a stack pointer below
	// four planted words: a number, an address on the stack itself, the address of one of the program's own instructions
	// and a number again - of which only the third is code.
	use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
	use mem::frame::{self, PAGE_SIZE};
	use object::address_space::AddressSpace;
	use object::process::Process;
	const SPIN_FLAG_VA: u64 = 0x0000_0000_4000_2000;
	const PLANTED: u64 = USER_STACK_VA + PAGE_SIZE - 64;
	static DATA_PHYS: AtomicU64 = AtomicU64::new(0);
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn spinner_body(_arg: u64) {
		let code = frame::allocate().expect("user code frame");
		let stack = frame::allocate().expect("user stack frame");
		let data = frame::allocate().expect("user data frame");
		let hhdm = mem::hhdm_offset();
		// SAFETY: three frames just allocated, written through the kernel's direct map - zeroed first, since a recycled
		// frame is not, and a stale word on the stack page could look like code.
		unsafe {
			core::ptr::write_bytes((hhdm + data) as *mut u8, 0, PAGE_SIZE as usize);
			core::ptr::write_bytes((hhdm + stack) as *mut u8, 0, PAGE_SIZE as usize);
			let words = (hhdm + stack + PAGE_SIZE - 64) as *mut u64;
			for (at, word) in [0x1234, USER_STACK_VA + 8, USER_CODE_VA + 4, 0x5678].into_iter().enumerate() {
				words.add(at).write_volatile(word);
			}
		}
		let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
		arch::paging::map_page(USER_CODE_VA, code, flags);
		arch::paging::map_page(USER_STACK_VA, stack, flags | arch::paging::NO_EXECUTE);
		arch::paging::map_page(SPIN_FLAG_VA, data, flags | arch::paging::NO_EXECUTE);
		unsafe { arch::paging::copy_to_user_page(USER_CODE_VA, arch::usermode::program_spin_bytes()) };
		// AND THEN READ-ONLY, as a loaded program's code is: the list names a word on a user stack as code by that.
		arch::paging::unmap_page(USER_CODE_VA);
		arch::paging::map_page(USER_CODE_VA, code, arch::paging::PRESENT | arch::paging::USER);
		DATA_PHYS.store(data, Ordering::SeqCst);
		unsafe { arch::usermode::enter(USER_CODE_VA, PLANTED, SPIN_FLAG_VA) };
		arch::paging::unmap_page(USER_CODE_VA);
		arch::paging::unmap_page(USER_STACK_VA);
		arch::paging::unmap_page(SPIN_FLAG_VA);
		unsafe { frame::deallocate(code) };
		unsafe { frame::deallocate(stack) };
		unsafe { frame::deallocate(data) };
		DONE.store(true, Ordering::SeqCst);
	}
	DATA_PHYS.store(0, Ordering::SeqCst);
	DONE.store(false, Ordering::SeqCst);
	// Its own address space: the pages the spinner maps are in it and not in the one this test reads from.
	let process = Process::new(AddressSpace::create().expect("an address space of its own"), sched::root_domain()).expect("a test process");
	let thread = sched::thread_create_suspended(process, spinner_body, 0).expect("a suspended thread");
	assert!(sched::thread_start(thread.clone()), "started");
	// Until the program goes round - its counter, at the data page's second word, moving - and a tick took it off this
	// core in userspace.
	let rounds = || match DATA_PHYS.load(Ordering::SeqCst) {
		0 => 0,
		// SAFETY: the data frame the spinner published, read through the direct map.
		data => unsafe { ((mem::hhdm_offset() + data + 8) as *const u64).read_volatile() },
	};
	let mut drains = 0;
	loop {
		sched::run_until_idle_until(arch::apic::ticks() + 3);
		let record = thread.tick_record();
		if rounds() > 0 && record.preempted && record.user {
			break;
		}
		drains += 1;
		assert!(drains < 200, "no tick took the ring-3 spinner off its core in userspace in {drains} drains");
	}
	let record = thread.tick_record();
	let program = arch::usermode::program_spin_bytes().len() as u64;
	assert!((USER_CODE_VA..USER_CODE_VA + program).contains(&record.at[0]), "the tick found it in its program ({USER_CODE_VA:#x}..{:#x}): {:#x}", USER_CODE_VA + program, record.at[0]);
	assert_eq!(record.sp, PLANTED, "at the stack pointer it was given");
	let mut callers = [0u64; 8];
	let found = sched::callers_of(&thread, &record, &mut callers);
	assert_eq!(&callers[..found], &[USER_CODE_VA + 4], "of the planted words, the one that is the program's code - and only that one");
	// And the list itself, as a boot that stopped prints it - for the log, not asserted here.
	sched::dump_cores("the ring-3 tick-record test");
	// SAFETY: as above - the published data frame; its first word is the program's stop flag.
	unsafe { ((mem::hhdm_offset() + DATA_PHYS.load(Ordering::SeqCst)) as *mut u64).write_volatile(1) };
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the spinner left ring 3 once released");
}

tagged_test!(an_interrupt_on_the_way_into_ring3_cannot_turn_it_aside, [Scheduler, Process], id = "kernel.kernel.an_interrupt_on_the_way_into_ring3_cannot_turn_it_aside", covers = ["kernel"]);
fn an_interrupt_on_the_way_into_ring3_cannot_turn_it_aside() {
	// THE WAY INTO RING 3 WITH AN INTERRUPT AT ANY POINT OF IT (2026-11-16), on every port.
	//
	// aarch64's `eret` takes where to go and what to become from ELR_EL1 and SPSR_EL1, which an exception taken at EL1
	// overwrites with its own return state - and the way in wrote them with interrupts on, as a new thread enters. A tick
	// between the two writes and ring 3 began at the kernel instruction after the first, and was killed for running
	// kernel text; a tick after both and the `eret` went back to the kernel instruction it had interrupted, at EL1, and
	// round the rest of the way in for ever: a thread runnable at every tick, never waiting, in no program's code.
	//
	// A tick lands there seldom, so this sends interrupts instead, one a round at a point of it that moves. A ring-3
	// thread on a core of its own enters the spin program again and again - its stop flag already raised, so it counts
	// once and exits - and after each count this core waits a pseudo-random part of two rounds and sends that core a wake
	// IPI. PACED, NOT FLAT OUT: a core asked again before it is back from the last interrupt gets nowhere, which would
	// fail a sound way in as surely as a broken one, and one interrupt a round cannot do that. The round is measured
	// first, without interrupts, in this loop's own turns, so the waits span a round whatever the machine's speed.
	//
	// Every entry has to land in the program and be counted. One that began elsewhere faults there and comes back
	// uncounted, the fault naming where; one that never comes back stops the count, and its tick record says where the
	// ticks keep finding its thread.
	use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
	use mem::frame::{self, PAGE_SIZE};
	use object::address_space::AddressSpace;
	use object::process::Process;
	const DATA_VA: u64 = 0x0000_0000_4000_2000;
	const ENTRIES: u64 = 10_000;
	const MEASURED: u64 = 64;
	static DATA_PHYS: AtomicU64 = AtomicU64::new(0);
	static UNCOUNTED: AtomicU64 = AtomicU64::new(0);
	static BEGAN_AT: AtomicU64 = AtomicU64::new(0);
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn entering_body(_arg: u64) {
		let code = frame::allocate().expect("user code frame");
		let stack = frame::allocate().expect("user stack frame");
		let data = frame::allocate().expect("user data frame");
		let hhdm = mem::hhdm_offset();
		// SAFETY: a frame just allocated, written through the direct map - zeroed, since a recycled frame is not, and then
		// the spin program's stop flag raised, so that each entry counts once into the second word and exits.
		unsafe {
			core::ptr::write_bytes((hhdm + data) as *mut u8, 0, PAGE_SIZE as usize);
			((hhdm + data) as *mut u64).write_volatile(1);
		}
		let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
		arch::paging::map_page(USER_CODE_VA, code, flags);
		arch::paging::map_page(USER_STACK_VA, stack, flags | arch::paging::NO_EXECUTE);
		arch::paging::map_page(DATA_VA, data, flags | arch::paging::NO_EXECUTE);
		unsafe { arch::paging::copy_to_user_page(USER_CODE_VA, arch::usermode::program_spin_bytes()) };
		DATA_PHYS.store(data, Ordering::SeqCst);
		let counted = (hhdm + data + 8) as *const u64;
		for entry in 1..=ENTRIES {
			// WITH INTERRUPTS ON, as a new thread makes its entry. `enter` comes back the way the trap that ended the
			// excursion left them - masked, on aarch64 - and without this only the first round would be the one tested.
			arch::enable_interrupts();
			unsafe { arch::usermode::enter(USER_CODE_VA, USER_STACK_VA + PAGE_SIZE, DATA_VA) };
			// SAFETY: the data frame above, read through the direct map.
			if unsafe { counted.read_volatile() } != entry {
				UNCOUNTED.store(entry, Ordering::SeqCst);
				let mut info = fault::FaultInfo { kind: 0, error_code: 0, address: 0, instruction_pointer: 0 };
				// SAFETY: a FaultInfo on this stack, and its own size.
				unsafe { arch::syscall::invoke(syscall::SYS_FAULT_INFO_GET, &mut info as *mut fault::FaultInfo as u64, core::mem::size_of::<fault::FaultInfo>() as u64, 0, 0) };
				BEGAN_AT.store(info.instruction_pointer, Ordering::SeqCst);
				break;
			}
		}
		arch::paging::unmap_page(USER_CODE_VA);
		arch::paging::unmap_page(USER_STACK_VA);
		arch::paging::unmap_page(DATA_VA);
		unsafe { frame::deallocate(code) };
		unsafe { frame::deallocate(stack) };
		unsafe { frame::deallocate(data) };
		DONE.store(true, Ordering::SeqCst);
	}
	let here = sched::current_cpu_id();
	let Some(there) = (0..crate::smp::cpu_count()).rev().find(|&cpu| cpu != here && crate::smp::is_online(cpu)) else {
		crate::serial_println!("  NOT RUN: one core, and the interrupts need a second to come from");
		return;
	};
	DATA_PHYS.store(0, Ordering::SeqCst);
	UNCOUNTED.store(0, Ordering::SeqCst);
	BEGAN_AT.store(0, Ordering::SeqCst);
	DONE.store(false, Ordering::SeqCst);
	let process = Process::new(AddressSpace::create().expect("an address space of its own"), sched::root_domain()).expect("a test process");
	let thread = sched::thread_create_suspended(process, entering_body, 0).expect("a suspended thread");
	assert!(sched::thread_start_on(thread.clone(), there), "started on core {there}");
	let counted = || match DATA_PHYS.load(Ordering::SeqCst) {
		0 => 0,
		// SAFETY: the data frame the thread published, read through the direct map.
		data => unsafe { ((mem::hhdm_offset() + data + 8) as *const u64).read_volatile() },
	};
	// The turns this loop makes until the count passes `from` or the thread is done - None once it has stood still for
	// ten seconds, which no entry takes.
	let still = 10 * u64::from(arch::common::time::TICK_HZ);
	let next = |from: u64| -> Option<u64> {
		let since = arch::apic::ticks();
		let mut turns = 0u64;
		while counted() <= from && !DONE.load(Ordering::SeqCst) {
			if arch::apic::ticks() - since > still {
				return None;
			}
			turns += 1;
			core::hint::spin_loop();
		}
		Some(turns)
	};
	// The round, measured with nothing but the ordinary tick to interrupt it - from the first count on, since the thread's
	// own setup comes before that one.
	let mut stood_still = next(0).is_none();
	let first = counted();
	let mut round = 0;
	while !stood_still && counted() < first + MEASURED && !DONE.load(Ordering::SeqCst) {
		match next(counted()) {
			Some(turns) => round += turns,
			None => stood_still = true,
		}
	}
	let span = (2 * round / MEASURED).max(1);
	// And the interrupts, one a count. The seed is fixed, so a failure repeats the same waits.
	let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
	let mut sent = 0u64;
	while !stood_still && !DONE.load(Ordering::SeqCst) {
		let from = counted();
		seed ^= seed << 13;
		seed ^= seed >> 7;
		seed ^= seed << 17;
		for _ in 0..seed % span {
			core::hint::spin_loop();
		}
		arch::apic::send_wake_ipi(crate::smp::lapic_id(there));
		sent += 1;
		stood_still = next(from).is_none();
	}
	let uncounted = UNCOUNTED.load(Ordering::SeqCst);
	if stood_still {
		let record = thread.tick_record();
		sched::dump_cores("the way-in interrupt test");
		let [latest, before, earlier, earliest] = record.at;
		let after = if uncounted == 0 { "" } else { ", after an entry that began ring 3 outside its program" };
		panic!("entry {} of {ENTRIES} never reached ring 3 and never came back, {sent} interrupt(s) in: the last ticks found its thread at {latest:#x} ({}), {before:#x}, {earlier:#x} and {earliest:#x}, {} tick(s) in all{after}", counted() + 1, if record.user { "in ring 3" } else { "in the kernel" }, record.count);
	}
	assert_eq!(uncounted, 0, "entry {uncounted} of {ENTRIES} began ring 3 at {:#x}, not in its program, {sent} interrupt(s) in", BEGAN_AT.load(Ordering::SeqCst));
	assert_eq!(counted(), ENTRIES, "every entry counted once");
	sched::run_until_idle();
	crate::serial_println!("  {ENTRIES} entries into ring 3 on core {there}, and {sent} interrupt(s) sent at them, each after up to {span} turn(s)");
}

tagged_test!(process_isolation_and_per_process_tables, [Process, Memory], id = "kernel.kernel.process_isolation_and_per_process_tables", covers = ["kernel"]);
fn process_isolation_and_per_process_tables() {
	use core::sync::atomic::{AtomicU64, Ordering};
	use mem::frame;
	use object::address_space::AddressSpace;
	use object::process::Process;
	use object::rights::Rights;

	// A single user virtual address that both processes map - to different frames.
	const VA: u64 = 0x0000_0000_3000_0000;
	// Each reader records the CR3 it ran on and the value it saw at VA, indexed by
	// the discriminator it is spawned with.
	static CR3: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
	static SEEN: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
	extern "C" fn reader(which: u64) {
		let cr3 = arch::context::read_cr3();
		// The page is USER-mapped, so this ring-0 read goes through the sanctioned
		// SMAP window (the test reads it to prove CR3 isolation, not to dodge SMAP).
		let value = arch::paging::user_access(|| unsafe { (VA as *const u64).read_volatile() });
		CR3[which as usize].store(cr3, Ordering::SeqCst);
		SEEN[which as usize].store(value, Ordering::SeqCst);
	}

	// Two processes, each with its own page tables, in the root Domain.
	let p1 = Process::new(AddressSpace::create().expect("address space 1"), sched::root_domain()).expect("a test process");
	let p2 = Process::new(AddressSpace::create().expect("address space 2"), sched::root_domain()).expect("a test process");

	// Back the same VA with a distinct physical frame in each process, and stamp a
	// distinct value into each frame through the HHDM before mapping it.
	let f1 = frame::allocate().expect("frame 1");
	let f2 = frame::allocate().expect("frame 2");
	let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
	unsafe {
		((f1 + mem::hhdm_offset()) as *mut u64).write_volatile(0x1111_1111);
		((f2 + mem::hhdm_offset()) as *mut u64).write_volatile(0x2222_2222);
	}
	p1.address_space().map(VA, f1, flags);
	p2.address_space().map(VA, f2, flags);

	// Run a reader in each process and let them both finish.
	sched::thread_create(p1.clone(), reader, 0);
	sched::thread_create(p2.clone(), reader, 1);
	sched::run_until_idle();

	// Same VA, different physical frames: each reader saw only its own process's
	// memory - the address spaces are isolated.
	assert_eq!(SEEN[0].load(Ordering::SeqCst), 0x1111_1111);
	assert_eq!(SEEN[1].load(Ordering::SeqCst), 0x2222_2222);

	// The readers ran on different page-table roots, each its own process's CR3 -
	// proof the context switch reloaded CR3.
	let cr3_1 = CR3[0].load(Ordering::SeqCst);
	let cr3_2 = CR3[1].load(Ordering::SeqCst);
	assert_ne!(cr3_1, cr3_2);
	assert_eq!(cr3_1, p1.address_space().cr3());
	assert_eq!(cr3_2, p2.address_space().cr3());

	// Handle tables are per-process: a capability installed in one process is
	// invisible to the other.
	let (endpoint, _peer) = object::channel::Channel::create();
	p1.install(endpoint, Rights::ALL).expect("a handle in a test process");
	assert_eq!(p1.handles().lock().len(), 1);
	assert_eq!(p2.handles().lock().len(), 0);

	// Reclaim the data frames. Dropping the address spaces frees their page
	// tables, but these leaf frames are ours to release.
	assert_eq!(p1.address_space().unmap(VA), Some(f1));
	assert_eq!(p2.address_space().unmap(VA), Some(f2));
	unsafe { frame::deallocate(f1) };
	unsafe { frame::deallocate(f2) };
}

tagged_test!(syscall_object_and_handle_ops, [Syscall], id = "kernel.kernel.syscall_object_and_handle_ops", covers = ["kernel"]);
fn syscall_object_and_handle_ops() {
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	// The object/handle/mapping syscalls operate on the current thread's handle
	// table, so the sequence runs inside a spawned kernel thread. A failed
	// assertion here panics the thread, which fails the test run.
	extern "C" fn body(_arg: u64) {
		use object::rights::Rights;
		unsafe {
			// object create -> a handle into the caller's table
			let handle = arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, 4096, 0, 0, 0);
			assert!(!syscall::sys_is_err(handle));
			// address-space op: map it, then write and read back through the mapping
			let virt = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, handle, 0, 0, 0);
			assert!(!syscall::sys_is_err(virt));
			let ptr = virt as *mut u64;
			ptr.write_volatile(0xfeed_face);
			assert_eq!(ptr.read_volatile(), 0xfeed_face);
			// mapping the same object twice is rejected (only one active mapping)
			let again = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, handle, 0, 0, 0);
			assert_eq!(again as i64, syscall::ERR_INVALID);
			// handle op: duplicate with attenuated rights (READ only)
			let dup = arch::syscall::invoke(syscall::SYS_HANDLE_DUPLICATE, handle, Rights::READ.bits() as u64, 0, 0);
			assert!(!syscall::sys_is_err(dup));
			// the READ-only duplicate lacks MAP, so mapping through it is denied
			let dup_map = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, dup, 0, 0, 0);
			assert!(syscall::sys_is_err(dup_map));

			// A `READ | MAP` CAPABILITY MAPS READ-ONLY, and that is the property the mapping
			// syscalls did not have. They checked `MAP` and then built a writable PTE
			// unconditionally, so a capability deliberately attenuated to `READ | MAP` produced a
			// writable mapping - which is the whole of what attenuation is for. The kernel hands out
			// exactly such capabilities: the bootstrap package and the ramdisk are passed read-only
			// and a holder could write to both.
			//
			// The write is not attempted here, because a refused write is a page fault and this
			// thread would die rather than report. What is asserted is the PTE the mapping produced,
			// which is the fact the fault would follow from.
			assert_eq!(arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, handle, 0, 0, 0) as i64, 0);
			let read_only = arch::syscall::invoke(syscall::SYS_HANDLE_DUPLICATE, handle, (Rights::READ | Rights::MAP).bits() as u64, 0, 0);
			assert!(!syscall::sys_is_err(read_only));
			let ro_virt = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, read_only, 0, 0, 0);
			assert!(!syscall::sys_is_err(ro_virt), "READ | MAP may still be mapped - MAP is what says whether, not what says how");
			assert_eq!(arch::paging::translate_flags(ro_virt).map(|f| f & arch::paging::WRITABLE), Some(0), "a capability without WRITE must not produce a writable mapping");
			assert_eq!(arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, read_only, 0, 0, 0) as i64, 0);
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, read_only, 0, 0, 0) as i64, 0);

			// And WRITE | MAP still maps writable, so this is a rights check and not a refusal of
			// writable mappings.
			let writable = arch::syscall::invoke(syscall::SYS_HANDLE_DUPLICATE, handle, (Rights::READ | Rights::WRITE | Rights::MAP).bits() as u64, 0, 0);
			assert!(!syscall::sys_is_err(writable));
			let rw_virt = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, writable, 0, 0, 0);
			assert!(!syscall::sys_is_err(rw_virt));
			assert_ne!(arch::paging::translate_flags(rw_virt).map(|f| f & arch::paging::WRITABLE), Some(0), "WRITE | MAP maps writable");
			(rw_virt as *mut u64).write_volatile(0xfeed_face);
			assert_eq!(arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, writable, 0, 0, 0) as i64, 0);
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, writable, 0, 0, 0) as i64, 0);
			let virt = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, handle, 0, 0, 0);
			assert!(!syscall::sys_is_err(virt));
			// unmap and close both handles
			assert_eq!(arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, handle, 0, 0, 0) as i64, 0);
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, handle, 0, 0, 0) as i64, 0);
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, dup, 0, 0, 0) as i64, 0);
			// a closed handle no longer resolves
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, handle, 0, 0, 0) as i64, syscall::ERR_BAD_HANDLE);
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn(body, 0);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst));
}

tagged_test!(an_unmapped_va_range_is_reused_not_leaked, [Memory], id = "kernel.kernel.an_unmapped_va_range_is_reused_not_leaked", covers = ["kernel"]);
fn an_unmapped_va_range_is_reused_not_leaked() {
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	// The mmap window reclaims released ranges: an unmap returns its range to the window's
	// pool, so a map/unmap loop reuses addresses instead of walking off the window.
	//
	// What this asserts, and what it deliberately does NOT, is worth being exact about. It
	// used to name the addresses - "the released range comes back", "two singles pack" - and
	// that only held while this test was the only thing that had ever used the KERNEL window.
	// It is not: every kernel thread stack comes out of the same pool, so a test that spawns
	// processes ahead of this one leaves the free list with holes, and first-fit then answers
	// truthfully with an earlier one. The exact reuse and coalescing rules are asserted where
	// they can be asserted exactly, on a private pool, in `mem::vapool`. What belongs here is
	// the property that survives a shared window: the window does not GROW under churn.
	extern "C" fn body(_arg: u64) {
		unsafe {
			let page: u64 = mem::frame::PAGE_SIZE;
			let handle = arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, page, 0, 0, 0);
			assert!(!syscall::sys_is_err(handle));
			let first = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, handle, 0, 0, 0);
			assert!(!syscall::sys_is_err(first));
			assert_eq!(arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, handle, 0, 0, 0) as i64, 0);
			// 64 map/unmap round trips. A window that leaked its ranges would hand out 64
			// distinct addresses climbing away from the first; one that reclaims them cannot
			// move further than the fragmentation that was already there.
			const ROUNDS: u64 = 64;
			let mut lowest = first;
			let mut highest = first;
			for _ in 0..ROUNDS {
				let base = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, handle, 0, 0, 0);
				assert!(!syscall::sys_is_err(base), "a map in the reuse loop failed");
				lowest = lowest.min(base);
				highest = highest.max(base);
				assert_eq!(arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, handle, 0, 0, 0) as i64, 0);
			}
			assert!(highest - lowest < ROUNDS * page, "the window grew by {} bytes over {ROUNDS} map/unmap rounds: ranges are not being reclaimed", highest - lowest);
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, handle, 0, 0, 0) as i64, 0);
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn(body, 0);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst));
}

tagged_test!(blocking_wait_times_out_on_deadline, [Scheduler], id = "kernel.kernel.blocking_wait_times_out_on_deadline", covers = ["kernel"]);
fn blocking_wait_times_out_on_deadline() {
	use core::sync::atomic::{AtomicI64, Ordering};
	static WAIT_RET: AtomicI64 = AtomicI64::new(-999);
	// A thread waits on an event that is never signaled, with a short absolute
	// deadline. The wait must wake itself when the deadline passes and report
	// ERR_TIMED_OUT - the timed-wait path (the scheduler's deadline check).
	extern "C" fn waiter(_arg: u64) {
		unsafe {
			let ev = arch::syscall::invoke(syscall::SYS_EVENT_CREATE, 0, 0, 0, 0);
			let now = arch::syscall::invoke(syscall::SYS_CLOCK_GET, 0, 0, 0, 0);
			let deadline = now + 3; // ~30 ms at the 100 Hz tick
			let ret = arch::syscall::invoke(syscall::SYS_WAIT, ev, deadline, 0, 0);
			WAIT_RET.store(ret as i64, Ordering::SeqCst);
		}
	}
	sched::spawn(waiter, 0);
	sched::run_until_idle();
	assert_eq!(WAIT_RET.load(Ordering::SeqCst), syscall::ERR_TIMED_OUT);
}

tagged_test!(a_periodic_wait_ticks_but_never_holds_the_scheduler, [Scheduler], id = "kernel.kernel.a_periodic_wait_ticks_but_never_holds_the_scheduler", covers = ["kernel"]);
fn a_periodic_wait_ticks_but_never_holds_the_scheduler() {
	use core::sync::atomic::{AtomicU64, Ordering};
	static TICKS: AtomicU64 = AtomicU64::new(0);
	// A service thread waits with WAIT_PERIODIC on an event nothing signals,
	// re-arming a short deadline forever - the virtio-gpu poll pattern. Without the
	// flag this loop would keep run_until_idle from ever returning. With it, the
	// scheduler settles while the wait is parked, and each later
	// run_until_idle entry wakes the tick that came due - the wait still TICKS.
	extern "C" fn service(_arg: u64) {
		unsafe {
			let ev = arch::syscall::invoke(syscall::SYS_EVENT_CREATE, 0, 0, 0, 0);
			loop {
				let now = arch::syscall::invoke(syscall::SYS_CLOCK_GET, 0, 0, 0, 0);
				let ret = arch::syscall::invoke(syscall::SYS_WAIT, ev, now + 2, abi::WAIT_PERIODIC, 0);
				assert_eq!(ret as i64, syscall::ERR_TIMED_OUT, "the periodic wake fires as a timeout");
				TICKS.fetch_add(1, Ordering::SeqCst);
			}
		}
	}
	sched::spawn(service, 0);
	// The first run must RETURN despite the perpetually re-armed deadline - this is
	// the settling property the flag exists for (an ordinary wait here would hang).
	sched::run_until_idle();
	let settled = TICKS.load(Ordering::SeqCst);
	// Later entries (the standing loop's re-entry, here explicit) wake the due tick.
	let target = settled + 2;
	let give_up = arch::apic::ticks() + 100;
	while TICKS.load(Ordering::SeqCst) < target && arch::apic::ticks() < give_up {
		sched::run_until_idle();
		// Its bound, or the periodic wait's own deadline - which the boot processor wakes for.
		crate::idle::halt(Some(give_up), sched::runnable);
	}
	assert!(TICKS.load(Ordering::SeqCst) >= target, "the periodic wait keeps ticking across settles");
}

tagged_test!(waiting_on_a_process_handle_wakes_when_it_exits, [Process], id = "kernel.kernel.waiting_on_a_process_handle_wakes_when_it_exits", covers = ["kernel"]);
fn waiting_on_a_process_handle_wakes_when_it_exits() {
	use core::sync::atomic::{AtomicBool, AtomicI64, Ordering};
	static WAIT_RET: AtomicI64 = AtomicI64::new(-999);
	static DONE: AtomicBool = AtomicBool::new(false);
	// A subject process blocks until released, then returns - its last thread exiting
	// terminates the process. A waiter blocks in SYS_WAIT on a handle to that process.
	// The Process handle must stay unready while the subject runs, then become ready -
	// waking the waiter, which returns 0 - once the subject exits. This is the
	// process-terminated signal that lets a parent wait for a child to finish instead
	// of polling, the primitive shell job control reaps background jobs on.
	extern "C" fn subject(release: u64) {
		unsafe {
			// Block until the test sends on the release channel's peer, then fall off
			// the end -> thread_bootstrap -> sched::exit(), terminating the process.
			arch::syscall::invoke(syscall::SYS_WAIT, release, 0, 0, 0);
		}
	}
	extern "C" fn waiter(proc_handle: u64) {
		unsafe {
			let ret = arch::syscall::invoke(syscall::SYS_WAIT, proc_handle, 0, 0, 0);
			WAIT_RET.store(ret as i64, Ordering::SeqCst);
			DONE.store(true, Ordering::SeqCst);
		}
	}
	let (rel0, rel1) = object::channel::Channel::create();
	let subject_thread = sched::spawn_with_object(subject, rel0, object::rights::Rights::ALL);
	let subject_process = subject_thread.process().clone();
	// The waiter gets a handle to the subject's process as its argument (installed by
	// spawn_with_object), carrying the WAIT right.
	let _waiter = sched::spawn_with_object(waiter, subject_process.clone(), object::rights::Rights::ALL);
	sched::run_until_idle();
	// Both are blocked now: the subject on the release channel, the waiter on the
	// not-yet-terminated process handle.
	assert!(!DONE.load(Ordering::SeqCst), "the waiter blocks while the subject still runs");
	// Release the subject so it returns and exits.
	rel1.send(object::channel::Message::new(alloc::vec![1], alloc::vec::Vec::new())).unwrap();
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the waiter wakes once the subject exits");
	assert_eq!(WAIT_RET.load(Ordering::SeqCst), 0, "the process handle became ready on exit");
}

tagged_test!(signal_terminate_wakes_a_blocked_thread, [Process], id = "kernel.kernel.signal_terminate_wakes_a_blocked_thread", covers = ["kernel"]);
fn signal_terminate_wakes_a_blocked_thread() {
	use core::sync::atomic::{AtomicBool, Ordering};
	use object::thread::ThreadState;
	static RAN: AtomicBool = AtomicBool::new(false);
	static PAST_WAIT: AtomicBool = AtomicBool::new(false);
	// The victim blocks forever in SYS_WAIT on a channel whose peer is held open, so
	// nothing wakes it on its own. Delivering the terminate disposition (mark the
	// process killed + wake its threads, exactly as sys_process_signal(SIG_INT)) must
	// wake the blocked thread, have it observe the kill at the wait's checkpoint, and
	// retire it - never running the code past the wait. This proves a signal reaches a
	// thread blocked on something that would otherwise never become ready.
	extern "C" fn victim(handle: u64) {
		unsafe {
			RAN.store(true, Ordering::SeqCst);
			arch::syscall::invoke(syscall::SYS_WAIT, handle, 0, 0, 0);
			PAST_WAIT.store(true, Ordering::SeqCst);
		}
	}
	let (a, b) = object::channel::Channel::create();
	let _keep = b; // hold the peer so the channel never becomes ready by itself
	let victim_thread = sched::spawn_with_object(victim, a, object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(RAN.load(Ordering::SeqCst), "the victim ran and blocked");
	assert!(!PAST_WAIT.load(Ordering::SeqCst), "the victim is blocked in the wait");
	// The terminate disposition, exactly as sys_process_signal(SIG_INT) applies it.
	let process = victim_thread.process().clone();
	process.terminate();
	for thread in process.live_threads() {
		sched::wake_thread(&thread);
	}
	sched::run_until_idle();
	assert!(!PAST_WAIT.load(Ordering::SeqCst), "the killed thread must retire at the wait, not resume past it");
	assert_eq!(victim_thread.state(), ThreadState::Exited, "the victim thread has exited");
}

tagged_test!(a_thread_killed_in_a_wait_set_lets_go_of_every_member, [Process, Syscall, Ipc], id = "kernel.kernel.a_thread_killed_in_a_wait_set_lets_go_of_every_member", covers = ["kernel"]);
fn a_thread_killed_in_a_wait_set_lets_go_of_every_member() {
	use core::sync::atomic::{AtomicBool, Ordering};
	use object::thread::ThreadState;
	static BLOCKED: AtomicBool = AtomicBool::new(false);
	static PAST_WAIT: AtomicBool = AtomicBool::new(false);
	// A KILLED PROCESS'S WAIT SET MUST GO WITH IT, and its members with the set. The wait's `exit` never returns, so a
	// reference to the set held in its frame was never dropped - and the set held every member: a channel end in it never
	// closed for its peer. A killed StorageService, whose control channel was one of its members, was never seen to end by
	// the supervisor, and every client waiting on it waited for ever - an orderly reboot stopped there.
	extern "C" fn victim(handle: u64) {
		unsafe {
			let set = arch::syscall::invoke(syscall::SYS_WAITSET_CREATE, 0, 0, 0, 0);
			assert!(!syscall::sys_is_err(set), "a wait set is created");
			assert!(arch::syscall::invoke(syscall::SYS_WAITSET_ADD, set, handle, 0, 0) as i64 > 0, "the channel end joins the set");
			BLOCKED.store(true, Ordering::SeqCst);
			arch::syscall::invoke(syscall::SYS_WAITSET_WAIT, set, 0, 0, 0);
			PAST_WAIT.store(true, Ordering::SeqCst);
		}
	}
	let (a, b) = object::channel::Channel::create();
	let victim_thread = sched::spawn_with_object(victim, a, object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(BLOCKED.load(Ordering::SeqCst), "the victim ran and blocked in the set");
	assert!(!b.is_peer_closed(), "while it waits, its end is open");
	// The kill, as `SIG_KILL` delivers it.
	let process = victim_thread.process().clone();
	process.terminate();
	for thread in process.live_threads() {
		sched::wake_thread(&thread);
	}
	sched::run_until_idle();
	assert!(!PAST_WAIT.load(Ordering::SeqCst), "the killed thread retired at the wait");
	assert_eq!(victim_thread.state(), ThreadState::Exited, "the victim thread has exited");
	assert!(b.is_peer_closed(), "and the end the set held has closed for its peer");
}

tagged_test!(a_process_killed_in_any_wait_is_dropped_whole, [Process, Syscall, Ipc], id = "kernel.kernel.a_process_killed_in_any_wait_is_dropped_whole", covers = ["kernel"]);
fn a_process_killed_in_any_wait_is_dropped_whole() {
	use core::sync::atomic::{AtomicUsize, Ordering};
	static BLOCKED: AtomicUsize = AtomicUsize::new(0);
	static PAST_WAIT: AtomicUsize = AtomicUsize::new(0);
	// NOTHING OF A PROCESS KILLED WHILE IT WAITS MAY OUTLIVE IT. Each wait retired its thread from inside its own frame,
	// where the calling thread's `Arc<Thread>` sat - and `exit` never returns, so that reference was never dropped: the
	// dead `Thread` stayed, and through it the `Process`, its address space, its frames and its Domain's charges. Found
	// by the root Domain's process count in the whole suite: fifty-eight dead StorageService instances still counted
	// there, one for every storage harness a test had ended. The tests above hold the thread themselves, so they could
	// not see it; this one keeps nothing but weak references.
	extern "C" fn in_wait(handle: u64) {
		unsafe {
			BLOCKED.fetch_add(1, Ordering::SeqCst);
			arch::syscall::invoke(syscall::SYS_WAIT, handle, 0, 0, 0);
			PAST_WAIT.fetch_add(1, Ordering::SeqCst);
		}
	}
	extern "C" fn in_wait_any(handle: u64) {
		unsafe {
			let handles = [handle];
			BLOCKED.fetch_add(1, Ordering::SeqCst);
			arch::syscall::invoke(syscall::SYS_WAIT_ANY, handles.as_ptr() as u64, 1, 0, 0);
			PAST_WAIT.fetch_add(1, Ordering::SeqCst);
		}
	}
	extern "C" fn in_wait_set(handle: u64) {
		unsafe {
			let set = arch::syscall::invoke(syscall::SYS_WAITSET_CREATE, 0, 0, 0, 0);
			assert!(!syscall::sys_is_err(set), "a wait set is created");
			assert!(arch::syscall::invoke(syscall::SYS_WAITSET_ADD, set, handle, 0, 0) as i64 > 0, "the channel end joins the set");
			BLOCKED.fetch_add(1, Ordering::SeqCst);
			arch::syscall::invoke(syscall::SYS_WAITSET_WAIT, set, 0, 0, 0);
			PAST_WAIT.fetch_add(1, Ordering::SeqCst);
		}
	}
	BLOCKED.store(0, Ordering::SeqCst);
	PAST_WAIT.store(0, Ordering::SeqCst);
	let mut peers = alloc::vec::Vec::new();
	let mut gone = alloc::vec::Vec::new();
	for (name, victim) in [("SYS_WAIT", in_wait as extern "C" fn(u64)), ("SYS_WAIT_ANY", in_wait_any), ("SYS_WAITSET_WAIT", in_wait_set)] {
		let (a, b) = object::channel::Channel::create();
		// The peer is held open, so nothing but the kill ends the wait.
		peers.push(b);
		let thread = sched::spawn_with_object(victim, a, object::rights::Rights::ALL);
		sched::run_until_idle();
		let process = thread.process().clone();
		gone.push((name, alloc::sync::Arc::downgrade(&thread), alloc::sync::Arc::downgrade(&process)));
		process.terminate();
		for live in process.live_threads() {
			sched::wake_thread(&live);
		}
	}
	assert_eq!(BLOCKED.load(Ordering::SeqCst), 3, "every victim ran and blocked");
	for _ in 0..1_000 {
		sched::run_until_idle();
		if gone.iter().all(|(_, thread, process)| thread.upgrade().is_none() && process.upgrade().is_none()) {
			break;
		}
	}
	assert_eq!(PAST_WAIT.load(Ordering::SeqCst), 0, "every killed thread retired at its wait");
	for (name, thread, process) in &gone {
		assert!(thread.upgrade().is_none(), "the thread killed in {name} is still referenced after it exited");
		assert!(process.upgrade().is_none(), "the process killed in {name} is still referenced after its thread exited");
	}
}

tagged_test!(a_thread_blocked_on_a_channel_wakes_when_the_last_peer_handle_drops, [Ipc, Scheduler, Kernel], id = "kernel.kernel.a_thread_blocked_on_a_channel_wakes_when_the_last_peer_handle_drops", covers = ["kernel"]);
fn a_thread_blocked_on_a_channel_wakes_when_the_last_peer_handle_drops() {
	use core::sync::atomic::{AtomicBool, Ordering};
	static BLOCKED: AtomicBool = AtomicBool::new(false);
	static RESUMED: AtomicBool = AtomicBool::new(false);
	// The open observation, reduced to the two objects it is about. `Channel::is_readable`
	// is "inbox non-empty OR peer closed", so dropping the last peer handle must make a blocked
	// wait ready - a thread that waits forever on a channel whose peer is gone is a hang with no
	// error, and the shape this tree has closed several times elsewhere.
	//
	// It was seen through `process_service_lists_every_started_program`, where two launched
	// children blocked on bootstrap channels the test held and did not return within sixty-four
	// scheduler passes on aarch64. This is the same event without the service, the package loader
	// or ring 3 in the way.
	extern "C" fn waiter(handle: u64) {
		unsafe {
			BLOCKED.store(true, Ordering::SeqCst);
			arch::syscall::invoke(syscall::SYS_WAIT, handle, 0, 0, 0);
			RESUMED.store(true, Ordering::SeqCst);
		}
	}
	BLOCKED.store(false, Ordering::SeqCst);
	RESUMED.store(false, Ordering::SeqCst);
	let (theirs, ours) = object::channel::Channel::create();
	let _thread = sched::spawn_with_object(waiter, theirs, object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(BLOCKED.load(Ordering::SeqCst), "the waiter ran");
	assert!(!RESUMED.load(Ordering::SeqCst), "and is blocked while this test holds the peer");
	drop(ours);
	sched::run_until_idle();
	assert!(RESUMED.load(Ordering::SeqCst), "dropping the last peer handle wakes the thread blocked on the other end");
}

tagged_test!(a_clean_exit_releases_the_process_channel_endpoints, [Process], id = "kernel.kernel.a_clean_exit_releases_the_process_channel_endpoints", covers = ["kernel"]);
fn a_clean_exit_releases_the_process_channel_endpoints() {
	use object::channel::Channel;
	use object::process::Process;
	use object::rights::Rights;

	// The shell's tool relay waits for the tool's stdout channel to CLOSE - and a
	// supervisor (the shell's job table, ps) legitimately holds the Process handle
	// long after the exit. A clean exit must therefore close the process's handle
	// table itself, exactly like the kill path does: the channel endpoints a dead
	// process held must not stay open until the LAST Process reference drops, or
	// every relay on a cleanly exiting child waits forever.
	let domain = sched::root_domain();
	let process = sched::process_create(domain).expect("the process should create");
	let (ours, theirs) = Channel::create();
	// park the peer endpoint in the child's handle table, standing in for a tool's
	// inherited stdout.
	process.install(theirs, Rights::ALL).expect("a handle in a test process");
	// the child's single thread exits cleanly at once.
	extern "C" fn clean_body(_arg: u64) {}
	let thread = sched::thread_create(process.clone(), clean_body, 0);
	sched::run_until_idle();
	drop(thread);
	// the process terminated cleanly...
	assert!(process.is_terminated(), "the process should have exited");
	// ...and even though we STILL HOLD a Process reference (the supervisor's view),
	// its endpoint is gone: the peer reads as closed, not merely quiet.
	assert!(ours.is_peer_closed(), "a clean exit must release the process's channel endpoints while a Process reference is still held");
	let _: &Process = &process;
}

tagged_test!(userspace_spawn_syscalls_start_a_second_process, [Process, Syscall], id = "kernel.kernel.userspace_spawn_syscalls_start_a_second_process", covers = ["kernel"]);
fn userspace_spawn_syscalls_start_a_second_process() {
	use core::sync::atomic::{AtomicU64, Ordering};
	use object::rights::Rights;
	// A kernel thread drives the userspace spawn syscalls exactly as a ring-3
	// spawner would: process_create -> process_load -> thread_create -> thread_start.
	// The image is the embedded LogService ELF, a leaf service that reports in over
	// its bootstrap channel and exits. The spawner hands the child the channel
	// endpoint it received as its own bootstrap (transferred through thread_create).
	static ELF_PTR: AtomicU64 = AtomicU64::new(0);
	static ELF_LEN: AtomicU64 = AtomicU64::new(0);
	extern "C" fn spawner(bootstrap: u64) {
		unsafe {
			let child = arch::syscall::invoke(syscall::SYS_PROCESS_CREATE, 0, 0, 0, 0);
			assert!((child as i64) > 0, "process_create");
			let entry = arch::syscall::invoke(syscall::SYS_PROCESS_LOAD, child, ELF_PTR.load(Ordering::SeqCst), ELF_LEN.load(Ordering::SeqCst), 0);
			assert!((entry as i64) > 0, "process_load");
			let thread = arch::syscall::invoke(syscall::SYS_THREAD_CREATE, child, entry, memlayout::USER_STACK_TOP, bootstrap);
			assert!((thread as i64) > 0, "thread_create");
			let started = arch::syscall::invoke(syscall::SYS_THREAD_START, thread, 0, 0, 0);
			assert_eq!(started as i64, 0, "thread_start");
		}
	}
	let bytes = init_package_bytes().expect("init package present");
	let package = pkg::Package::parse(bytes).expect("init package parses");
	let elf = package.lookup(b"log_service.lsexe").expect("log_service.lsexe image");
	ELF_PTR.store(elf.as_ptr() as u64, Ordering::SeqCst);
	ELF_LEN.store(elf.len() as u64, Ordering::SeqCst);
	let (kernel_ep, user_ep) = object::channel::Channel::create();
	// The service reports once it holds what it serves on, so its root is there before it runs - with the rights the
	// supervisor hands, because it checks them.
	let (server, _client) = object::channel::Channel::create();
	send_cap(&kernel_ep, b"SERVE", server, Rights::SEND | Rights::RECEIVE | Rights::WAIT | Rights::TRANSFER).expect("serve bootstrap");
	sched::spawn_with_object(spawner, user_ep, Rights::ALL);
	sched::run_until_idle();
	let message = kernel_ep.recv().expect("the spawned process should report in over IPC");
	assert_eq!(&message.bytes[..], b"LogService: online");
}

tagged_test!(syscall_fuzz_rejects_invalid_calls, [Syscall], id = "kernel.kernel.syscall_fuzz_rejects_invalid_calls", covers = ["kernel"]);
fn syscall_fuzz_rejects_invalid_calls() {
	// Syscall fuzzing: from a ring-0 thread (with its own, empty handle table), drive the
	// syscall boundary with random unknown syscall numbers and random arguments, then known
	// handle syscalls with random (bogus) handle arguments. Every call must be rejected with
	// an error rather than crash the kernel - the boundary validates its inputs, and a caller
	// cannot reach authority it was never handed. The thread completing at all is itself the
	// survival check. (Fixed-seed xorshift, so the run is deterministic.)
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		let mut seed: u64 = 0x1357_2468_face_b00c;
		let mut next = || -> u64 {
			seed ^= seed << 13;
			seed ^= seed >> 7;
			seed ^= seed << 17;
			seed
		};
		unsafe {
			// Unknown syscall numbers (well above the defined range) must be rejected.
			for _ in 0..1024 {
				let num = 10_000 + (next() % 0x00ff_ffff);
				let r = arch::syscall::invoke(num, next(), next(), next(), next());
				assert!(syscall::sys_is_err(r), "an unknown syscall number must return an error");
			}
			// Known handle syscalls with random handle arguments. The fuzz thread's handle
			// table is empty, so every random handle resolves to nothing and is rejected
			// before any user buffer is touched - a bogus capability grants no authority.
			let ops = [syscall::SYS_HANDLE_CLOSE, syscall::SYS_HANDLE_DUPLICATE, syscall::SYS_MEMORY_MAP, syscall::SYS_MEMORY_UNMAP];
			for _ in 0..1024 {
				let op = ops[(next() as usize) % ops.len()];
				let r = arch::syscall::invoke(op, next(), next(), next(), next());
				assert!(syscall::sys_is_err(r), "a syscall on a bogus handle must return an error");
			}
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn(body, 0);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the syscall fuzz thread did not finish - the kernel did not survive");
}

tagged_test!(object_info_get_reports_object, [Syscall], id = "kernel.kernel.object_info_get_reports_object", covers = ["kernel"]);
fn object_info_get_reports_object() {
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	// object_info_get introspects a handle in the caller's table, so it runs inside
	// a spawned kernel thread (which has one). It reports the object's identity,
	// type, the rights the handle confers, and the object's byte size, and rejects
	// an unknown handle.
	extern "C" fn body(_arg: u64) {
		use object::ObjectType;
		use object::rights::Rights;
		unsafe {
			let handle = arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, 4096, 0, 0, 0);
			assert!(!syscall::sys_is_err(handle));
			let mut info = syscall::ObjectInfo { koid: 0, object_type: 0, rights: 0, generation: 0, size: 0 };
			let info_ptr = &mut info as *mut syscall::ObjectInfo as u64;
			let size = core::mem::size_of::<syscall::ObjectInfo>() as u64;
			let got = arch::syscall::invoke(syscall::SYS_OBJECT_INFO_GET, handle, info_ptr, size, 0);
			assert_eq!(got, 1);
			assert!(info.koid >= 1);
			assert_eq!(info.object_type, ObjectType::MemoryObject.code());
			assert_eq!(info.rights, Rights::ALL.bits());
			assert!(info.generation >= 1);
			assert_eq!(info.size, 4096, "a MemoryObject reports its real byte size");
			// an unknown handle is rejected with the bad-handle error
			let bad = arch::syscall::invoke(syscall::SYS_OBJECT_INFO_GET, 0xdead_beef, info_ptr, size, 0);
			assert_eq!(bad as i64, syscall::ERR_BAD_HANDLE);
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn(body, 0);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst));
}

tagged_test!(system_graph_reflects_live_state, [Kernel], id = "kernel.kernel.system_graph_reflects_live_state", covers = ["kernel"]);
fn system_graph_reflects_live_state() {
	use object::address_space::AddressSpace;
	use object::channel::Channel;
	use object::domain::Domain;
	use object::process::Process;
	use object::rights::Rights;
	use object::{KernelObject, ObjectType};
	// A standalone Domain with one process holding two handles. Collecting the
	// graph from that Domain must reflect the live structure exactly: one process
	// with two handles, one of them the channel we installed - with its koid, type
	// and rights intact. Dropping the process removes it from the graph.
	let domain = Domain::new(1 << 20, 16, 8);
	let process = Process::new(AddressSpace::kernel(), domain.clone()).expect("a test process");
	let (endpoint, _peer) = Channel::create();
	let channel_koid = endpoint.header().koid();
	process.install(endpoint, Rights::READ | Rights::WRITE).expect("a handle in a test process");
	process.install(object::event::Event::create().expect("a test event"), Rights::ALL).expect("a handle in a test process");

	let node = graph::collect_from(&domain);
	assert_eq!(node.koid, domain.header().koid());
	assert_eq!(node.processes.len(), 1, "the Domain has one live process");
	let proc_node = &node.processes[0];
	assert_eq!(proc_node.koid, process.header().koid());
	assert_eq!(proc_node.handles.len(), 2, "the process holds two handles");
	let channel_handle = proc_node.handles.iter().find(|h| h.koid == channel_koid).expect("the channel handle should appear in the graph");
	assert_eq!(channel_handle.object_type, ObjectType::Channel);
	assert_eq!(channel_handle.rights, Rights::READ | Rights::WRITE);

	// Dropping the process removes it from the live graph.
	drop(process);
	let after = graph::collect_from(&domain);
	assert_eq!(after.processes.len(), 0, "the process is gone after it drops");
}

tagged_test!(process_counters_track_ipc_and_resources, [Process], id = "kernel.kernel.process_counters_track_ipc_and_resources", covers = ["kernel"]);
fn process_counters_track_ipc_and_resources() {
	use object::address_space::AddressSpace;
	use object::domain::Domain;
	use object::process::Process;
	use object::rights::Rights;
	// The per-process observability counters SYS_PROCESS_STATS_GET reads back: a fresh
	// process has done no IPC and holds nothing, recording sends and receives bumps the
	// IPC volume independently, installing handles grows the handle count, and a kill is
	// observable as the FAILED liveness the stats syscall derives.
	let domain = Domain::new(1 << 20, 16, 8);
	let process = Process::new(AddressSpace::kernel(), domain.clone()).expect("a test process");
	assert_eq!(process.messages_sent(), 0);
	assert_eq!(process.messages_received(), 0);
	assert_eq!(process.handle_count(), 0);
	assert_eq!(process.memory_bytes(), 0, "a kernel process owns no user frames");

	process.record_send();
	process.record_send();
	process.record_recv();
	assert_eq!(process.messages_sent(), 2, "two sends counted");
	assert_eq!(process.messages_received(), 1, "one recv counted");

	process.install(object::event::Event::create().expect("a test event"), Rights::ALL).expect("a handle in a test process");
	process.install(object::event::Event::create().expect("a test event"), Rights::ALL).expect("a handle in a test process");
	assert_eq!(process.handle_count(), 2, "two installed handles");

	// Liveness the stats syscall reports: not killed here, killed after terminate().
	assert!(!process.is_killed(), "a live process is not failed");
	process.terminate();
	assert!(process.is_killed(), "a terminated process reports as failed");
}

tagged_test!(userspace_runs_and_ipcs, [Process], id = "kernel.kernel.userspace_runs_and_ipcs", covers = ["kernel"]);
fn userspace_runs_and_ipcs() {
	use object::channel::Channel;
	// Hand a fresh kernel thread one end of a channel and let it drop to ring 3
	// running the embedded user program. The program makes a capability-gated
	// channel send (a syscall from userspace) and exits; the kernel reads the
	// message back through the peer endpoint it kept.
	let (ep0, ep1) = Channel::create();
	sched::spawn_with_object(user_thread_body, ep0, object::rights::Rights::ALL);
	sched::run_until_idle();
	let message = ep1.recv().expect("ring-3 program sent a message");
	assert_eq!(&message.bytes[..], b"OK");
}

tagged_test!(userspace_yields_cooperatively, [Process, Scheduler], id = "kernel.kernel.userspace_yields_cooperatively", covers = ["kernel"]);
fn userspace_yields_cooperatively() {
	use object::channel::Channel;
	// Two ring-3 threads share one core and each call SYS_YIELD several times
	// before sending "OK". The yields interleave them through the scheduler, which
	// only works if every syscall saves its user return state (rip/rsp/rflags) and
	// its kernel syscall stack per thread - a single per-CPU slot would be clobbered
	// by the sibling and one thread would return to the wrong context. Both messages
	// arriving proves the save path is per-thread.
	let (k0, u0) = Channel::create();
	let (k1, u1) = Channel::create();
	sched::spawn_with_object(user_yield_thread_body, u0, object::rights::Rights::ALL);
	sched::spawn_with_object(user_yield_thread_body, u1, object::rights::Rights::ALL);
	sched::run_until_idle();
	assert_eq!(&k0.recv().expect("first ring-3 thread sent a message").bytes[..], b"OK");
	assert_eq!(&k1.recv().expect("second ring-3 thread sent a message").bytes[..], b"OK");
}

tagged_test!(fault_isolation_kills_only_process, [Kernel, Process], id = "kernel.kernel.fault_isolation_kills_only_process", covers = ["kernel"]);
fn fault_isolation_kills_only_process() {
	use core::sync::atomic::Ordering;
	use object::domain::Domain;
	// A ring-3 thread dereferences a bad pointer. The kernel must terminate only
	// that process - not panic - and teardown must refund every resource it held to
	// its Domain. The thread runs in a bounded Domain and is not retained here, so
	// reaping it drops the Process and runs the refunds.
	let domain = Domain::new(1 << 20, 8, 4);
	sched::spawn_in(domain.clone(), user_fault_thread_body, 0).expect("spawn faulting thread");
	sched::run_until_idle();
	// Reaching here means the kernel survived the ring-3 fault and resumed
	// scheduling. The fault was recorded with the expected cause and address.
	assert_eq!(FAULT_GOT.load(Ordering::SeqCst), 1, "fault info should be recorded");
	assert_eq!(FAULT_KIND.load(Ordering::SeqCst), fault::FAULT_PAGE);
	assert_eq!(FAULT_ADDR.load(Ordering::SeqCst), arch::usermode::FAULT_PROBE_ADDR);
	// Teardown refunded the open MemoryObject (memory + handle) and the thread slot.
	assert_eq!(domain.account().memory().used(), 0, "memory refunded");
	assert_eq!(domain.account().handles().used(), 0, "handles refunded");
	assert_eq!(domain.account().threads().used(), 0, "thread slot refunded");
}

tagged_test!(
	#[cfg(target_arch = "x86_64")]
	writable_pages_are_not_executable,
	[Kernel, ArchX86_64],
	id = "kernel.kernel.writable_pages_are_not_executable",
	covers = ["kernel"]
);
#[cfg(target_arch = "x86_64")]
fn writable_pages_are_not_executable() {
	use core::sync::atomic::Ordering;
	use object::domain::Domain;
	// W^X: a ring-3 thread jumps into its own writable stack page. With EFER.NXE on
	// and the stack mapped NO_EXECUTE, the instruction FETCH page-faults (error code
	// bit 4) before a single stack byte executes, the kernel kills only that
	// process, and the recorded fault names the stack address it tried to run.
	assert!(arch::paging::nx_enabled(), "the test hardware supports NX");
	let domain = Domain::new(1 << 20, 8, 4);
	sched::spawn_in(domain.clone(), user_nx_thread_body, 0).expect("spawn nx probe thread");
	sched::run_until_idle();
	assert_eq!(NX_GOT.load(Ordering::SeqCst), 1, "fault info should be recorded");
	assert_eq!(NX_KIND.load(Ordering::SeqCst), fault::FAULT_PAGE);
	let addr = NX_ADDR.load(Ordering::SeqCst);
	assert!((USER_STACK_VA..USER_STACK_VA + mem::frame::PAGE_SIZE).contains(&addr), "the fault is inside the stack page");
	assert!(NX_CODE.load(Ordering::SeqCst) & 0x10 != 0, "the fault is an instruction fetch");
	assert_eq!(domain.account().threads().used(), 0, "thread slot refunded");
}

tagged_test!(
	#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
	a_fresh_user_context_carries_no_kernel_register_state_either_way,
	[Kernel, ArchAarch64, ArchRiscv64],
	id = "kernel.kernel.a_fresh_user_context_carries_no_kernel_register_state_either_way",
	covers = ["kernel"]
);
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn a_fresh_user_context_carries_no_kernel_register_state_either_way() {
	use core::sync::atomic::Ordering;
	use object::domain::Domain;
	// KERN-ARCH-002, both directions across the same excursion.
	//
	// OUT: the first `eret` to EL0 handed over every register untouched - x1 the user stack
	// pointer, x3 the SPSR, x4 the address of the thread's resume slot and x5 the parked kernel
	// stack pointer, two kernel POINTERS, plus x6..x30 and the whole SIMD file holding whatever the
	// kernel last computed. The probe folds all of it together and requires zero, so a leak in any
	// one register fails this whether or not anyone thought to name that register.
	//
	// BACK: AAPCS64 makes d8..d15 callee-saved, and the `SYS_USER_EXIT` return path restored GPRs
	// only - so a user program writing to them, which it is entitled to do, corrupted the kernel's
	// own callee-saved state on the way out. The probe leaves canaries there and the program
	// deliberately clobbers all eight.
	//
	// RISCV64 THE SAME, REGISTER BY REGISTER. Its way into U-mode cleared nothing: the program's
	// first instruction found ra a kernel return address, tp this hart's per-CPU block, a3 the
	// address of the thread's resume slot, a1 and a2 the stack and the argument again, and the s
	// registers, the FP file and fcsr whatever the kernel had in them. Its program stores each
	// register to a word of its own, and the kernel's side plants a canary in every register the way
	// in does not itself use, so a failure names each register that crossed, and its value, however
	// the kernel happened to leave it. The way back is fs0..fs11, as d8..d15 are on aarch64.
	let domain = Domain::new(1 << 20, 8, 4);
	sched::spawn_in(domain.clone(), user_register_scrub_thread_body, 0).expect("spawn register scrub thread");
	sched::run_until_idle();
	#[cfg(target_arch = "aarch64")]
	{
		let seen = SCRUB_WORDS[0].load(Ordering::SeqCst);
		assert_eq!(seen, 0, "ring 3 could see {seen:#x} in registers the kernel handed it");
		let fp = SCRUB_FP.load(Ordering::SeqCst);
		assert_eq!(fp, 0, "the excursion did not give back d8..d15 (bit 0 = d8): {fp:#010b}");
	}
	#[cfg(target_arch = "riscv64")]
	{
		let started = RiscvStartRegisters(core::array::from_fn(|at| SCRUB_WORDS[at].load(Ordering::SeqCst)));
		assert!(started.as_handed_over(), "ring 3 started with {started}");
		let fp = SCRUB_FP.load(Ordering::SeqCst);
		assert_eq!(fp, 0, "the excursion did not give back fs0..fs11 (bit 0 = fs0): {fp:#014b}");
	}
	assert_eq!(domain.account().threads().used(), 0, "thread slot refunded");
}

// The register-scrub page as riscv64's program writes it - fcsr at word 0, x<n> at word n, f<n> at
// word 32 + n - against what each word must hold: the stack and the argument `enter` handed over,
// and zero in every other. Displayed, it is the registers that crossed, with their values.
#[cfg(target_arch = "riscv64")]
struct RiscvStartRegisters([u64; 64]);
#[cfg(target_arch = "riscv64")]
impl RiscvStartRegisters {
	// Word n's name for n below 32: x<n> by its ABI name, and fcsr in the word x0 needs none of.
	const NAMES: &'static str = "fcsr ra sp gp tp t0 t1 t2 s0 s1 a0 a1 a2 a3 a4 a5 a6 a7 s2 s3 s4 s5 s6 s7 s8 s9 s10 s11 t3 t4 t5 t6";

	fn handed_over(at: usize) -> u64 {
		match at {
			2 => USER_STACK_VA + mem::frame::PAGE_SIZE,
			10 => SCRUB_DATA_VA,
			_ => 0,
		}
	}

	fn as_handed_over(&self) -> bool {
		(0..64).all(|at| self.0[at] == Self::handed_over(at))
	}
}
#[cfg(target_arch = "riscv64")]
impl core::fmt::Display for RiscvStartRegisters {
	fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
		let mut first = true;
		for at in (0..64).filter(|&at| self.0[at] != Self::handed_over(at)) {
			f.write_str(if first { "" } else { ", " })?;
			first = false;
			match Self::NAMES.split(' ').nth(at) {
				Some(name) => write!(f, "{name}={:#x}", self.0[at])?,
				None => write!(f, "f{}={:#x}", at - 32, self.0[at])?,
			}
		}
		Ok(())
	}
}

tagged_test!(
	#[cfg(target_arch = "x86_64")]
	an_ordinary_ring_three_exception_kills_the_process_and_not_the_machine,
	[Kernel, ArchX86_64],
	id = "kernel.kernel.an_ordinary_ring_three_exception_kills_the_process_and_not_the_machine",
	covers = ["kernel"]
);
#[cfg(target_arch = "x86_64")]
fn an_ordinary_ring_three_exception_kills_the_process_and_not_the_machine() {
	use core::sync::atomic::Ordering;
	use object::domain::Domain;
	// KERN-ARCH-004. Page faults and #GP asked which privilege level raised them; nothing else did.
	// A ring-3 `ud2` or divide by zero took the fatal halt path and stopped every CPU - so any
	// unprivileged process could end the machine with one instruction.
	//
	// THE TEST RETURNING IS HALF THE ASSERTION. On the tree before the fix this function does not
	// report a failure: the suite stops, because there is nothing left running to report it with.
	for (probe, name, kind) in [(0u64, "ud2", fault::FAULT_INVALID_OPCODE), (1u64, "divide by zero", fault::FAULT_DIVIDE)] {
		EXC_GOT.store(0, Ordering::SeqCst);
		EXC_KIND.store(0, Ordering::SeqCst);
		let domain = Domain::new(1 << 20, 8, 4);
		sched::spawn_in(domain.clone(), user_exception_thread_body, probe).expect("spawn exception probe thread");
		sched::run_until_idle();
		assert_eq!(EXC_GOT.load(Ordering::SeqCst), 1, "{name}: the kernel recorded a fault for the process it killed");
		assert_eq!(EXC_KIND.load(Ordering::SeqCst), kind, "{name}: and recorded which exception it was");
		// AND THE PROCESS ALONE. Its Domain's thread slot comes back, which is teardown having run
		// for that process and nothing else.
		assert_eq!(domain.account().threads().used(), 0, "{name}: the thread slot is refunded");
	}
	// And the kernel is still scheduling: a plain kernel thread runs to completion afterwards.
	static RAN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
	extern "C" fn after(_arg: u64) {
		RAN.store(true, Ordering::SeqCst);
	}
	RAN.store(false, Ordering::SeqCst);
	sched::spawn(after, 0);
	sched::run_until_idle();
	assert!(RAN.load(Ordering::SeqCst), "the scheduler still runs threads after two ring-3 exceptions");
}

tagged_test!(a_thread_cannot_be_started_at_an_address_the_ring_transition_would_fault_on, [Kernel, Process], id = "kernel.kernel.a_thread_cannot_be_started_at_an_address_the_ring_transition_would_fault_on", covers = ["kernel"]);
fn a_thread_cannot_be_started_at_an_address_the_ring_transition_would_fault_on() {
	use core::sync::atomic::{AtomicI64, Ordering};
	// KERN-ARCH-005. `entry` and `stack_top` were stored as given and reached the ring transition
	// unexamined. The kernel builds an IRET frame from them and executes `iretq` at CPL0, so a
	// NONCANONICAL value raises #GP or #SS *before* the privilege change completes - a
	// kernel-origin fault, on the fatal path, from a syscall any process may make.
	//
	// Refused up front now, and this asks for each shape that would have got there: a noncanonical
	// entry, a noncanonical stack, a kernel-half entry, a kernel-half stack, and a misaligned
	// stack. The addresses beyond the canonical hole are written out rather than derived, because
	// the point is the number the CPU would have rejected.
	static RESULTS: [AtomicI64; 6] = [const { AtomicI64::new(0) }; 6];
	extern "C" fn prober(_arg: u64) {
		unsafe {
			let child = arch::syscall::invoke(syscall::SYS_PROCESS_CREATE, 0, 0, 0, 0);
			assert!((child as i64) > 0, "process_create");
			let top = memlayout::USER_STACK_TOP;
			// Noncanonical: inside the hole no 48-bit (or Sv39) address space can name.
			let noncanonical: u64 = 0x0001_0000_0000_0000;
			let kernel_half = memlayout::USER_VA_END;
			let probes = [
				(noncanonical, top),            // noncanonical entry
				(0x1000, noncanonical),         // noncanonical stack
				(kernel_half, top),             // kernel-half entry
				(0x1000, kernel_half + 0x1000), // kernel-half stack
				(0x1000, top - 1),              // misaligned stack
				(0x1000, top),                  // and one that is fine, so the refusals are about the address
			];
			for (index, (entry, stack)) in probes.iter().enumerate() {
				let got = arch::syscall::invoke(syscall::SYS_THREAD_CREATE, child, *entry, *stack, 0);
				RESULTS[index].store(got as i64, Ordering::SeqCst);
			}
		}
	}
	sched::spawn(prober, 0);
	sched::run_until_idle();
	for (index, what) in ["a noncanonical entry", "a noncanonical stack", "a kernel-half entry", "a kernel-half stack", "a misaligned stack"].iter().enumerate() {
		assert_eq!(RESULTS[index].load(Ordering::SeqCst), abi::ERR_INVALID, "{what} is refused before the thread exists");
	}
	// THE CONTROL. Without it every assertion above would hold for a `thread_create` that refused
	// everything, which is not the property - the property is that it refuses THESE.
	assert!(RESULTS[5].load(Ordering::SeqCst) > 0, "a lower-half, aligned start is still accepted");
}

tagged_test!(
	#[cfg(target_arch = "riscv64")]
	a_user_breakpoint_kills_the_process_and_not_the_machine,
	[Kernel],
	id = "kernel.kernel.a_user_breakpoint_kills_the_process_and_not_the_machine",
	covers = ["kernel"]
);
#[cfg(target_arch = "riscv64")]
fn a_user_breakpoint_kills_the_process_and_not_the_machine() {
	use core::sync::atomic::Ordering;
	use object::domain::Domain;
	// KERN-ARCH-003. The breakpoint branch decided the instruction's length by READING it at
	// `sepc`, before asking which privilege level raised the trap. Trap entry clears
	// `sstatus.SUM`, so for a U-mapped page that supervisor read faults - nested, with no usercopy
	// fixup, onto the fatal path. Any RISC-V user process could stop the machine with one `ebreak`.
	//
	// Both encodings, because the length calculation was the reason for the read: `ebreak` is four
	// bytes, `c.ebreak` is two. And an illegal instruction beside them, which reaches the same
	// U-mode path and is the RISC-V counterpart of the x86 `ud2` case.
	//
	// THE TEST RETURNING IS HALF THE ASSERTION: before the fix the suite stops here instead.
	for (probe, name, kind) in [(0u64, "illegal instruction", fault::FAULT_INVALID_OPCODE), (1u64, "ebreak", fault::FAULT_BREAKPOINT), (2u64, "c.ebreak", fault::FAULT_BREAKPOINT)] {
		EXC_GOT.store(0, Ordering::SeqCst);
		EXC_KIND.store(0, Ordering::SeqCst);
		let domain = Domain::new(1 << 20, 8, 4);
		sched::spawn_in(domain.clone(), user_exception_thread_body, probe).expect("spawn exception probe thread");
		sched::run_until_idle();
		assert_eq!(EXC_GOT.load(Ordering::SeqCst), 1, "{name}: the kernel recorded a fault for the process it killed");
		assert_eq!(EXC_KIND.load(Ordering::SeqCst), kind, "{name}: and recorded which exception it was");
		assert_eq!(domain.account().threads().used(), 0, "{name}: the thread slot is refunded");
	}
	static RAN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
	extern "C" fn after(_arg: u64) {
		RAN.store(true, Ordering::SeqCst);
	}
	RAN.store(false, Ordering::SeqCst);
	sched::spawn(after, 0);
	sched::run_until_idle();
	assert!(RAN.load(Ordering::SeqCst), "the scheduler still runs threads after three ring-3 exceptions");
}

// The aarch64 counterpart: aarch64 has no x86 page-fault error code (the NX bit + the
// `& 0x10` fetch bit above are x86-specific). It encodes W^X with the UXN descriptor
// bit and reports the fault in ESR_EL1, so the same NX probe is checked through the
// aarch64 exception class instead.
tagged_test!(
	#[cfg(target_arch = "aarch64")]
	writable_pages_are_not_executable,
	[Kernel, ArchAarch64],
	id = "kernel.kernel.writable_pages_are_not_executable",
	covers = ["kernel"]
);
#[cfg(target_arch = "aarch64")]
fn writable_pages_are_not_executable() {
	use core::sync::atomic::Ordering;
	use object::domain::Domain;
	// W^X on aarch64 (UXN): `map_page` sets UXN on a WRITABLE page, so a ring-3 thread
	// jumping into its own writable stack page takes an EL0 instruction abort on the
	// FETCH (before a stack byte runs); the kernel kills only that process and records
	// the stack address it tried to run and the faulting ESR.
	let domain = Domain::new(1 << 20, 8, 4);
	sched::spawn_in(domain.clone(), user_nx_thread_body, 0).expect("spawn nx probe thread");
	sched::run_until_idle();
	assert_eq!(NX_GOT.load(Ordering::SeqCst), 1, "fault info should be recorded");
	assert_eq!(NX_KIND.load(Ordering::SeqCst), fault::FAULT_PAGE);
	let addr = NX_ADDR.load(Ordering::SeqCst);
	assert!((USER_STACK_VA..USER_STACK_VA + mem::frame::PAGE_SIZE).contains(&addr), "the fault is inside the stack page");
	// The aarch64-specific angle: the recorded error_code is ESR_EL1, whose exception
	// class (bits 31:26) is 0x20 - an Instruction Abort from a lower EL (EL0), i.e. the
	// fault was an instruction fetch blocked by UXN, not a data access (which is 0x24).
	let ec = (NX_CODE.load(Ordering::SeqCst) >> 26) & 0x3f;
	assert_eq!(ec, 0x20, "the W^X fault is an EL0 instruction abort (UXN), not a data abort");
	assert_eq!(domain.account().threads().used(), 0, "thread slot refunded");
}

// The riscv64 counterpart: riscv has no x86 page-fault error code nor aarch64 ESR; a W^X
// fetch fault is just the scause exception code. On Sv39 a WRITABLE leaf leaves the X bit
// clear (map_page only sets X for an executable mapping), so the same NX probe is checked
// through scause instead.
tagged_test!(
	#[cfg(target_arch = "riscv64")]
	writable_pages_are_not_executable,
	[Kernel, ArchRiscv64],
	id = "kernel.kernel.writable_pages_are_not_executable",
	covers = ["kernel"]
);
#[cfg(target_arch = "riscv64")]
fn writable_pages_are_not_executable() {
	use core::sync::atomic::Ordering;
	use object::domain::Domain;
	// W^X on riscv (Sv39): a WRITABLE leaf PTE has its X bit clear, so a U-mode thread
	// jumping into its own writable stack page takes an instruction page fault on the
	// FETCH (before a stack byte runs); the kernel kills only that process and records the
	// stack address it tried to run.
	let domain = Domain::new(1 << 20, 8, 4);
	sched::spawn_in(domain.clone(), user_nx_thread_body, 0).expect("spawn nx probe thread");
	sched::run_until_idle();
	assert_eq!(NX_GOT.load(Ordering::SeqCst), 1, "fault info should be recorded");
	assert_eq!(NX_KIND.load(Ordering::SeqCst), fault::FAULT_PAGE);
	let addr = NX_ADDR.load(Ordering::SeqCst);
	assert!((USER_STACK_VA..USER_STACK_VA + mem::frame::PAGE_SIZE).contains(&addr), "the fault is inside the stack page");
	// The riscv-specific angle: the recorded error_code is scause, which is 12 - an
	// instruction page fault (the fetch blocked by the clear X bit), not a load (13) or
	// store (15) page fault.
	assert_eq!(NX_CODE.load(Ordering::SeqCst), 12, "the W^X fault is an instruction page fault (scause 12)");
	assert_eq!(domain.account().threads().used(), 0, "thread slot refunded");
}

tagged_test!(
	#[cfg(target_arch = "x86_64")]
	kernel_access_to_user_memory_is_refused_outside_the_window,
	[Kernel, ArchX86_64],
	id = "kernel.kernel.kernel_access_to_user_memory_is_refused_outside_the_window",
	covers = ["kernel"]
);
#[cfg(target_arch = "x86_64")]
fn kernel_access_to_user_memory_is_refused_outside_the_window() {
	use mem::frame;
	// SMAP/SMEP: a kernel dereference of a USER-mapped page outside the sanctioned
	// user_access window must page-fault (SMAP), and a ring-0 jump into a
	// USER-mapped page must page-fault as an instruction fetch (SMEP) - a kernel
	// bug can neither silently read user memory nor execute it. Each probe runs in
	// its own kernel thread; the armed page-fault handler recognizes the expected
	// fault and retires the thread instead of halting the machine. The probe VA is
	// clear of every other test's user pages.
	const SMAP_PROBE_VA: u64 = 0x0000_0000_4100_0000;
	assert!(arch::paging::smap_enabled(), "the test hardware supports SMAP");
	assert!(arch::paging::smep_enabled(), "the test hardware supports SMEP");
	let frame = frame::allocate().expect("probe frame");
	// Stamp a marker through the HHDM so a silent (unrefused) read would be visible.
	unsafe { ((mem::hhdm_offset() + frame) as *mut u64).write_volatile(0x5341_4645) };
	// Map it USER (no NX: the SMEP probe below fetches from it; SMAP alone must
	// refuse the data read regardless of NX).
	arch::paging::map_page(SMAP_PROBE_VA, frame, arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER);
	// Probe 1 (SMAP): a plain kernel read of the user page. Only Copy values live
	// across the faulting access - the handler retires this thread mid-statement.
	extern "C" fn smap_probe(_arg: u64) {
		fault::arm_smap_probe(SMAP_PROBE_VA);
		let value = unsafe { (SMAP_PROBE_VA as *const u64).read_volatile() };
		// Reached only if SMAP failed to refuse the access.
		panic!("SMAP did not refuse a kernel read of user memory (read {:#x})", value);
	}
	sched::spawn(smap_probe, 0);
	sched::run_until_idle();
	let code = fault::smap_probe_hit().expect("the kernel read of user memory faulted");
	assert!(code & 0x1 != 0, "the SMAP refusal is a protection fault on a present page");
	assert!(code & 0x10 == 0, "the SMAP refusal is a data access, not a fetch");
	// The sanctioned window still reads it fine - the copy paths keep working.
	let through_window = arch::paging::user_access(|| unsafe { (SMAP_PROBE_VA as *const u64).read_volatile() });
	assert_eq!(through_window, 0x5341_4645, "the sanctioned user_access window reads the page");
	// Probe 2 (SMEP): a ring-0 jump into the user page. The fetch faults before a
	// single byte executes, so the page's content never matters.
	extern "C" fn smep_probe(_arg: u64) {
		fault::arm_smap_probe(SMAP_PROBE_VA);
		let target: extern "C" fn() = unsafe { core::mem::transmute::<u64, extern "C" fn()>(SMAP_PROBE_VA) };
		target();
		panic!("SMEP did not refuse a kernel jump into user memory");
	}
	sched::spawn(smep_probe, 0);
	sched::run_until_idle();
	let code = fault::smap_probe_hit().expect("the kernel jump into user memory faulted");
	assert!(code & 0x10 != 0, "the SMEP refusal is an instruction fetch");
	// The probe threads died mid-body: clean their mapping up here.
	arch::paging::unmap_page(SMAP_PROBE_VA);
	unsafe { frame::deallocate(frame) };
}

// THE SAME PROPERTY ON riscv64, where the mechanism is SSTATUS.SUM rather than SMAP: outside
// `user_access` a supervisor load of a U-mapped page faults, and a supervisor FETCH from one faults
// whatever SUM says, because SUM covers data access only.
//
// NOT ON aarch64, and the reason belongs here rather than in a disabled test. The tested CPU is a
// cortex-a72, which is ARMv8.0 and has no PAN: EL1 may read an EL0 page and there is nothing to
// refuse it. `aarch64::paging::user_access` is a passthrough that says so at its own call site. Two
// targets of three refuse a stray kernel read of user memory and one cannot, and that asymmetry is
// the finding - a stub answering "refused" there would be a test asserting a protection the machine
// does not have.
tagged_test!(
	#[cfg(target_arch = "riscv64")]
	kernel_access_to_user_memory_is_refused_outside_the_window,
	[Kernel, Memory, ArchRiscv64],
	id = "kernel.kernel.kernel_access_to_user_memory_is_refused_outside_the_window",
	covers = ["kernel"]
);
#[cfg(target_arch = "riscv64")]
fn kernel_access_to_user_memory_is_refused_outside_the_window() {
	use mem::frame;
	// Clear of every other test's user pages, like the x86_64 probe address.
	const SUM_PROBE_VA: u64 = 0x0000_0000_4100_0000;
	// riscv64 scause codes for the two refusals.
	const LOAD_PAGE_FAULT: u64 = 13;
	const INSTRUCTION_PAGE_FAULT: u64 = 12;
	let frame = frame::allocate().expect("probe frame");
	// A marker written through the direct map, so an unrefused read would be visible rather than
	// reading whatever the frame held.
	unsafe { ((mem::hhdm_offset() + frame) as *mut u64).write_volatile(0x5341_4645) };
	// USER and executable: the fetch probe below runs from it, and SUM must refuse the data read
	// regardless of that.
	arch::paging::map_page(SUM_PROBE_VA, frame, arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER);
	// Probe 1: a plain supervisor read outside the window. Only Copy values live across the
	// faulting access - the trap handler retires this thread mid-statement.
	extern "C" fn sum_probe(_arg: u64) {
		fault::arm_smap_probe(SUM_PROBE_VA);
		let value = unsafe { (SUM_PROBE_VA as *const u64).read_volatile() };
		panic!("SUM did not refuse a kernel read of user memory (read {:#x})", value);
	}
	sched::spawn(sum_probe, 0);
	sched::run_until_idle();
	let cause = fault::smap_probe_hit().expect("the kernel read of user memory faulted");
	assert_eq!(cause & 0xff, LOAD_PAGE_FAULT, "the refusal is a load page fault, not a fetch");
	// The sanctioned window still reads it - the copy paths keep working.
	let through_window = arch::paging::user_access(|| unsafe { (SUM_PROBE_VA as *const u64).read_volatile() });
	assert_eq!(through_window, 0x5341_4645, "the sanctioned user_access window reads the page");
	// Probe 2: a supervisor jump into the user page. SUM does not cover instruction fetch, so this
	// faults whether the window is open or not - which is the point: there is no window for it.
	extern "C" fn fetch_probe(_arg: u64) {
		fault::arm_smap_probe(SUM_PROBE_VA);
		let target: extern "C" fn() = unsafe { core::mem::transmute::<u64, extern "C" fn()>(SUM_PROBE_VA) };
		target();
		panic!("a supervisor fetch from user memory was not refused");
	}
	sched::spawn(fetch_probe, 0);
	sched::run_until_idle();
	let cause = fault::smap_probe_hit().expect("the kernel fetch from user memory faulted");
	assert_eq!(cause & 0xff, INSTRUCTION_PAGE_FAULT, "the refusal is an instruction page fault");
	// The probe threads died mid-body: clean their mapping up here.
	arch::paging::unmap_page(SUM_PROBE_VA);
	unsafe { frame::deallocate(frame) };
}

tagged_test!(a_user_stack_grows_on_demand_past_its_initial_pages, [Kernel, Memory], id = "kernel.kernel.a_user_stack_grows_on_demand_past_its_initial_pages", covers = ["kernel"]);
fn a_user_stack_grows_on_demand_past_its_initial_pages() {
	use core::sync::atomic::Ordering;
	use object::domain::Domain;
	// Demand-paged stacks: nothing below USER_STACK_TOP is mapped up front for this
	// probe, and the Domain's default ceiling is megabytes. The probe touches 100
	// pages (400 kB - past the old eagerly-mapped 256 kB, let alone the 8-page
	// initial mapping) walking down; every touch page-faults, the handler maps the
	// missing page and the instruction resumes, and the probe reaches its clean
	// exit. The Domain's stack account holds exactly the grown bytes while the
	// process lives and refunds them when it is reaped.
	let domain = Domain::new(1 << 22, 8, 4);
	sched::spawn_in(domain.clone(), user_stack_probe_thread_body, 100).expect("spawn stack probe");
	sched::run_until_idle();
	assert_eq!(STACK_GOT.load(Ordering::SeqCst), 0, "a grown stack records no fault");
	assert_eq!(STACK_USED.load(Ordering::SeqCst), 100 * mem::frame::PAGE_SIZE, "the stack account holds the grown pages");
	assert_eq!(domain.account().stack().used(), 0, "the stack bytes are refunded at teardown");
	assert_eq!(domain.account().threads().used(), 0, "thread slot refunded");
}

tagged_test!(recursion_past_the_stack_floor_is_killed, [Kernel, Memory, Process], id = "kernel.kernel.recursion_past_the_stack_floor_is_killed", covers = ["kernel"]);
fn recursion_past_the_stack_floor_is_killed() {
	use core::sync::atomic::Ordering;
	use mem::frame::PAGE_SIZE;
	use object::domain::Domain;
	// The hard floor: the Domain's stack ceiling is squeezed to 16 pages, so the
	// probe's 15 touches above the one-page guard grow, and the 16th - the guard
	// page itself - is a genuine fault that kills the process (runaway recursion
	// dies instead of eating the machine).
	let domain = Domain::new(1 << 22, 8, 4);
	domain.account().stack().set_limit(16 * PAGE_SIZE);
	sched::spawn_in(domain.clone(), user_stack_probe_thread_body, 32).expect("spawn stack probe");
	sched::run_until_idle();
	assert_eq!(STACK_GOT.load(Ordering::SeqCst), 1, "overrunning the floor records a fault");
	assert_eq!(STACK_KIND.load(Ordering::SeqCst), fault::FAULT_PAGE);
	assert_eq!(STACK_ADDR.load(Ordering::SeqCst), memlayout::USER_STACK_TOP - 16 * PAGE_SIZE, "the kill lands on the guard page at the floor");
	assert_eq!(STACK_USED.load(Ordering::SeqCst), 15 * PAGE_SIZE, "only the pages above the guard grew");
	assert_eq!(domain.account().stack().used(), 0, "the stack bytes are refunded at teardown");
	assert_eq!(domain.account().threads().used(), 0, "thread slot refunded");
}

tagged_test!(domain_hierarchy_limit_is_enforced_through_memory_create, [Domain, Kernel], id = "kernel.kernel.domain_hierarchy_limit_is_enforced_through_memory_create", covers = ["kernel"]);
fn domain_hierarchy_limit_is_enforced_through_memory_create() {
	use core::sync::atomic::{AtomicBool, AtomicI64, Ordering};
	use object::domain::{Domain, UNLIMITED};
	static DONE: AtomicBool = AtomicBool::new(false);
	static THIRD: AtomicI64 = AtomicI64::new(0);
	// The parent caps memory at two pages; the unbounded child may create two
	// objects but the third is refused through the actual syscall path.
	let parent = Domain::new(8192, UNLIMITED, UNLIMITED);
	let child = Domain::new_child(&parent, UNLIMITED, UNLIMITED, UNLIMITED).expect("a live parent takes a child");
	extern "C" fn body(_arg: u64) {
		unsafe {
			assert!(!syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, 4096, 0, 0, 0)));
			assert!(!syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, 4096, 0, 0, 0)));
			THIRD.store(arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, 4096, 0, 0, 0) as i64, Ordering::SeqCst);
		}
		DONE.store(true, Ordering::SeqCst);
	}
	assert!(sched::spawn_in(child.clone(), body, 0).is_some());
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst));
	assert_eq!(THIRD.load(Ordering::SeqCst), syscall::ERR_RESOURCE_EXHAUSTED, "parent limit binds through the syscall path");
	// The body exited without closing its objects; teardown refunds them.
	assert_eq!(child.account().memory().used(), 0, "child memory refunded");
	assert_eq!(parent.account().memory().used(), 0, "parent aggregate memory refunded");
	let stats = syscall::domain_stats_snapshot(&parent);
	assert_eq!(stats.memory_used, 0, "Domain stats reports the refunded live usage");
	assert_eq!(stats.memory_peak, 8192, "Domain stats preserves the observed memory high-water mark");
}

tagged_test!(domain_kill_frees_subtree, [Kernel, Process], id = "kernel.kernel.domain_kill_frees_subtree", covers = ["kernel"]);
fn domain_kill_frees_subtree() {
	use core::sync::atomic::{AtomicI64, Ordering};
	use object::domain::Domain;
	use object::rights::Rights;
	static KILL_RET: AtomicI64 = AtomicI64::new(-100);
	// Build a Domain subtree parent -> child, run two parked processes under the
	// child that each hold a MemoryObject, then kill the PARENT through the real
	// domain_kill syscall. The whole subtree must be torn down: the parkers'
	// resources refunded and their threads reaped, leaving both Domains' accounts
	// at zero. Killing a parent thus terminates every descendant process.
	let parent = Domain::new(1 << 20, 16, 8);
	let child = Domain::new_child(&parent, 1 << 20, 16, 8).expect("a live parent takes a child");
	// The killer runs in the root Domain (so it is not itself killed); it is
	// seeded with a handle to the parent Domain and kills it.
	extern "C" fn killer(domain_handle: u64) {
		let ret = unsafe { arch::syscall::invoke(syscall::SYS_DOMAIN_KILL, domain_handle, 0, 0, 0) };
		KILL_RET.store(ret as i64, Ordering::SeqCst);
	}
	// Spawn the parkers before the killer so they run first: they create their
	// objects and park, and only then does the killer tear the subtree down.
	sched::spawn_in(child.clone(), domain_parker, 0).expect("spawn parker 0");
	sched::spawn_in(child.clone(), domain_parker, 0).expect("spawn parker 1");
	sched::spawn_with_object(killer, parent.clone(), Rights::MANAGE);
	sched::run_until_idle();
	// The kill syscall succeeded and the subtree was fully reclaimed: the killed
	// processes' handles (and the memory those objects pinned) were freed eagerly,
	// and the parked threads self-terminated and were reaped.
	assert_eq!(KILL_RET.load(Ordering::SeqCst), 0, "domain_kill returned ok");
	assert_eq!(child.account().memory().used(), 0, "child memory refunded");
	assert_eq!(child.account().handles().used(), 0, "child handles refunded");
	assert_eq!(child.account().threads().used(), 0, "child threads refunded");
	assert_eq!(parent.account().memory().used(), 0, "parent aggregate memory refunded");
	assert_eq!(parent.account().handles().used(), 0, "parent aggregate handles refunded");
	assert_eq!(parent.account().threads().used(), 0, "parent aggregate threads refunded");
}

tagged_test!(channel_capability_transfer_is_zero_copy, [Ipc, Memory, Syscall], id = "kernel.kernel.channel_capability_transfer_is_zero_copy", covers = ["kernel"]);
fn channel_capability_transfer_is_zero_copy() {
	use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
	// Zero-copy: a 1 MB buffer is transferred as a capability, not copied. The
	// producer marks the far end of the buffer and sends only a 3-byte note plus
	// the handle; the consumer maps the same object and reads the mark back. That
	// the far-end mark survives while only 3 bytes crossed the channel proves the
	// pages were shared, not copied. Runs in a thread (syscalls need a handle table).
	static DONE: AtomicBool = AtomicBool::new(false);
	static MARKER: AtomicU64 = AtomicU64::new(0);
	static NOTE_LEN: AtomicU64 = AtomicU64::new(0);
	extern "C" fn body(_arg: u64) {
		const BUF_LEN: u64 = 0x10_0000; // 1 MB
		const MARK: u64 = 0xa5a5_0000_5a5a_1111;
		unsafe {
			let mut client: u64 = 0;
			let mut server: u64 = 0;
			let created = arch::syscall::invoke(syscall::SYS_CHANNEL_CREATE, &mut client as *mut u64 as u64, &mut server as *mut u64 as u64, 0, 0);
			assert!(!syscall::sys_is_err(created));
			// produce: mark the last 8 bytes of a 1 MB object, then unmap it
			let mo = arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, BUF_LEN, 0, 0, 0);
			assert!(!syscall::sys_is_err(mo));
			let virt = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, mo, 0, 0, 0);
			assert!(!syscall::sys_is_err(virt));
			((virt + BUF_LEN - 8) as *mut u64).write_volatile(MARK);
			arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, mo, 0, 0, 0);
			// transfer the capability with a tiny note instead of the buffer bytes
			let note = *b"BIG";
			let sent = arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, client, note.as_ptr() as u64, note.len() as u64, mo);
			assert!(!syscall::sys_is_err(sent));
			// consume: receive the note + handle, map the object, read the far mark
			let mut buf = [0u8; 8];
			let mut xfer: u64 = 0;
			let n = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV, server, buf.as_mut_ptr() as u64, buf.len() as u64, &mut xfer as *mut u64 as u64);
			assert!(!syscall::sys_is_err(n));
			NOTE_LEN.store(n as u64, Ordering::SeqCst);
			assert_ne!(xfer, 0);
			let virt2 = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, xfer, 0, 0, 0);
			assert!(!syscall::sys_is_err(virt2));
			MARKER.store(((virt2 + BUF_LEN - 8) as *const u64).read_volatile(), Ordering::SeqCst);
			arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, xfer, 0, 0, 0);
			arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, xfer, 0, 0, 0);
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn(body, 0);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst));
	// the far-end mark came through intact, and only the 3-byte note crossed the
	// channel: the 1 MB buffer was shared by capability, never copied.
	assert_eq!(MARKER.load(Ordering::SeqCst), 0xa5a5_0000_5a5a_1111);
	assert_eq!(NOTE_LEN.load(Ordering::SeqCst), 3);
}

// Create a channel pair through the syscall, returning both endpoint handles. `depth` bounds
// the queue, which is what lets a test arrange a send that must be refused.
unsafe fn channel_pair(depth: u64) -> (u64, u64) {
	let mut first = 0u64;
	let mut second = 0u64;
	let result = unsafe { arch::syscall::invoke(syscall::SYS_CHANNEL_CREATE, &mut first as *mut u64 as u64, &mut second as *mut u64 as u64, depth, 0) };
	assert_eq!(result as i64, 0, "channel_create");
	(first, second)
}

// Does `handle` still name anything in the caller's table? Asked with OBJECT_INFO_GET, which
// requires `Rights::NONE` and so answers exactly this and nothing else. `CHANNEL_PEEK` looks
// like the natural probe and is not: it reports WOULD_BLOCK for a live endpoint with an empty
// queue, which is every endpoint here. `HANDLE_DUPLICATE` is not it either - it needs the
// DUPLICATE right, so it answers a question about rights rather than about existence.
unsafe fn handle_is_live(handle: u64) -> bool {
	let mut info = [0u8; 256];
	assert!(info.len() >= core::mem::size_of::<syscall::ObjectInfo>(), "the info buffer must fit an ObjectInfo");
	!syscall::sys_is_err(unsafe { arch::syscall::invoke(syscall::SYS_OBJECT_INFO_GET, handle, info.as_mut_ptr() as u64, info.len() as u64, 0) })
}

// How many handles the calling thread's process holds. Read from the table rather than by
// probing values: a handle packs a generation above its index, so the raw numbers are large
// and sparse and there is no range to scan. The absolute count depends on what the thread was
// seeded with, so it is only ever compared against itself.
fn live_handle_count() -> u64 {
	sched::current_thread().expect("a current thread").process().handle_count()
}

tagged_test!(a_refused_capability_send_leaves_every_handle_with_the_sender, [Process, Syscall, Ipc], id = "kernel.kernel.a_refused_capability_send_leaves_every_handle_with_the_sender", covers = ["kernel"]);
fn a_refused_capability_send_leaves_every_handle_with_the_sender() {
	// A batch transfer is all-or-nothing in BOTH directions, and the second direction is the
	// one with nowhere to put a mistake. Taking every handle under one lock is the easy half;
	// what happens when the send THEN fails - a full queue, a closed peer - decides whether the
	// caller still owns what it tried to give away. Losing them there is an unrecoverable loss
	// of authority, and leaving them taken-but-not-sent is the same thing with the objects
	// still alive.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			// A transport one message deep, filled, so the capability send onto it must fail.
			let (transport, _peer) = channel_pair(1);
			let payload = [0u8; 8];
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, transport, payload.as_ptr() as u64, payload.len() as u64, 0) as i64, 0, "the first message fills the queue");
			assert!(syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, transport, payload.as_ptr() as u64, payload.len() as u64, 0)), "the second must be refused");

			let (carried_a, _a) = channel_pair(4);
			let (carried_b, _b) = channel_pair(4);
			let (carried_c, _c) = channel_pair(4);
			let request = [3u64, carried_a, carried_b, carried_c];
			let before = live_handle_count();
			assert!(syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND_CAPS, transport, payload.as_ptr() as u64, payload.len() as u64, request.as_ptr() as u64)), "a capability send onto a full queue must be refused");

			// The capabilities come back TO THE HANDLES THEY CAME FROM.
			//
			// This assertion used to say the opposite - that the old values were dead and the
			// capabilities had reappeared under new handles nobody was told about - and called
			// that "the honest outcome of a move that had to be undone". The count was right, so
			// the kernel looked correct, and what it actually meant was that userspace could not
			// reach them: a caller doing the only sensible thing with a failed send, closing what
			// it could not hand over, closed a value that was already dead. One capability leaked
			// per failed transfer, out of code that was doing exactly the right thing, with
			// nothing in the ABI able to tell it otherwise.
			//
			// A refused send now costs the caller nothing at all - not the capability, and not the
			// handle it was named by.
			for handle in [carried_a, carried_b, carried_c] {
				assert!(handle_is_live(handle), "a refused send must give the handle back, not reissue the capability elsewhere");
			}
			assert_eq!(live_handle_count(), before, "a refused send must leave the sender exactly the capabilities it had");

			// and the handles still WORK: a live slot that cannot be used is a leak with better
			// manners.
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, carried_a, 0, 0, 0) as i64, 0, "the returned handle closes like any other");
			assert_eq!(live_handle_count(), before - 1, "and closing it releases exactly one");
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the transfer thread ran to completion");
}

tagged_test!(a_receiver_too_small_for_a_message_keeps_it_queued, [Process, Syscall, Ipc], id = "kernel.kernel.a_receiver_too_small_for_a_message_keeps_it_queued", covers = ["kernel"]);
fn a_receiver_too_small_for_a_message_keeps_it_queued() {
	// A message that cannot be delivered has to stay deliverable. Taking it off the queue and
	// then reporting that the buffer was too small destroys a message nobody can retry - and
	// the caller that would have retried with a bigger buffer has nothing left to retry for.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let (sender, receiver) = channel_pair(4);
			let (carried, _peer) = channel_pair(4);
			let payload = [0xABu8; 64];
			let request = [1u64, carried];
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND_CAPS, sender, payload.as_ptr() as u64, payload.len() as u64, request.as_ptr() as u64) as i64, 0, "the capability send succeeds");

			// Too small, twice: the second attempt is what proves the first did not consume
			// the message.
			let mut small = [0u8; 8];
			let mut caps_out = [0u64; abi::MAX_MESSAGE_CAPS + 1];
			for attempt in 0..2 {
				assert!(syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_CHANNEL_RECV_CAPS, receiver, small.as_mut_ptr() as u64, small.len() as u64, caps_out.as_mut_ptr() as u64)), "attempt {attempt} with an 8-byte buffer must be refused");
			}

			// And a big enough buffer still gets the whole thing, capability included.
			let mut big = [0u8; 64];
			assert!(!syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_CHANNEL_RECV_CAPS, receiver, big.as_mut_ptr() as u64, big.len() as u64, caps_out.as_mut_ptr() as u64)), "a buffer the message fits must receive it");
			assert_eq!(big, payload, "the payload survived the two refusals intact");
			assert_eq!(caps_out[0], 1, "the capability came with it");
			assert!(handle_is_live(caps_out[1]), "and it arrived as a live capability");
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the receive thread ran to completion");
}

tagged_test!(a_batch_naming_one_handle_twice_is_refused_whole, [Process, Syscall, Ipc], id = "kernel.kernel.a_batch_naming_one_handle_twice_is_refused_whole", covers = ["kernel"]);
fn a_batch_naming_one_handle_twice_is_refused_whole() {
	// The duplication that needs no race: name the same handle twice in one batch, and a
	// transfer that clones each entry independently mints a second capability without the
	// DUPLICATE right. Refused through the syscall here rather than on the predicate alone -
	// this thread has a handle table, so the whole path runs.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let (transport, _peer) = channel_pair(8);
			let (carried, _a) = channel_pair(4);
			let (other, _b) = channel_pair(4);
			let payload = [0u8; 4];
			for request in [[2u64, carried, carried, 0], [3, carried, other, carried]] {
				assert!(syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND_CAPS, transport, payload.as_ptr() as u64, payload.len() as u64, request.as_ptr() as u64)), "a batch naming one handle twice must be refused");
			}
			// And refused WHOLE: both handles still work, so nothing was taken on the way to
			// the refusal.
			for handle in [carried, other] {
				assert!(handle_is_live(handle), "a refused batch must leave every handle it named");
			}
			// A batch of distinct handles goes through, so the refusal is about the repeat and
			// not about the call.
			let request = [2u64, carried, other, 0];
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND_CAPS, transport, payload.as_ptr() as u64, payload.len() as u64, request.as_ptr() as u64) as i64, 0, "distinct handles transfer");
			assert!(!handle_is_live(carried), "and that batch DID take them");
			assert!(!handle_is_live(other));
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the batch thread ran to completion");
}

tagged_test!(starting_a_thread_twice_runs_it_once, [Process, Scheduler], id = "kernel.kernel.starting_a_thread_twice_runs_it_once", covers = ["kernel"]);
fn starting_a_thread_twice_runs_it_once() {
	// The start gate. A thread built suspended and released twice must be enqueued once - the
	// same thread on a run queue twice is two cores switching into one context, which is a
	// corrupted stack rather than a slow thread. The gate is a compare-exchange on `started`,
	// and the second caller has to learn it lost rather than be silently ignored.
	use core::sync::atomic::{AtomicU64, Ordering};
	static RUNS: AtomicU64 = AtomicU64::new(0);
	extern "C" fn body(_arg: u64) {
		RUNS.fetch_add(1, Ordering::SeqCst);
	}
	RUNS.store(0, Ordering::SeqCst);
	let process = object::process::Process::new(object::address_space::AddressSpace::kernel(), sched::root_domain()).expect("a test process");
	let thread = sched::thread_create_suspended(process, body, 0).expect("a suspended thread");
	assert!(sched::thread_start(thread.clone()), "the first release starts it");
	assert!(!sched::thread_start(thread.clone()), "the second must report that it lost, not enqueue again");
	assert!(!sched::thread_start(thread.clone()), "and so must every one after that");
	sched::run_until_idle();
	assert_eq!(RUNS.load(Ordering::SeqCst), 1, "the body ran more than once: the thread was enqueued twice");
}

tagged_test!(a_wake_can_only_be_claimed_once, [Process, Scheduler, Smp], id = "kernel.kernel.a_wake_can_only_be_claimed_once", covers = ["kernel"]);
fn a_wake_can_only_be_claimed_once() {
	// A blocked thread can be made ready by more than one source at the same instant - a
	// message arriving as its deadline passes, two peers signalling one event - and exactly one
	// of them may enqueue it. Two enqueues of one thread is two cores switching into one
	// context, which is a corrupted stack rather than a slow thread.
	//
	// `try_claim_wake` is that decision. It is tested directly, not through `wake_thread`:
	// enqueueing a thread that was never parked would put a context with no saved stack pointer
	// on a run queue. The claim is the part that has to be exactly once.
	//
	// Sequentially, and deliberately so. The concurrent version of this - two cores in a
	// rendezvous loop racing the same claim - was written first and is the reason this comment
	// exists: it passed, and it made two unrelated timing-sensitive tests fail afterwards, by
	// holding two cores in tight spin loops on a machine that has other work. What it bought
	// over this was confidence that the claim is a compare-exchange, which is visible in the
	// one line that implements it. What it cost was a suite that no longer meant anything.
	extern "C" fn never_runs(_arg: u64) {}
	let process = object::process::Process::new(object::address_space::AddressSpace::kernel(), sched::root_domain()).expect("a test process");
	let subject = sched::thread_create_suspended(process, never_runs, 0).expect("a suspended subject");

	for round in 0..8 {
		subject.set_state(object::thread::ThreadState::Blocked);
		assert!(subject.try_claim_wake(), "round {round}: the first claim on a blocked thread must win");
		assert!(!subject.try_claim_wake(), "round {round}: a second claim must lose - the thread is already Ready");
		assert!(!subject.try_claim_wake(), "round {round}: and so must every one after it");
		assert_eq!(subject.state(), object::thread::ThreadState::Ready, "the winning claim leaves it Ready");
	}
	// A thread that is not blocked cannot be claimed at all, which is the same guarantee from
	// the other side: a wake arriving for a thread that already woke changes nothing.
	subject.set_state(object::thread::ThreadState::Running);
	assert!(!subject.try_claim_wake(), "a running thread is not claimable");
	subject.set_state(object::thread::ThreadState::Exited);
	assert!(!subject.try_claim_wake(), "nor is an exited one");
}

tagged_test!(a_terminating_process_takes_no_new_mappings, [Process, Syscall, Memory], id = "kernel.kernel.a_terminating_process_takes_no_new_mappings", covers = ["kernel"]);
fn a_terminating_process_takes_no_new_mappings() {
	// Cleanup takes a snapshot of what to unmap. A mapping registered after that snapshot is
	// one nothing will ever collect: the page tables keep it while the frames go back to the
	// allocator. So the map syscalls have to refuse from the moment termination begins, not
	// from the moment it finishes.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let page = mem::frame::PAGE_SIZE;
			let object = arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, page, 0, 0, 0);
			assert!(!syscall::sys_is_err(object), "memory_object_create");
			// It maps while the process is alive, so the refusal below is about termination.
			let base = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, object, 0, 0, 0);
			assert!(!syscall::sys_is_err(base), "the map succeeds before termination");
			assert_eq!(arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, object, 0, 0, 0) as i64, 0);

			// Begin terminating without going through the kill path, which would also stop
			// this thread - what is under test is the map syscall's own check.
			let thread = sched::current_thread().expect("a current thread");
			thread.process().begin_terminating_for_test();
			assert!(syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_MEMORY_MAP, object, 0, 0, 0)), "a map must be refused once the process is terminating");
			// The handle is still good - the refusal is about the process, not the handle -
			// which is what makes the assertion above mean something.
			assert!(!syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_OBJECT_INFO_GET, object, [0u8; 256].as_mut_ptr() as u64, 256, 0)), "the handle itself is still live");
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the termination thread ran to completion");
}

tagged_test!(a_timer_armed_after_the_wait_began_still_wakes_it, [Object, Scheduler, Syscall], id = "kernel.kernel.a_timer_armed_after_the_wait_began_still_wakes_it", covers = ["kernel"]);
fn a_timer_armed_after_the_wait_began_still_wakes_it() {
	// Waiting on a timer that is not armed yet is an ordinary thing to do - the waiter and the
	// arming thread are two independent components - and the waiter has nothing to re-check
	// until somebody tells it to look. Readiness published without a wake is readiness nobody
	// arrives to see, and the thread stays parked for the life of the system.
	//
	// The parking is established rather than assumed: the waiter is run to the point where it
	// has actually blocked, and that is asserted, before the timer is armed at all.
	use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
	static WOKE: AtomicBool = AtomicBool::new(false);
	static RESULT: AtomicU64 = AtomicU64::new(u64::MAX);
	extern "C" fn waiter(handle: u64) {
		// deadline 0 = no timeout of its own, so the ONLY thing that can end this wait is the
		// timer being armed and reaching its deadline.
		let result = unsafe { arch::syscall::invoke(syscall::SYS_WAIT, handle, 0, 0, 0) };
		RESULT.store(result, Ordering::SeqCst);
		WOKE.store(true, Ordering::SeqCst);
	}

	WOKE.store(false, Ordering::SeqCst);
	RESULT.store(u64::MAX, Ordering::SeqCst);
	let timer = object::timer::Timer::create().expect("a test timer");
	let thread = sched::spawn_with_object(waiter, timer.clone(), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(!WOKE.load(Ordering::SeqCst), "the waiter must not return while the timer is unarmed");
	assert_eq!(thread.state(), object::thread::ThreadState::Blocked, "the waiter must be parked, not spinning - otherwise this proves nothing about the wake");

	// Arm it, with a deadline already reached, so the wake is the only thing that can be late.
	timer.set(arch::apic::ticks());
	sched::run_until_idle();
	assert!(WOKE.load(Ordering::SeqCst), "arming a timer must wake a thread already waiting on it");
	assert_eq!(RESULT.load(Ordering::SeqCst), 0, "the wait should report readiness, not a timeout");
}

tagged_test!(wait_any_on_only_a_timer_returns_when_it_fires, [Object, Scheduler, Syscall], id = "kernel.kernel.wait_any_on_only_a_timer_returns_when_it_fires", covers = ["kernel"]);
fn wait_any_on_only_a_timer_returns_when_it_fires() {
	// The same case through `WAIT_ANY`, which derives its block deadline from the set rather
	// than from one object. A set whose only member is an unarmed timer, with no external
	// timeout, has nothing to time out ON - so a waiter that did not get a wake on arming
	// would park forever with no deadline to rescue it.
	use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
	static WOKE: AtomicBool = AtomicBool::new(false);
	static RESULT: AtomicU64 = AtomicU64::new(u64::MAX);
	extern "C" fn waiter(handle: u64) {
		let handles = [handle];
		let result = unsafe { arch::syscall::invoke(syscall::SYS_WAIT_ANY, handles.as_ptr() as u64, 1, 0, 0) };
		RESULT.store(result, Ordering::SeqCst);
		WOKE.store(true, Ordering::SeqCst);
	}

	WOKE.store(false, Ordering::SeqCst);
	RESULT.store(u64::MAX, Ordering::SeqCst);
	let timer = object::timer::Timer::create().expect("a test timer");
	let thread = sched::spawn_with_object(waiter, timer.clone(), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(!WOKE.load(Ordering::SeqCst), "the waiter must not return while the timer is unarmed");
	assert_eq!(thread.state(), object::thread::ThreadState::Blocked, "the waiter must be parked");

	timer.set(arch::apic::ticks());
	sched::run_until_idle();
	assert!(WOKE.load(Ordering::SeqCst), "wait_any over a lone timer must return when it is armed");
	assert_eq!(RESULT.load(Ordering::SeqCst), 0, "it should report index 0 - the handle that became ready");
}

// A fixed-seed xorshift, so every fuzz below is reproducible from its iteration number.
fn xorshift(state: &mut u64) -> u64 {
	*state ^= *state << 13;
	*state ^= *state >> 7;
	*state ^= *state << 17;
	*state
}

tagged_test!(a_fuzzed_capability_batch_never_mints_a_capability, [Syscall, Ipc, Process], id = "kernel.kernel.a_fuzzed_capability_batch_never_mints_a_capability", covers = ["kernel"]);
fn a_fuzzed_capability_batch_never_mints_a_capability() {
	// The capability array is entirely the caller's: a count and a list of handle values, read
	// out of its memory. Counts out of range, handles that name nothing, handles that name the
	// wrong type, the same handle several times, the transport itself in its own batch.
	//
	// The invariant is one number and it is the right one: a transfer MOVES authority, so the
	// number of capabilities the sender holds may fall or stay the same across any call, and may
	// never rise. A batch that minted one would show up here whatever route it took.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let (transport, _peer) = channel_pair(8);
			let mut pool = [0u64; 6];
			for slot in pool.iter_mut() {
				let (endpoint, _other) = channel_pair(2);
				*slot = endpoint;
			}
			let payload = [0u8; 16];
			let mut state: u64 = 0xDEAD_BEEF_C0FF_EE01;
			for iteration in 0..600 {
				// A count that is sometimes legal and sometimes not - zero, over
				// MAX_MESSAGE_CAPS, absurd - because the count is a caller value too.
				let count = match xorshift(&mut state) % 8 {
					0 => 0,
					1 => (abi::MAX_MESSAGE_CAPS + 1) as u64,
					2 => u64::MAX,
					n => n,
				};
				let mut request = [0u64; 9];
				request[0] = count;
				for slot in request[1..].iter_mut() {
					*slot = match xorshift(&mut state) % 4 {
						// a real handle, so batches that could succeed do
						0 | 1 => pool[(xorshift(&mut state) as usize) % pool.len()],
						// the transport itself, which would be sending the floor away
						2 => transport,
						// a value that names nothing
						_ => xorshift(&mut state),
					};
				}
				let before = live_handle_count();
				let result = arch::syscall::invoke(syscall::SYS_CHANNEL_SEND_CAPS, transport, payload.as_ptr() as u64, payload.len() as u64, request.as_ptr() as u64);
				let after = live_handle_count();
				assert!(after <= before, "iteration {iteration} ended with MORE capabilities than it started with ({before} -> {after}): a transfer minted one");
				// A refusal must cost nothing at all; only a success may move handles out.
				if syscall::sys_is_err(result) {
					assert_eq!(after, before, "iteration {iteration}: a refused batch took capabilities with it");
				}
				// Drain, so the transport's queue does not become the only reason for a
				// refusal for the rest of the run.
				let mut drain = [0u8; 16];
				let mut caps_out = [0u64; abi::MAX_MESSAGE_CAPS + 1];
				while !syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_CHANNEL_RECV_CAPS, transport, drain.as_mut_ptr() as u64, drain.len() as u64, caps_out.as_mut_ptr() as u64)) {
					for index in 0..caps_out[0].min(abi::MAX_MESSAGE_CAPS as u64) as usize {
						arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, caps_out[index + 1], 0, 0, 0);
					}
				}
				// Replace anything the fuzz gave away, so later iterations still have real
				// handles to name.
				for slot in pool.iter_mut() {
					if !handle_is_live(*slot) {
						let (endpoint, _other) = channel_pair(2);
						*slot = endpoint;
					}
				}
			}
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the capability fuzz ran to completion");
}

tagged_test!(handle_churn_never_resurrects_a_closed_capability, [Syscall, Process], id = "kernel.kernel.handle_churn_never_resurrects_a_closed_capability", covers = ["kernel"]);
fn handle_churn_never_resurrects_a_closed_capability() {
	// A handle packs a generation above a slot index, and a closed slot goes back on the free
	// list to be reissued. The generation is what keeps the old VALUE from naming the new
	// occupant - a stale handle that comes back to life is authority resurrected, and the
	// holder never asked for it.
	//
	// So: churn the table hard, remember every handle ever closed, and after every round demand
	// that not one of them names anything.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let mut dead: Vec<u64> = Vec::new();
			let mut live: Vec<u64> = Vec::new();
			let mut state: u64 = 0x0123_4567_89AB_CDEF;
			for round in 0..400 {
				match xorshift(&mut state) % 3 {
					// open
					0 => {
						let (endpoint, other) = channel_pair(2);
						live.push(endpoint);
						live.push(other);
					}
					// duplicate an existing one, which installs into a free slot
					1 if !live.is_empty() => {
						let source = live[(xorshift(&mut state) as usize) % live.len()];
						let duplicate = arch::syscall::invoke(syscall::SYS_HANDLE_DUPLICATE, source, (abi::RIGHT_WAIT | abi::RIGHT_READ) as u64, 0, 0);
						if !syscall::sys_is_err(duplicate) {
							live.push(duplicate);
						}
					}
					// close one
					_ if !live.is_empty() => {
						let index = (xorshift(&mut state) as usize) % live.len();
						let handle = live.swap_remove(index);
						assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, handle, 0, 0, 0) as i64, 0, "closing a live handle");
						dead.push(handle);
						// Closing it twice must be refused, not silently accepted.
						assert!(syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, handle, 0, 0, 0)), "round {round}: a handle closed twice was accepted the second time");
					}
					_ => {}
				}
				// Every handle ever closed, checked against the table as it is NOW - after
				// whatever reissues have happened since.
				for &handle in dead.iter() {
					assert!(!handle_is_live(handle), "round {round}: handle {handle:#x} came back to life after being closed");
				}
			}
			assert!(dead.len() > 16, "the churn closed only {} handles: it is not exercising reissue", dead.len());
			for handle in live {
				arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, handle, 0, 0, 0);
			}
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the handle churn ran to completion");
}

tagged_test!(fuzzed_map_and_unmap_sequences_round_trip_the_window, [Syscall, Memory], id = "kernel.kernel.fuzzed_map_and_unmap_sequences_round_trip_the_window", covers = ["kernel"]);
fn fuzzed_map_and_unmap_sequences_round_trip_the_window() {
	// Map and unmap in an order nobody wrote down: doubles, unmaps of things that were never
	// mapped, unmaps repeated, interleaved across several objects. Each call must answer rather
	// than act on a wrong assumption, and when it is all over and everything is unmapped, the
	// virtual window and the frame pool must both be exactly where they started.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			const OBJECTS: usize = 5;
			let page = mem::frame::PAGE_SIZE;
			let mut handles = [0u64; OBJECTS];
			let mut mapped = [false; OBJECTS];
			let mut total_pages = 0u64;
			for (index, slot) in handles.iter_mut().enumerate() {
				let pages = 1 + index as u64 % 3;
				let handle = arch::syscall::invoke(syscall::SYS_MEMORY_OBJECT_CREATE, pages * page, 0, 0, 0);
				assert!(!syscall::sys_is_err(handle), "memory_object_create");
				*slot = handle;
				total_pages += pages;
			}
			let frames_before = mem::frame::free_count();
			let mut state: u64 = 0xF00D_FACE_1357_9BDF;
			for iteration in 0..600 {
				let which = (xorshift(&mut state) as usize) % OBJECTS;
				let handle = handles[which];
				if xorshift(&mut state) % 2 == 0 {
					let result = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, handle, 0, 0, 0);
					if mapped[which] {
						assert!(syscall::sys_is_err(result), "iteration {iteration}: mapping an already-mapped object must be refused");
					} else {
						assert!(!syscall::sys_is_err(result), "iteration {iteration}: mapping an unmapped object must succeed");
						mapped[which] = true;
					}
				} else {
					let result = arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, handle, 0, 0, 0) as i64;
					if mapped[which] {
						assert_eq!(result, 0, "iteration {iteration}: unmapping a mapped object must succeed");
						mapped[which] = false;
					} else {
						assert!(syscall::sys_is_err(result as u64), "iteration {iteration}: unmapping something that is not mapped must be refused");
					}
				}
			}
			for (index, handle) in handles.iter().enumerate() {
				if mapped[index] {
					assert_eq!(arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, *handle, 0, 0, 0) as i64, 0);
				}
			}
			assert_eq!(mem::frame::free_count(), frames_before, "the churn moved the frame pool");
			// And the window took every range back: a fresh map of the largest object still
			// fits where the churn left off rather than climbing away from it.
			let base = arch::syscall::invoke(syscall::SYS_MEMORY_MAP, handles[2], 0, 0, 0);
			assert!(!syscall::sys_is_err(base), "the window still has room after 600 map/unmap rounds");
			assert_eq!(arch::syscall::invoke(syscall::SYS_MEMORY_UNMAP, handles[2], 0, 0, 0) as i64, 0);
			for handle in handles {
				assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, handle, 0, 0, 0) as i64, 0);
			}
			// The pages come back through the QUARANTINE now: a frame that was mapped is not handed
			// to the allocator until a shootdown has retired every core's translation of it, and
			// those are batched rather than taken one span at a time. Draining is what "wait for the
			// shootdown" looks like from here; without it this measures the queue rather than the
			// property.
			assert!(mem::frame::drain_quarantine_fully(64), "the shootdown never completed, so the pages could not come back");
			assert_eq!(mem::frame::free_count() as u64, frames_before as u64 + total_pages, "closing every object must return every page of frames it held");
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the map/unmap fuzz ran to completion");
}

tagged_test!(a_refused_single_capability_send_leaves_the_handle_where_it_was, [Process, Syscall, Ipc], id = "kernel.kernel.a_refused_single_capability_send_leaves_the_handle_where_it_was", covers = ["kernel"]);
fn a_refused_single_capability_send_leaves_the_handle_where_it_was() {
	// The batch send was taught to MOVE a capability and this one was not: it looked the handle up,
	// built a `Capability` from the result - a clone of the authority - sent that, and then closed
	// the caller's handle with the result discarded. Two threads of one process naming the same
	// handle could both look it up, both clone and both send, so one handle became two capabilities
	// without `DUPLICATE`; the loser's close then failed and nobody was told.
	//
	// Two threads is not something this harness can arrange deterministically, so what is asserted
	// here is the property the race exploited: the send is a MOVE, and a refused move costs nothing.
	// A clone-then-close cannot have both halves of that.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			// a transport one message deep, filled, so the capability send onto it must fail.
			let (transport, _peer) = channel_pair(1);
			let payload = [0u8; 8];
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, transport, payload.as_ptr() as u64, payload.len() as u64, 0) as i64, 0, "the first message fills the queue");

			let (carried, _other) = channel_pair(4);
			// The second transport is made BEFORE the count is taken: creating a channel pair costs
			// two handles, and a count taken in between measures the test's own scaffolding.
			let (drain, sink) = channel_pair(4);
			let before = live_handle_count();
			assert!(syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, transport, payload.as_ptr() as u64, payload.len() as u64, carried)), "a send onto a full queue must be refused");
			assert!(handle_is_live(carried), "a refused send gives the handle back, at the value it was named by");
			assert_eq!(live_handle_count(), before, "and leaves the sender exactly the capabilities it had");

			// and a send that SUCCEEDS consumes it - the other half of a move.
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, drain, payload.as_ptr() as u64, payload.len() as u64, carried) as i64, 0, "the send succeeds");
			assert!(!handle_is_live(carried), "a delivered transfer takes the handle with it");
			assert_eq!(live_handle_count(), before - 1, "and exactly one capability left");
			let _ = sink;
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the transfer thread ran to completion");
}

tagged_test!(a_receive_takes_a_message_only_if_it_fits, [Process, Syscall, Ipc], id = "kernel.kernel.a_receive_takes_a_message_only_if_it_fits", covers = ["kernel"]);
fn a_receive_takes_a_message_only_if_it_fits() {
	// `peek_shape` then `recv` were two operations under two separate locks, so a second receiver
	// could take the peeked message in between - and the copy afterwards used the RECEIVED length.
	// A receiver that declared a hundred bytes could be handed a megabyte and the kernel would write
	// all of it into a buffer it had validated for a hundred.
	//
	// The property that closes it is asserted directly: a message that does not fit is REFUSED and
	// LEFT IN THE QUEUE, so there is no window in which a decision about one message is applied to
	// another.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let (tx, rx) = channel_pair(4);
			let big = [0x5Au8; 512];
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, tx, big.as_ptr() as u64, big.len() as u64, 0) as i64, 0, "the message is queued");

			// A buffer far too small for it: refused, and nothing is consumed.
			let mut small = [0u8; 16];
			let mut caps = [0u64; abi::MAX_MESSAGE_CAPS + 1];
			let result = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV_CAPS, rx, small.as_mut_ptr() as u64, small.len() as u64, caps.as_mut_ptr() as u64);
			assert!(syscall::sys_is_err(result), "a message larger than the buffer must be refused");
			assert_eq!(small, [0u8; 16], "and not one byte of it written");

			// The message is still there, and a buffer that fits takes it.
			let mut room = [0u8; 512];
			let taken = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV_CAPS, rx, room.as_mut_ptr() as u64, room.len() as u64, caps.as_mut_ptr() as u64) as i64;
			assert_eq!(taken, 512, "the refused message stayed in the queue for a caller that can hold it");
			assert_eq!(room, big, "and arrived whole");
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the receive thread ran to completion");
}

tagged_test!(a_receive_may_not_install_a_handle_past_the_domains_limit, [Process, Syscall, Ipc], id = "kernel.kernel.a_receive_may_not_install_a_handle_past_the_domains_limit", covers = ["kernel"]);
fn a_receive_may_not_install_a_handle_past_the_domains_limit() {
	// The plain receive installed a transferred capability with `HandleTable::insert`, which charges
	// the Domain and enforces nothing. So a Domain at its handle ceiling received one more, and one
	// more after that: the limit that bounds every other way of acquiring a handle was bypassed by
	// asking a peer to send one. It was not a rare path either - all four of the runtime's receive
	// wrappers issue `SYS_CHANNEL_RECV`.
	//
	// The reason it was written that way is the second half of the property: the message is out of
	// the queue before the install, so a refusal there would destroy a message nobody can retry.
	// Both halves are asserted, because fixing one by breaking the other is the obvious wrong turn.
	use core::sync::atomic::{AtomicI64, Ordering};
	use object::domain::{Domain, UNLIMITED};
	static REFUSED: AtomicI64 = AtomicI64::new(i64::MIN);
	static RETRIED: AtomicI64 = AtomicI64::new(i64::MIN);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let (tx, rx) = channel_pair(4);
			// A capability to transfer, moved out of this table by the send.
			let payload = arch::syscall::invoke(syscall::SYS_EVENT_CREATE, 0, 0, 0, 0);
			assert!(!syscall::sys_is_err(payload), "an event to carry");
			let note = [0xA5u8; 1];
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, tx, note.as_ptr() as u64, note.len() as u64, payload) as i64, 0, "the capability is sent");

			// Fill the table to the Domain's ceiling. Counted by the quota refusing rather than by
			// arithmetic, so the test does not have to know what its own scaffolding cost.
			while !syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_EVENT_CREATE, 0, 0, 0, 0)) {}

			let mut buf = [0u8; 8];
			let mut handle = 0u64;
			REFUSED.store(arch::syscall::invoke(syscall::SYS_CHANNEL_RECV, rx, buf.as_mut_ptr() as u64, buf.len() as u64, &mut handle as *mut u64 as u64) as i64, Ordering::SeqCst);
			assert_eq!(handle, 0, "a refused receive installs nothing");

			// And the message was not destroyed by being refused: make room and it is still there.
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, tx, 0, 0, 0) as i64, 0, "one handle closed makes room for one");
			RETRIED.store(arch::syscall::invoke(syscall::SYS_CHANNEL_RECV, rx, buf.as_mut_ptr() as u64, buf.len() as u64, &mut handle as *mut u64 as u64) as i64, Ordering::SeqCst);
			assert_eq!(buf[0], 0xA5, "and it arrived whole");
			assert!(handle != 0, "with its capability");
		}
	}
	// A ceiling low enough to reach in a few syscalls and high enough for the scaffolding.
	let domain = Domain::new_child(&Domain::root(), UNLIMITED, 16, UNLIMITED).expect("a live parent takes a child");
	sched::spawn_in(domain, body, 0).expect("a thread in the bounded domain");
	sched::run_until_idle();
	assert_eq!(REFUSED.load(Ordering::SeqCst), syscall::ERR_RESOURCE_EXHAUSTED, "a receive that would put the Domain past its handle limit is refused");
	assert_eq!(RETRIED.load(Ordering::SeqCst), 1, "and the message it refused was still in the queue");
}

tagged_test!(a_receive_reserves_what_the_message_needs_not_the_maximum, [Process, Syscall, Ipc], id = "kernel.kernel.a_receive_reserves_what_the_message_needs_not_the_maximum", covers = ["kernel"]);
fn a_receive_reserves_what_the_message_needs_not_the_maximum() {
	// The first transactional receive booked `MAX_MESSAGE_CAPS` slots before it looked, because it
	// had no way to name the message it had inspected: without an identity, a reservation taken
	// after a peek could be spent on a different message. Booking the maximum closed the race and
	// bought a false refusal - a Domain with one free slot could not receive a message carrying one
	// capability. Safe direction, wrong answer.
	//
	// Asserted at exactly one free slot, which is where the two behaviours differ.
	use core::sync::atomic::{AtomicI64, Ordering};
	use object::domain::{Domain, UNLIMITED};
	static ARRIVED: AtomicI64 = AtomicI64::new(i64::MIN);
	static COUNT: AtomicI64 = AtomicI64::new(i64::MIN);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let (tx, rx) = channel_pair(4);
			let payload = arch::syscall::invoke(syscall::SYS_EVENT_CREATE, 0, 0, 0, 0);
			let note = [0x3Cu8; 4];
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, tx, note.as_ptr() as u64, note.len() as u64, payload) as i64, 0, "one capability is sent");
			// Fill to the ceiling, then give back EXACTLY one slot: the message needs one and has
			// one, and `MAX_MESSAGE_CAPS` is four.
			while !syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_EVENT_CREATE, 0, 0, 0, 0)) {}
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, tx, 0, 0, 0) as i64, 0, "one slot freed");

			let mut buf = [0u8; 8];
			let mut caps = [0u64; abi::MAX_MESSAGE_CAPS + 1];
			ARRIVED.store(arch::syscall::invoke(syscall::SYS_CHANNEL_RECV_CAPS, rx, buf.as_mut_ptr() as u64, buf.len() as u64, caps.as_mut_ptr() as u64) as i64, Ordering::SeqCst);
			COUNT.store(caps[0] as i64, Ordering::SeqCst);
		}
	}
	let domain = Domain::new_child(&Domain::root(), UNLIMITED, 16, UNLIMITED).expect("a live parent takes a child");
	sched::spawn_in(domain, body, 0).expect("a thread in the bounded domain");
	sched::run_until_idle();
	assert_eq!(ARRIVED.load(Ordering::SeqCst), 4, "one free slot is enough for a message carrying one capability");
	assert_eq!(COUNT.load(Ordering::SeqCst), 1, "and the capability came with it");
}

tagged_test!(a_handle_reservation_books_the_memory_and_not_only_the_quota, [Process, Memory], id = "kernel.kernel.a_handle_reservation_books_the_memory_and_not_only_the_quota", covers = ["kernel"]);
fn a_handle_reservation_books_the_memory_and_not_only_the_quota() {
	// `reserve` charged the Domain's quota and returned, and its comment said a later install
	// therefore could not be refused for space. It could: `insert_reserved` ends in
	// `self.slots.push(...)`, an infallible `Vec` growth. The quota had said the Domain was ALLOWED
	// another handle; nothing had said the kernel heap could hold one.
	//
	// That sits under a caller whose whole reason for reserving is that it is about to destroy
	// something it cannot get back. Quota granted, message dequeued, `slots` needs to grow, the heap
	// is empty - an allocation abort in the kernel, reachable from ring 3.
	//
	// A reservation no heap could back is the deterministic form of it: no allocator state to
	// arrange, and the answer must be a refusal rather than a success that aborts later.
	use object::domain::{Domain, UNLIMITED};
	use object::handle::HandleTable;

	// Impossible by size alone. Divided down from `usize::MAX` so the byte count does not overflow
	// on the way to the allocator, which would be a different refusal than the one being tested.
	let beyond_any_heap = usize::MAX / 64;

	// No Domain at all: the quota path returns early, so this is the memory half on its own.
	let mut unbounded = HandleTable::new();
	assert!(!unbounded.reserve(beyond_any_heap), "a reservation the heap cannot back must be refused, not granted");

	// And with a Domain whose quota would allow it, nothing is charged for the refusal.
	let domain = Domain::new_child(&Domain::root(), UNLIMITED, UNLIMITED, UNLIMITED).expect("a live parent takes a child");
	let mut table = HandleTable::new();
	table.set_domain(domain.clone());
	assert!(!table.reserve(beyond_any_heap), "an unlimited quota does not make the memory appear");
	assert_eq!(domain.account().handles().used(), 0, "and a refused reservation leaves the account where it was");

	// The ordinary case still works, and the slots it booked are real.
	assert!(table.reserve(8), "a reservation the heap can back is granted");
	table.release_reservation(8);
	assert_eq!(domain.account().handles().used(), 0, "a released reservation gives the quota back");
}

tagged_test!(a_set_that_was_told_it_joined_is_a_set_that_will_be_woken, [Process, Syscall, Ipc], id = "kernel.kernel.a_set_that_was_told_it_joined_is_a_set_that_will_be_woken", covers = ["kernel"]);
fn a_set_that_was_told_it_joined_is_a_set_that_will_be_woken() {
	// `wake_object` copies at most `MAX_SETS_PER_OBJECT` set koids into a stack array and warned
	// that the rest would not be woken. `register_set_observer` never counted what was already
	// registered for a member - so a fifth set could add the same channel, be told it worked, and
	// wait forever.
	//
	// The limit is not the problem and raising it is not the fix: it is what keeps the forwarding
	// off the heap, and the allocation it replaced measured 433,645 ns against a 188,821 ns
	// baseline. What was wrong is that the ceiling was enforced where the wake is DELIVERED and not
	// where the registration is MADE, so success meant something different at the two ends.
	use core::sync::atomic::{AtomicBool, AtomicI64, Ordering};
	static REFUSED: AtomicI64 = AtomicI64::new(i64::MIN);
	static WOKEN: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let (rx, tx) = channel_pair(4);
			let mut sets = [0u64; sched::MAX_SETS_PER_OBJECT];
			for slot in sets.iter_mut() {
				*slot = arch::syscall::invoke(syscall::SYS_WAITSET_CREATE, 0, 0, 0, 0);
				assert!(!syscall::sys_is_err(*slot), "a wait set is created");
				assert!(arch::syscall::invoke(syscall::SYS_WAITSET_ADD, *slot, rx, 0, 0) as i64 > 0, "a set within the limit joins, answering the member's koid");
			}
			// One past the limit. It must be REFUSED rather than admitted and then ignored.
			let extra = arch::syscall::invoke(syscall::SYS_WAITSET_CREATE, 0, 0, 0, 0);
			REFUSED.store(arch::syscall::invoke(syscall::SYS_WAITSET_ADD, extra, rx, 0, 0) as i64, Ordering::SeqCst);

			// And every set that WAS admitted is woken by the member, which is what makes the
			// refusal above a limit rather than an off-by-one.
			let note = [0u8; 4];
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, tx, note.as_ptr() as u64, note.len() as u64, 0) as i64, 0, "the member becomes ready");
			let all = sets.iter().all(|&set| arch::syscall::invoke(syscall::SYS_WAITSET_WAIT, set, 1, 0, 0) as i64 >= 0);
			WOKEN.store(all, Ordering::SeqCst);
		}
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert_eq!(REFUSED.load(Ordering::SeqCst), syscall::ERR_RESOURCE_EXHAUSTED, "a set past what a wake can reach must be refused at the ADD, not silently left unwoken");
	assert!(WOKEN.load(Ordering::SeqCst), "and every set inside the limit still answers for the member");
}

tagged_test!(a_wait_set_registration_is_charged_to_the_domain_that_holds_it, [Process, Syscall, Memory], id = "kernel.kernel.a_wait_set_registration_is_charged_to_the_domain_that_holds_it", covers = ["kernel"]);
fn a_wait_set_registration_is_charged_to_the_domain_that_holds_it() {
	// "A per-Domain bound on registrations" was listed as done and it was not. What existed was
	// `MAX_WAIT_SET_MEMBERS` - a PER-SET ceiling - and the handle quota, which charges a Domain ONE
	// handle for a set holding 256 members plus 256 scheduler observer entries. Neither bounds the
	// registrations, which is where the memory is.
	use core::sync::atomic::{AtomicI64, Ordering};
	use object::domain::{Domain, UNLIMITED};
	static ADDS: AtomicI64 = AtomicI64::new(0);
	static REFUSED: AtomicI64 = AtomicI64::new(i64::MIN);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let set = arch::syscall::invoke(syscall::SYS_WAITSET_CREATE, 0, 0, 0, 0);
			assert!(!syscall::sys_is_err(set), "a wait set is created");
			// Join members until something refuses. With a registration ceiling of four it is the
			// registration quota; without one it would be `MAX_WAIT_SET_MEMBERS` at 256, and the
			// count below is what tells the two apart.
			loop {
				let (rx, _tx) = channel_pair(1);
				let joined = arch::syscall::invoke(syscall::SYS_WAITSET_ADD, set, rx, 0, 0) as i64;
				if joined < 0 {
					REFUSED.store(joined, Ordering::SeqCst);
					return;
				}
				ADDS.fetch_add(1, Ordering::SeqCst);
				assert!(ADDS.load(Ordering::SeqCst) < object::wait_set::MAX_WAIT_SET_MEMBERS as i64, "the registration quota must refuse before the per-set ceiling does, or it is not doing anything");
			}
		}
	}
	let domain = Domain::new_child(&Domain::root(), UNLIMITED, UNLIMITED, UNLIMITED).expect("a live parent takes a child");
	domain.account().wait_registrations().set_limit(4);
	sched::spawn_in(domain.clone(), body, 0).expect("a thread in the bounded domain");
	sched::run_until_idle();
	assert_eq!(ADDS.load(Ordering::SeqCst), 4, "exactly the ceiling's worth of memberships were admitted");
	assert_eq!(REFUSED.load(Ordering::SeqCst), syscall::ERR_RESOURCE_EXHAUSTED, "and the next one is refused");
	// and dropping the set gives every registration back, or the ceiling is a one-way ratchet.
	assert_eq!(domain.account().wait_registrations().used(), 0, "a set that is gone holds no registrations");
}

tagged_test!(a_wait_set_registers_its_members_once_and_wakes_on_any_of_them, [Process, Syscall, Ipc], id = "kernel.kernel.a_wait_set_registers_its_members_once_and_wakes_on_any_of_them", covers = ["kernel"]);
fn a_wait_set_registers_its_members_once_and_wakes_on_any_of_them() {
	// `SYS_WAIT_ANY` takes a fresh array on every call, so the kernel registers a waiter on every
	// object in it and takes them all out again - once per pass, for as long as the caller runs. A
	// set registers each member when it JOINS, and a pass costs one registration and a readiness
	// scan whatever the membership.
	//
	// What is asserted here is the behaviour, not the cost: that a set answers for any member, that
	// membership survives between waits, and that removal takes effect. The cost is the reason the
	// object exists and is measured by the service that uses it.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let set = arch::syscall::invoke(syscall::SYS_WAITSET_CREATE, 0, 0, 0, 0);
			assert!(!syscall::sys_is_err(set), "a wait set is created");

			let (rx_a, tx_a) = channel_pair(4);
			let (rx_b, tx_b) = channel_pair(4);
			let koid_a = arch::syscall::invoke(syscall::SYS_WAITSET_ADD, set, rx_a, 0, 0) as i64;
			assert!(koid_a > 0, "the first member joins, and the add answers its koid");
			let koid_b = arch::syscall::invoke(syscall::SYS_WAITSET_ADD, set, rx_b, 0, 0) as i64;
			assert!(koid_b > 0 && koid_b != koid_a, "the second member joins under its own koid");
			// A member joins once: registering it twice would wake the set twice for one event.
			assert!(syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_WAITSET_ADD, set, rx_a, 0, 0)), "a duplicate member is refused");
			// And a set is not something to put in a set.
			assert!(syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_WAITSET_ADD, set, set, 0, 0)), "a set may not contain a set");

			// Nothing ready yet: a wait with a deadline already past reports that rather than
			// blocking, which is how this test asks "is anything ready" without parking.
			let now = arch::apic::ticks();
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAITSET_WAIT, set, now, 0, 0) as i64, syscall::ERR_TIMED_OUT, "an empty set of ready members times out");

			// The SECOND member becomes readable, and the set answers with its index.
			let payload = [7u8; 4];
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, tx_b, payload.as_ptr() as u64, payload.len() as u64, 0) as i64, 0, "the message is sent");
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAITSET_WAIT, set, 0, 0, 0) as i64, koid_b, "the set answers with the ready member's KOID - the caller needs no mirror of the kernel's ordering");

			// The membership SURVIVES the wait - which is the whole point of the object. A second
			// wait finds the same member ready without anything being registered again.
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAITSET_WAIT, set, 0, 0, 0) as i64, koid_b, "membership outlives a wait");

			// Removing it takes effect, and the first member is still watched. BY KOID, which is what
			// `add` returned - and the reason is the failure the handle form produced: a member could
			// only be named while its handle was open, so a caller that closed a dead peer first left
			// the member in the set forever, waking on a closed channel that is permanently readable.
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAITSET_REMOVE, set, koid_b as u64, 0, 0) as i64, 0, "the member leaves");
			assert!(syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_WAITSET_REMOVE, set, koid_b as u64, 0, 0)), "and leaving twice is refused");

			// And the handle is NOT what names it: passing the handle now removes nothing. Without
			// this the ABI could quietly go back to accepting handles - most handles are small
			// integers and so are most koids, and a test that only ever passed the right one would
			// not notice.
			assert!(syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_WAITSET_REMOVE, set, rx_a, 0, 0)), "a handle is not a koid, and naming one removes nothing");
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAITSET_REMOVE, set, koid_a as u64, 0, 0) as i64, 0, "the first member still leaves by its koid");
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAITSET_ADD, set, rx_a, 0, 0) as i64, koid_a, "and rejoins for the rest of the test");
			let now = arch::apic::ticks();
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAITSET_WAIT, set, now, 0, 0) as i64, syscall::ERR_TIMED_OUT, "with it gone, nothing in the set is ready");
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND, tx_a, payload.as_ptr() as u64, payload.len() as u64, 0) as i64, 0, "the other member gets a message");
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAITSET_WAIT, set, 0, 0, 0) as i64, koid_a, "and the set answers for it");
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the wait-set thread ran to completion");
}

tagged_test!(a_wait_set_member_whose_peer_closes_reports_rather_than_vanishing, [Process, Syscall, Ipc], id = "kernel.kernel.a_wait_set_member_whose_peer_closes_reports_rather_than_vanishing", covers = ["kernel"]);
fn a_wait_set_member_whose_peer_closes_reports_rather_than_vanishing() {
	// The registration-lifetime question, answered and asserted.
	//
	// Three answers were defensible - silent removal, a revocation event, or a stale registration
	// that keeps reporting - and leaving it undefined was not. This kernel keeps the member: the set
	// holds a reference, so a channel whose peer closes does not disappear from under a waiter. It
	// becomes READY, which is what a closed peer is, and the waiter is told; leaving the set is
	// explicit.
	//
	// The alternative would lose an edge. A member silently dropped at the moment it became
	// interesting is a wake nobody gets.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let set = arch::syscall::invoke(syscall::SYS_WAITSET_CREATE, 0, 0, 0, 0);
			let (rx, tx) = channel_pair(4);
			let member = arch::syscall::invoke(syscall::SYS_WAITSET_ADD, set, rx, 0, 0) as i64;
			assert!(member > 0);
			let now = arch::apic::ticks();
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAITSET_WAIT, set, now, 0, 0) as i64, syscall::ERR_TIMED_OUT, "nothing is ready yet");

			// The peer goes. The member stays, and says so.
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, tx, 0, 0, 0) as i64, 0, "the peer closes");
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAITSET_WAIT, set, 0, 0, 0) as i64, member, "a closed peer is a ready member, not an absent one");

			// And the set is exactly as large as it was - retired by KOID, with the member's own
			// handle closed first, which is the ordering the handle form could not survive and the
			// reason this one exists.
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, rx, 0, 0, 0) as i64, 0, "the member's handle is closed BEFORE it leaves the set");
			assert_eq!(arch::syscall::invoke(syscall::SYS_WAITSET_REMOVE, set, member as u64, 0, 0) as i64, 0, "the member is still there to remove, and its closed handle does not hide it");
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the lifetime thread ran to completion");
}

tagged_test!(a_wait_set_has_a_ceiling_and_says_so, [Process, Syscall, Ipc], id = "kernel.kernel.a_wait_set_has_a_ceiling_and_says_so", covers = ["kernel"]);
fn a_wait_set_has_a_ceiling_and_says_so() {
	// A set is kernel memory whose size a userspace caller decides, which is the shape of every
	// quota in this kernel and gets the same treatment: a fixed ceiling first, then a fallible
	// allocation, then a refusal rather than an abort.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let set = arch::syscall::invoke(syscall::SYS_WAITSET_CREATE, 0, 0, 0, 0);
			let mut admitted = 0usize;
			let mut refused = false;
			// One event object per slot: cheaper than a channel pair and waitable all the same.
			for _ in 0..object::wait_set::MAX_WAIT_SET_MEMBERS + 4 {
				let handle = {
					let thread = sched::current_thread().expect("a current thread");
					let event = object::event::Event::create().expect("a test event");
					match thread.handles().lock().try_insert_object(event, object::rights::Rights::ALL) {
						Some(h) => h.raw(),
						None => break,
					}
				};
				if syscall::sys_is_err(arch::syscall::invoke(syscall::SYS_WAITSET_ADD, set, handle, 0, 0)) {
					refused = true;
					break;
				}
				admitted += 1;
			}
			assert!(refused, "the set refuses rather than growing without bound");
			assert_eq!(admitted, object::wait_set::MAX_WAIT_SET_MEMBERS, "and it refuses at its stated ceiling");
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the ceiling thread ran to completion");
}

tagged_test!(a_secure_random_syscall_refuses_rather_than_answering_from_a_formula, [Syscall, Process], id = "kernel.kernel.a_secure_random_syscall_refuses_rather_than_answering_from_a_formula", covers = ["kernel"]);
fn a_secure_random_syscall_refuses_rather_than_answering_from_a_formula() {
	// There was ONE syscall. It answered from the CPU's hardware source where there was one and from
	// a clock-seeded formula where there was not, and userspace saw one answer either way - so
	// anything deriving a key or a token from it was guessable on any machine without the hardware,
	// with nothing to say so.
	//
	// And that was not a corner case: two of this system's three architectures have no hardware
	// source at all, so the formula was the ANSWER there rather than the fallback.
	//
	// Two syscalls now. `SYS_RANDOM_GET` gives hardware or refuses; `SYS_RANDOM_INSECURE` always
	// answers and says in its name what it is. What was wrong was never the formula - a boot
	// identifier wants exactly that - it was the formula arriving under a name that promised
	// otherwise.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let mut buf = [0u8; 32];
			let secure = arch::syscall::invoke(syscall::SYS_RANDOM_GET, buf.as_mut_ptr() as u64, buf.len() as u64, 0, 0) as i64;
			// THREE ANSWERS AND NOT TWO, which is what this assertion used to get wrong.
			//
			// It said "a machine with no hardware source refuses", and that WAS the contract until
			// the seeded pool arrived as the second answer - the whole reason most of this system's
			// machines can answer at all, since two of its three architectures have no instruction.
			// The syscall then answered on aarch64 from a seeded pool while this test still demanded
			// a refusal, and the disagreement was invisible on x86_64 because `RDRAND` takes the
			// first branch there. Found by running the suite on all three targets, which is the only
			// thing that could have found it.
			//
			// WHAT IS REFUSED IS STILL THE THING THAT MATTERS: no hardware AND no seeded pool means
			// `ERR_UNSUPPORTED` and an untouched buffer, rather than a formula under a name that
			// promises otherwise.
			if arch::random::secure_available() {
				assert_eq!(secure, buf.len() as i64, "a machine with a hardware source answers from it");
				assert!(buf.iter().any(|&b| b != 0), "and the answer is not zeros");
			} else if crate::entropy::seeded() {
				assert_eq!(secure, buf.len() as i64, "a machine with no instruction but a SEEDED POOL answers from the pool");
				assert!(buf.iter().any(|&b| b != 0), "and the answer is not zeros");
			} else {
				assert_eq!(secure, syscall::ERR_UNSUPPORTED, "a machine with neither refuses rather than substituting");
				assert_eq!(buf, [0u8; 32], "and writes nothing at all");
			}

			// The other one always answers, on every machine, and says what it is by its name.
			let mut weak = [0u8; 32];
			assert_eq!(arch::syscall::invoke(syscall::SYS_RANDOM_INSECURE, weak.as_mut_ptr() as u64, weak.len() as u64, 0, 0) as i64, weak.len() as i64, "the insecure source always answers");
			assert!(weak.iter().any(|&b| b != 0), "with something");
			// Twice in a row differs, which is all a boot identifier ever wanted from it.
			let mut again = [0u8; 32];
			assert_eq!(arch::syscall::invoke(syscall::SYS_RANDOM_INSECURE, again.as_mut_ptr() as u64, again.len() as u64, 0, 0) as i64, again.len() as i64);
			assert_ne!(weak, again, "two draws differ, which is what 'distinguishable' means");
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the random thread ran to completion");
}

tagged_test!(a_typed_receive_keeps_every_capability_a_client_sent, [Ipc, Channel, Handle, Kernel], id = "kernel.kernel.a_typed_receive_keeps_every_capability_a_client_sent", covers = ["kernel"]);
fn a_typed_receive_keeps_every_capability_a_client_sent() {
	// THE ONE THAT WOULD HAVE FOUND IT ON ITS OWN.
	//
	// `wire` said four capabilities per message, the kernel said four and had the syscalls, and the
	// generated client said four - while `serve` and eleven hand-written dispatch loops received
	// through `SYS_CHANNEL_RECV`, which keeps the first and DROPS THE REST. A client sending stdin,
	// stdout and stderr had two of them destroyed before the dispatch was reached, and the only
	// reason that was not happening in production was that the LSIDL validator refused to let a
	// schema ask for more than one.
	//
	// Both halves are asserted here: the capability-aware receive keeps all of them, and the
	// single-handle receive does not - because the second is the reason the first has to exist, and
	// a test that only proves the good path does not say why it is the good path.
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	extern "C" fn body(_arg: u64) {
		unsafe {
			let payload = [0xABu8; 4];
			// Two, three and four - the pipeline shapes an interface actually asks for.
			for count in 2..=4usize {
				let (sender, receiver) = channel_pair(8);
				let mut sent = [0u64; 4];
				for slot in sent.iter_mut().take(count) {
					let (carried, _peer) = channel_pair(2);
					*slot = carried;
				}
				let mut request = [0u64; 5];
				request[0] = count as u64;
				request[1..=count].copy_from_slice(&sent[..count]);
				assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND_CAPS, sender, payload.as_ptr() as u64, payload.len() as u64, request.as_ptr() as u64) as i64, 0, "a {count}-capability send goes through");

				let mut buf = [0u8; 64];
				let mut caps_out = [0u64; 5];
				let len = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV_CAPS, receiver, buf.as_mut_ptr() as u64, buf.len() as u64, caps_out.as_mut_ptr() as u64) as i64;
				assert_eq!(len, payload.len() as i64, "the payload arrives whole");
				assert_eq!(caps_out[0], count as u64, "and so does every capability: {count} sent, {} received", caps_out[0]);
				for index in 0..count {
					assert!(caps_out[1 + index] != 0, "capability {index} of {count} is a live handle");
					assert!(handle_is_live(caps_out[1 + index]), "capability {index} of {count} works");
				}
			}

			// AND THE PRIMITIVE THAT MADE THE MIGRATION NECESSARY. Three sent, one delivered - not
			// refused, delivered short. This is the documented behaviour of `SYS_CHANNEL_RECV` and
			// it is exactly right for a bootstrap handshake or a stream frame, which carry one by
			// construction. A typed dispatch is neither.
			let (sender, receiver) = channel_pair(8);
			let mut sent = [0u64; 3];
			for slot in sent.iter_mut() {
				let (carried, _peer) = channel_pair(2);
				*slot = carried;
			}
			let request = [3u64, sent[0], sent[1], sent[2]];
			assert_eq!(arch::syscall::invoke(syscall::SYS_CHANNEL_SEND_CAPS, sender, payload.as_ptr() as u64, payload.len() as u64, request.as_ptr() as u64) as i64, 0);
			let mut buf = [0u8; 64];
			let mut one: u64 = 0;
			let len = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV, receiver, buf.as_mut_ptr() as u64, buf.len() as u64, &mut one as *mut u64 as u64) as i64;
			assert_eq!(len, payload.len() as i64);
			assert!(one != 0, "the single-handle receive delivers the first");
			// The other two are gone. The point of the assertion is that this is a REAL loss the
			// receiver cannot detect, which is why nothing typed may go through this call.
			let mut second = [0u64; 5];
			let again = arch::syscall::invoke(syscall::SYS_CHANNEL_RECV_CAPS, receiver, buf.as_mut_ptr() as u64, buf.len() as u64, second.as_mut_ptr() as u64) as i64;
			assert!(syscall::sys_is_err(again as u64), "there is no second message holding the other two - they were dropped with the first receive");
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn_with_object(body, object::event::Event::create().expect("a test event"), object::rights::Rights::ALL);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the capability-count thread ran to completion");
}

// A PROCESS MAY NAME ITSELF, AND NAMING ITSELF DOES NOT GET IT CODE.
//
// The authority a self handle carries is the one thing a program making a thread of its own was
// missing, and it is not the only thing MANAGE grants - so this asserts BOTH halves of the decision
// in one place: the thread half is admitted and the loading half is refused. One without the other
// is a test that would pass against a self handle carrying nothing and against one carrying
// everything.
tagged_test!(a_process_may_manage_itself_but_not_load_code_into_itself, [Syscall, Process, CapabilityTcb, Kernel], id = "kernel.kernel.a_process_may_manage_itself_but_not_load_code_into_itself", covers = ["kernel"]);
fn a_process_may_manage_itself_but_not_load_code_into_itself() {
	use core::sync::atomic::{AtomicBool, Ordering};
	static DONE: AtomicBool = AtomicBool::new(false);
	// SPAWNED, because the syscalls below read the CURRENT thread's handle table and its process -
	// and `sched::spawn` gives the thread a single-thread process of its own, which is exactly the
	// shape `SYS_PROCESS_SELF` is about.
	extern "C" fn body(_: u64) {
		unsafe {
			let me = arch::syscall::invoke(syscall::SYS_PROCESS_SELF, 0, 0, 0, 0);
			assert!(!syscall::sys_is_err(me), "a process can obtain a handle to itself");
			// TWO CALLS ARE TWO HANDLES TO ONE OBJECT, which is what every other minting syscall
			// here does; a call that answered with the same number twice would be caching a
			// capability, and closing one copy would take the other with it.
			let again = arch::syscall::invoke(syscall::SYS_PROCESS_SELF, 0, 0, 0, 0);
			assert!(!syscall::sys_is_err(again));
			assert_ne!(me, again, "each call installs its own handle");

			// A REAL IMAGE, so the refusal below is the guard and not a parse failure. The loader
			// never sees these bytes: the handle check and the self check both run before the copy.
			let bytes = init_package_bytes().expect("init package present");
			let package = pkg::Package::parse(bytes).expect("init package parses");
			let elf = package.lookup(b"log_service.lsexe").expect("log_service.lsexe image");

			// THE HALF THAT IS REFUSED. Mapping executable pages into yourself is the authority
			// that would make W^X a formality, and it is refused on the SELF handle specifically -
			// not on the syscall, which the child below still uses.
			assert_eq!(arch::syscall::invoke(syscall::SYS_PROCESS_LOAD, me, elf.as_ptr() as u64, elf.len() as u64, 0) as i64, syscall::ERR_ACCESS_DENIED, "loading an image into yourself is refused");
			assert_eq!(arch::syscall::invoke(syscall::SYS_PROCESS_LOAD_MODULE, me, elf.as_ptr() as u64, elf.len() as u64, 0) as i64, syscall::ERR_ACCESS_DENIED, "and so is loading a module into yourself");

			// AND THE SAME CALL ON A CHILD STILL WORKS, which is what makes the two assertions above
			// a statement about the HANDLE rather than about the syscall. A guard that refused every
			// load would pass the first two and break every spawn in the system.
			let child = arch::syscall::invoke(syscall::SYS_PROCESS_CREATE, 0, 0, 0, 0);
			assert!(!syscall::sys_is_err(child), "process_create");
			let entry = arch::syscall::invoke(syscall::SYS_PROCESS_LOAD, child, elf.as_ptr() as u64, elf.len() as u64, 0);
			assert!(!syscall::sys_is_err(entry), "loading the same image into a child is unaffected");

			// THE HALF THAT IS ADMITTED, and it is checked as a RIGHTS question rather than by
			// starting a thread: what the decision was about is whether the handle carries MANAGE.
			// A handle that did not would be refused here before the thread was built, and the
			// entry and stack are the ones the syscall already validates.
			let thread = arch::syscall::invoke(syscall::SYS_THREAD_CREATE, me, entry, memlayout::USER_STACK_TOP, 0);
			assert!(!syscall::sys_is_err(thread), "a self handle carries the authority to create a thread");
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, thread, 0, 0, 0) as i64, 0, "the thread was never started and its handle is given back");

			// AND THE CHECK ABOVE IS READING THE RIGHTS AND NOT THE OBJECT, proved on the CHILD
			// handle because that one carries `Rights::ALL` and can therefore be attenuated. The
			// same object, one right short, creates nothing.
			let weaker = arch::syscall::invoke(syscall::SYS_HANDLE_DUPLICATE, child, object::rights::Rights::WAIT.bits() as u64, 0, 0);
			assert!(!syscall::sys_is_err(weaker), "a handle carrying DUPLICATE can be attenuated");
			assert_eq!(arch::syscall::invoke(syscall::SYS_THREAD_CREATE, weaker, entry, memlayout::USER_STACK_TOP, 0) as i64, syscall::ERR_ACCESS_DENIED, "the same object without MANAGE creates nothing");

			// AND THE SELF HANDLE CANNOT BE DUPLICATED, WHICH IS A PROPERTY AND NOT AN OVERSIGHT.
			//
			// It carries MANAGE and nothing else - no DUPLICATE, no TRANSFER - so it can neither be
			// attenuated into a weaker copy nor sent down a channel. The authority to make threads
			// in a process stays with the process that asked for it and cannot be lent, which is
			// what keeps "may a process manage ITSELF" from quietly becoming "may a process hand
			// somebody else authority over it".
			assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_DUPLICATE, me, object::rights::Rights::MANAGE.bits() as u64, 0, 0) as i64, syscall::ERR_ACCESS_DENIED, "a self handle cannot be copied, so it cannot be lent");

			for handle in [me, again, weaker, child] {
				assert_eq!(arch::syscall::invoke(syscall::SYS_HANDLE_CLOSE, handle, 0, 0, 0) as i64, 0);
			}
		}
		DONE.store(true, Ordering::SeqCst);
	}
	sched::spawn(body, 0);
	sched::run_until_idle();
	assert!(DONE.load(Ordering::SeqCst), "the self-handle thread ran to completion");
}

tagged_test!(input_that_arrived_with_no_console_is_not_the_next_console_s_input, [Kernel, Console, Channel], id = "kernel.console.input_that_arrived_with_no_console_is_not_the_next_console_s_input", covers = ["kernel"]);
fn input_that_arrived_with_no_console_is_not_the_next_console_s_input() {
	use object::channel::Channel;

	// A KEYSTROKE IS TYPED AT SOMETHING, and what it is typed at is the console attached when it
	// arrived. The kernel's input ring held every byte whatever the console's state: `feed_serial`
	// pushed unconditionally, `drain` returned at its first line with nothing registered, and the
	// byte waited for whoever attached next.
	//
	// It was found two suites away from here. A test of the privilege gate types one `x` into a
	// console nobody had attached, purely to prove the capability check lets it through; two hundred
	// tests later the terminal test attached a real ConsoleService, typed `ab\n`, and was handed
	// `xab\n`. The terminal was right and its input was not.
	//
	// Both halves are asserted, because closing one leaves the other: a byte fed with NOTHING
	// registered, and a byte fed to a registration whose peer has gone - which is what every console
	// leaves behind when the process holding the far end exits.

	// Nothing registered yet is not guaranteed here - earlier tests attach - so the state this test
	// needs is made rather than assumed: a console that is registered and then abandoned.
	let (dead_far, dead_near) = Channel::create();
	crate::console_input::attach(dead_far);
	drop(dead_near);
	assert!(!crate::console_input::shell_listening(), "a registration whose peer has gone is not a listener");
	assert!(!crate::console_input::feed_serial(b'x'), "a byte typed at a console that has gone is refused, not kept");
	assert!(!crate::console_input::feed(b'y'), "and the same on the keyboard path");

	// AND THE NEXT CONSOLE STARTS EMPTY. This is the attach half: bytes that a live console never
	// took do not cross the boundary to its replacement.
	let (live_far, live_near) = Channel::create();
	crate::console_input::attach(live_far);
	assert!(crate::console_input::shell_listening(), "the fresh console is the listener now");
	assert!(crate::console_input::feed_serial(b'a'), "a byte typed at a live console is taken");
	crate::console_input::drain();

	// One serial byte, delivered as the marker and the byte, and NOTHING in front of it.
	let first = live_near.recv().expect("the console receives what was typed at it");
	assert_eq!(&first.bytes[..], &[crate::console_input::SERIAL_INPUT_MARKER, b'a'][..], "the fresh console is handed its own first byte, not the previous console's leftovers");
	assert!(live_near.recv().is_err(), "and nothing else is waiting behind it");

	// AND THIS TEST LEAVES NO CONSOLE BEHIND EITHER, by the same rule it is asserting.
	drop(live_near);
	assert!(!crate::console_input::shell_listening(), "the stand-in goes away with the test");
}

tagged_test!(two_deliveries_at_once_hand_the_console_every_byte_once_and_in_order, [Kernel, Console, Channel], id = "kernel.console.two_deliveries_at_once_hand_the_console_every_byte_once_and_in_order", covers = ["kernel"]);
// THE INPUT RING IS EMPTIED FROM MORE THAN ONE PLACE: every byte queued delivers what the console will take, and the idle
// hook empties what a full console left waiting. A delivery reads the byte at the front, sends it, and then takes it off
// the front, so two at once sent the same byte twice and the second take dropped one nobody had sent - a command line with
// a character doubled and another missing. Driven here as two cores: this one queues a numbered stream and reads it back,
// while the second delivers in a loop; what the console receives must be exactly what was queued.
fn two_deliveries_at_once_hand_the_console_every_byte_once_and_in_order() {
	use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
	use object::channel::Channel;

	static STOP: AtomicBool = AtomicBool::new(false);
	static ENDED: AtomicBool = AtomicBool::new(false);
	static PASSES: AtomicU64 = AtomicU64::new(0);
	extern "C" fn deliverer(_: u64) {
		while !STOP.load(Ordering::Acquire) {
			crate::console_input::drain();
			PASSES.fetch_add(1, Ordering::Relaxed);
		}
		ENDED.store(true, Ordering::Release);
	}

	if crate::smp::cpu_count() < 2 || !crate::smp::is_online(1) {
		crate::serial_println!("  NOT RUN: one core, and the two deliveries need two");
		return;
	}
	let (far, near) = Channel::create();
	crate::console_input::attach(far);
	STOP.store(false, Ordering::Release);
	ENDED.store(false, Ordering::Release);
	PASSES.store(0, Ordering::Release);
	sched::spawn_on(1, deliverer, 0);
	let started = arch::apic::ticks().saturating_add(500);
	while PASSES.load(Ordering::Acquire) == 0 && arch::apic::ticks() < started {
		core::hint::spin_loop();
	}
	assert!(PASSES.load(Ordering::Acquire) > 0, "the second core is delivering");

	// A NUMBERED STREAM over 251 values, a prime, so a byte doubled or dropped shifts everything after it.
	const BYTES: usize = 40_000;
	let mut queued: alloc::vec::Vec<u8> = alloc::vec::Vec::with_capacity(BYTES);
	let mut received: alloc::vec::Vec<u8> = alloc::vec::Vec::with_capacity(BYTES + 64);
	let take = |received: &mut alloc::vec::Vec<u8>| {
		while let Ok(message) = near.recv() {
			assert_eq!(message.bytes.len(), 2, "one serial byte per message");
			received.push(message.bytes[1]);
		}
	};
	for index in 0..BYTES {
		let byte = (index % 251) as u8;
		if crate::console_input::feed_serial(byte) {
			queued.push(byte);
		}
		take(&mut received);
	}
	STOP.store(true, Ordering::Release);
	let ended = arch::apic::ticks().saturating_add(500);
	while !ENDED.load(Ordering::Acquire) && arch::apic::ticks() < ended {
		core::hint::spin_loop();
	}
	assert!(ENDED.load(Ordering::Acquire), "the second core stopped delivering");
	for _ in 0..1000 {
		crate::console_input::drain();
		take(&mut received);
		if !crate::console_input::held() {
			break;
		}
	}
	take(&mut received);
	let first = queued.iter().zip(received.iter()).position(|(a, b)| a != b);
	assert!(first.is_none() && queued.len() == received.len(), "the console received {} byte(s) for {} queued, the first difference at {:?}, over {} delivery pass(es) on the second core", received.len(), queued.len(), first, PASSES.load(Ordering::Acquire));
	crate::serial_println!("  {} byte(s) queued and received once each, in order, beside {} delivery pass(es) on the second core", queued.len(), PASSES.load(Ordering::Acquire));

	// AND NO CONSOLE IS LEFT BEHIND.
	drop(near);
	assert!(!crate::console_input::shell_listening(), "the stand-in goes away with the test");
}

tagged_test!(a_program_is_never_given_memory_its_previous_owner_wrote, [Memory, Dma], id = "kernel.kernel.a_program_is_never_given_memory_its_previous_owner_wrote", covers = ["kernel"]);
fn a_program_is_never_given_memory_its_previous_owner_wrote() {
	use object::dma_buffer::DmaBuffer;
	use object::domain::Domain;
	use object::memory_object::MemoryObject;
	// THE FRAMES A PROGRAM MAPS COME TO IT ZEROED (2026-11-10). Each case dirties frames with a pattern, gives them
	// back, and asks for exactly the object a program would be given next - then requires that at least one frame
	// really was reused (or the case proves nothing) and that none of them still holds the pattern. Before
	// `frame::scrub`, a fresh memory object got all sixty-four dirtied frames back with the pattern in every one.
	const PAGES: usize = 64;
	const PATTERN: u8 = 0xAB;
	let direct = mem::hhdm_offset();
	let page = mem::frame::PAGE_SIZE as usize;
	let dirty_page = |frame: u64| unsafe { core::ptr::write_bytes((direct + frame) as *mut u8, PATTERN, page) };
	let residue = |frames: &[u64], dirtied: &[u64]| -> (usize, usize) {
		let reused = frames.iter().filter(|frame| dirtied.contains(frame)).count();
		let holding = frames.iter().filter(|&&frame| (0..page).any(|at| unsafe { core::ptr::read_volatile((direct + frame + at as u64) as *const u8) } == PATTERN)).count();
		(reused, holding)
	};
	// Single frames, the way a memory object takes them.
	let mut dirtied: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
	for _ in 0..PAGES {
		let frame = mem::frame::allocate().expect("a frame to dirty");
		dirty_page(frame);
		dirtied.push(frame);
	}
	for &frame in &dirtied {
		// SAFETY: taken above, never mapped, given back once.
		unsafe { mem::frame::deallocate(frame) };
	}
	let object = MemoryObject::create(PAGES * page).expect("a memory object");
	let (reused, holding) = residue(object.frames(), &dirtied);
	assert!(reused > 0, "the memory object reused none of the dirtied frames, so this case shows nothing");
	assert_eq!(holding, 0, "a fresh memory object reused {reused} dirtied frame(s) and {holding} still hold the previous owner's bytes");
	drop(object);
	// A contiguous span, the way a DMA buffer takes one.
	let base = mem::frame::allocate_contiguous(PAGES).expect("a span to dirty");
	let span: alloc::vec::Vec<u64> = (0..PAGES as u64).map(|i| base + i * mem::frame::PAGE_SIZE).collect();
	for &frame in &span {
		dirty_page(frame);
	}
	for &frame in &span {
		// SAFETY: taken above, never mapped, given back once.
		unsafe { mem::frame::deallocate(frame) };
	}
	let domain = Domain::new(1 << 24, 8, 4);
	let Ok(dma) = DmaBuffer::create_in(&domain, PAGES * page) else { panic!("a DMA buffer") };
	let (reused, holding) = residue(dma.frames(), &span);
	assert!(reused > 0, "the DMA buffer reused none of the dirtied span, so this case shows nothing");
	assert_eq!(holding, 0, "a fresh DMA buffer reused {reused} dirtied frame(s) and {holding} still hold the previous owner's bytes");
}

// THE TARGET A RING-3 PROBE JUMPS TO: kernel text whose first instruction EL0 may not execute, so a fetch that is
// allowed is told apart from one that is refused - an undefined instruction at EL0 against an instruction abort.
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(".section .text.kernel_text_el0_probe, \"ax\"", ".balign 4", ".global kernel_text_el0_probe", "kernel_text_el0_probe:", "mrs x0, tpidr_el1", "ret", ".previous");
#[cfg(target_arch = "aarch64")]
unsafe extern "C" {
	fn kernel_text_el0_probe();
}
#[cfg(target_arch = "aarch64")]
static KTEXT_GOT: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);
#[cfg(target_arch = "aarch64")]
static KTEXT_KIND: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(target_arch = "aarch64")]
static KTEXT_ADDR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(target_arch = "aarch64")]
static KTEXT_IP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(target_arch = "aarch64")]
static KTEXT_CODE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// Kernel-thread body that drops to ring 3 running a program that branches to `target`: four moves building the
// address in x16 and a `br x16`. Mirrors `user_nx_thread_body`.
#[cfg(target_arch = "aarch64")]
extern "C" fn user_kernel_text_thread_body(target: u64) {
	use core::sync::atomic::Ordering;
	use mem::frame::{self, PAGE_SIZE};
	let mut words: [u32; 5] = [0; 5];
	for (hw, word) in words.iter_mut().take(4).enumerate() {
		let imm16 = ((target >> (16 * hw)) & 0xFFFF) as u32;
		let opcode: u32 = if hw == 0 { 0xD280_0000 } else { 0xF280_0000 };
		*word = opcode | ((hw as u32) << 21) | (imm16 << 5) | 16;
	}
	words[4] = 0xD61F_0000 | (16 << 5);
	let mut program = [0u8; 20];
	for (at, word) in words.iter().enumerate() {
		program[at * 4..at * 4 + 4].copy_from_slice(&word.to_le_bytes());
	}
	let code = frame::allocate().expect("user code frame");
	let stack = frame::allocate().expect("user stack frame");
	let flags = arch::paging::PRESENT | arch::paging::WRITABLE | arch::paging::USER;
	arch::paging::map_page(USER_CODE_VA, code, flags);
	arch::paging::map_page(USER_STACK_VA, stack, flags | arch::paging::NO_EXECUTE);
	unsafe {
		arch::paging::copy_to_user_page(USER_CODE_VA, &program);
		arch::usermode::enter(USER_CODE_VA, USER_STACK_VA + PAGE_SIZE, 0);
	}
	let mut info = fault::FaultInfo { kind: 0, error_code: 0, address: 0, instruction_pointer: 0 };
	let got = unsafe { arch::syscall::invoke(syscall::SYS_FAULT_INFO_GET, &mut info as *mut fault::FaultInfo as u64, core::mem::size_of::<fault::FaultInfo>() as u64, 0, 0) };
	KTEXT_GOT.store(got as i64, Ordering::SeqCst);
	KTEXT_KIND.store(info.kind, Ordering::SeqCst);
	KTEXT_ADDR.store(info.address, Ordering::SeqCst);
	KTEXT_IP.store(info.instruction_pointer, Ordering::SeqCst);
	KTEXT_CODE.store(info.error_code, Ordering::SeqCst);
	arch::paging::unmap_page(USER_CODE_VA);
	arch::paging::unmap_page(USER_STACK_VA);
	unsafe { frame::deallocate(code) };
	unsafe { frame::deallocate(stack) };
}

tagged_test!(
	#[cfg(target_arch = "aarch64")]
	a_ring_three_branch_into_kernel_text_is_refused_at_its_target,
	[Kernel, ArchAarch64],
	id = "kernel.kernel.a_ring_three_branch_into_kernel_text_is_refused_at_its_target",
	covers = ["kernel"]
);
#[cfg(target_arch = "aarch64")]
fn a_ring_three_branch_into_kernel_text_is_refused_at_its_target() {
	use core::sync::atomic::Ordering;
	use object::domain::Domain;
	// KERNEL TEXT IS NOT EXECUTABLE AT EL0 (2026-11-10). EL0's right to execute is UXN's alone, and the text blocks
	// were mapped read-only without it - execute-only memory for every program. The probe branches to kernel text
	// whose first instruction EL0 may not run: without UXN it is fetched and executed, and the process dies of an
	// undefined instruction (ESR 0x02000000) at a kernel address - the signature a sealed run's service died of. With
	// UXN the FETCH is refused, an instruction abort at the target itself.
	let target = kernel_text_el0_probe as *const () as usize as u64;
	let domain = Domain::new(1 << 20, 8, 4);
	sched::spawn_in(domain.clone(), user_kernel_text_thread_body, target).expect("spawn the kernel-text probe thread");
	sched::run_until_idle();
	assert_eq!(KTEXT_GOT.load(Ordering::SeqCst), 1, "fault info should be recorded");
	let (kind, address, ip, code) = (KTEXT_KIND.load(Ordering::SeqCst), KTEXT_ADDR.load(Ordering::SeqCst), KTEXT_IP.load(Ordering::SeqCst), KTEXT_CODE.load(Ordering::SeqCst));
	assert_eq!(kind, fault::FAULT_PAGE, "ring 3 branched to kernel text at {target:#x} and was not refused the fetch: kind {kind}, ESR {code:#x}, pc {ip:#x}");
	assert_eq!((address, ip), (target, target), "the refusal is the fetch of the target itself");
	assert_eq!((code >> 26) & 0x3f, 0x20, "an instruction abort from a lower exception level: ESR {code:#x}");
	assert_eq!(domain.account().threads().used(), 0, "thread slot refunded");
}
